//! Bulk import operation handler ($import)
//!
//! Imports NDJSON resources via async job.
//!
//! - System: `POST /$import` with Parameters resource containing NDJSON URLs
//!
//! The Parameters resource follows the Bulk Data Import pattern:
//! ```json
//! {
//!   "resourceType": "Parameters",
//!   "parameter": [
//!     {
//!       "name": "input",
//!       "part": [
//!         { "name": "type", "valueString": "Patient" },
//!         { "name": "url", "valueUrl": "https://example.com/patients.ndjson" }
//!       ]
//!     }
//!   ]
//! }
//! ```

use crate::operations::handler::OperationLevel;

use std::sync::Arc;

use async_trait::async_trait;
use octofhir_fhir_model::provider::ModelProvider;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use crate::async_jobs::AsyncJobRequest;
use crate::config::BulkImportConfig;
use crate::egress::EgressPolicy;
use crate::operations::handler::{OperationError, OperationHandler};
use crate::server::AppState;

/// Input source descriptor for import
#[derive(Debug, Clone)]
struct ImportInput {
    resource_type: String,
    url: String,
}

/// The $import operation handler
pub struct ImportOperation {
    config: BulkImportConfig,
}

impl ImportOperation {
    pub fn new(config: BulkImportConfig) -> Self {
        Self { config }
    }

    /// Parse FHIR Parameters resource into import inputs
    fn parse_inputs(params: &Value) -> Result<Vec<ImportInput>, OperationError> {
        let params = effective_params(params);

        // Support both direct JSON format and FHIR Parameters resource
        let inputs = if let Some(parameter) = params.get("parameter").and_then(|v| v.as_array()) {
            // FHIR Parameters format
            let mut result = Vec::new();
            for param in parameter {
                let name = param.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name != "input" {
                    continue;
                }
                if param.get("resource").is_some()
                    || param
                        .as_object()
                        .is_some_and(|fields| fields.keys().any(|key| key.starts_with("value")))
                {
                    return Err(OperationError::InvalidParameters(
                        "Import input requires parts without a value or resource".into(),
                    ));
                }
                let parts = param.get("part").and_then(|v| v.as_array());
                let parts = match parts {
                    Some(p) => p,
                    None => {
                        return Err(OperationError::InvalidParameters(
                            "Each input requires a part array".into(),
                        ));
                    }
                };

                let mut resource_type = None;
                let mut url = None;

                for part in parts {
                    let (slot, name) = match part["name"].as_str() {
                        Some("type") => (&mut resource_type, "type"),
                        Some("url") => (&mut url, "url"),
                        _ => {
                            return Err(OperationError::InvalidParameters(
                                "Unknown import input part".into(),
                            ));
                        }
                    };
                    if slot.is_some() {
                        return Err(OperationError::InvalidParameters(format!(
                            "Duplicate input {name}"
                        )));
                    }
                    let (field, value) = primitive_field(part, name)?;
                    if field != "valueString" && !(name == "url" && field == "valueUrl") {
                        return Err(OperationError::InvalidParameters(format!(
                            "Invalid value field for input {name}"
                        )));
                    }
                    *slot = Some(
                        value
                            .as_str()
                            .ok_or_else(|| {
                                OperationError::InvalidParameters(format!(
                                    "Input {name} must be a string"
                                ))
                            })?
                            .to_owned(),
                    );
                }

                match (resource_type, url) {
                    (Some(rt), Some(u)) => result.push(ImportInput {
                        resource_type: rt,
                        url: u,
                    }),
                    _ => {
                        return Err(OperationError::InvalidParameters(
                            "Each input must have 'type' and 'url' parts".to_string(),
                        ));
                    }
                }
            }
            result
        } else if let Some(input) = params.get("input").and_then(|v| v.as_array()) {
            // Simplified JSON format: { "input": [{ "type": "Patient", "url": "..." }] }
            let mut result = Vec::new();
            for item in input {
                let resource_type = item
                    .get("type")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OperationError::InvalidParameters(
                            "Each input must have a 'type' field".to_string(),
                        )
                    })?
                    .to_string();
                let url = item
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        OperationError::InvalidParameters(
                            "Each input must have a 'url' field".to_string(),
                        )
                    })?
                    .to_string();
                result.push(ImportInput { resource_type, url });
            }
            result
        } else {
            return Err(OperationError::InvalidParameters(
                "Request must contain 'parameter' (FHIR Parameters) or 'input' array".to_string(),
            ));
        };

        if inputs.is_empty() {
            return Err(OperationError::InvalidParameters(
                "At least one input source is required".to_string(),
            ));
        }

        for input in &inputs {
            input
                .resource_type
                .parse::<octofhir_core::ResourceType>()
                .map_err(|_| {
                    OperationError::InvalidParameters("Unknown import resource type".into())
                })?;
            parse_source_url(&input.url).map_err(OperationError::InvalidParameters)?;
        }
        Ok(inputs)
    }
}

#[async_trait]
impl OperationHandler for ImportOperation {
    fn supports_level(&self, level: OperationLevel, _resource_type: Option<&str>) -> bool {
        self.config.enabled && level == OperationLevel::System
    }

    fn code(&self) -> &str {
        "import"
    }

    /// System-level: POST /$import
    async fn handle_system(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if !self.config.enabled {
            return Err(OperationError::NotSupported(
                "$import is not enabled".to_string(),
            ));
        }

        let inputs = Self::parse_inputs(params)?;

        if inputs.len() > self.config.max_sources {
            return Err(OperationError::InvalidParameters(
                "Import source count exceeds the configured limit".into(),
            ));
        }
        let params = effective_params(params);
        let skip_validation = match parameter(params, "skipValidation")? {
            None => self.config.default_skip_validation,
            Some(value) => value.as_bool().ok_or_else(|| {
                OperationError::InvalidParameters("skipValidation must be boolean".into())
            })?,
        };
        let batch_size = positive_parameter(params, "batchSize", self.config.batch_size)?;
        let parallelism =
            positive_parameter(params, "parallelism", self.config.max_parallel_resources)?;
        if let Some(format) = parameter(params, "inputFormat")?
            && !matches!(
                format.as_str(),
                Some("application/fhir+ndjson" | "application/ndjson" | "application/x-ndjson")
            )
        {
            return Err(OperationError::InvalidParameters(
                "Only NDJSON import is implemented".into(),
            ));
        }
        let known_types = state
            .model_provider
            .get_resource_types()
            .await
            .map_err(|_| OperationError::Internal("Cannot load import resource types".into()))?;
        for input in &inputs {
            if !known_types.contains(&input.resource_type) {
                return Err(OperationError::InvalidParameters(
                    "Unknown import resource type".into(),
                ));
            }
            let create = context.policy_context(
                state,
                octofhir_auth::smart::scopes::FhirOperation::Create,
                &input.resource_type,
                None,
                &Default::default(),
            );
            if let Err(error) = create {
                if !error.is_forbidden() {
                    return Err(error);
                }
                context.policy_context(
                    state,
                    octofhir_auth::smart::scopes::FhirOperation::Update,
                    &input.resource_type,
                    None,
                    &Default::default(),
                )?;
            }
        }

        // Build serializable input list for the job
        let input_list: Vec<Value> = inputs
            .iter()
            .map(|i| {
                json!({
                    "type": i.resource_type,
                    "url": i.url,
                })
            })
            .collect();

        let job_params = json!({
            "input": input_list,
            "batch_size": batch_size,
            "parallelism": parallelism,
            "skip_validation": skip_validation,
        });

        let async_request = AsyncJobRequest {
            request_type: "bulk_import".to_string(),
            method: "POST".to_string(),
            url: context.request_url().to_owned(),
            body: Some(job_params),
            headers: None,
            client_id: context.auth().map(|auth| auth.client_id().to_owned()),
            authorization: context.job_authorization(state)?,
        };

        let job_id = state
            .async_job_manager
            .submit_job(async_request)
            .await
            .map_err(|e| OperationError::Internal(format!("Failed to submit import job: {e}")))?;

        tracing::info!(
            job_id = %job_id,
            inputs = inputs.len(),
            "Bulk import job submitted"
        );

        Ok(json!({
            "status": "accepted",
            "job_id": job_id.to_string(),
            "status_url": format!("{}/fhir/_async-status/{}", state.base_url, job_id),
        }))
    }
}

/// Retain line numbers for rollback diagnostics without keeping a second
/// copy of each parsed resource alive through the database transaction.
#[derive(Default)]
struct PreparedBatch {
    entries: Vec<Value>,
    line_numbers: Vec<usize>,
    errors: Vec<Value>,
}

fn prepare_import_line(
    job_id: Uuid,
    resource_type: &str,
    source_url: &str,
    line_number: usize,
    line: &str,
) -> Result<Value, Value> {
    let resource: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                job_id = %job_id,
                line = line_number,
                error = %e,
                "Invalid JSON line, skipping"
            );
            return Err(json!({
                "source": source_url,
                "line": line_number,
                "error": format!("Invalid JSON: {e}"),
            }));
        }
    };

    let actual_type = resource.get("resourceType").and_then(|v| v.as_str());
    if actual_type != Some(resource_type) {
        return Err(json!({
            "source": source_url,
            "line": line_number,
            "error": format!(
                "Expected resourceType '{}', got '{}'",
                resource_type,
                actual_type.unwrap_or("null")
            ),
        }));
    }

    if let Some(id) = resource.get("id")
        && id
            .as_str()
            .is_none_or(|id| octofhir_core::validate_id(id).is_err())
    {
        return Err(
            json!({"source":source_url, "line":line_number, "error":"Invalid resource id"}),
        );
    }
    let (method, url) = match resource["id"].as_str() {
        Some(id) => ("PUT", format!("{resource_type}/{id}")),
        None => ("POST", resource_type.to_owned()),
    };
    let mut entry = json!({"resource": null, "request": {"method": method}});
    entry["request"]["url"] = Value::String(url);
    entry["resource"] = resource;
    Ok(entry)
}

fn prepare_lines(
    job_id: Uuid,
    resource_type: &str,
    url: &str,
    lines: Vec<(usize, String)>,
) -> PreparedBatch {
    let mut batch = PreparedBatch {
        entries: Vec::with_capacity(lines.len()),
        line_numbers: Vec::with_capacity(lines.len()),
        errors: Vec::new(),
    };
    for (number, line) in lines {
        match prepare_import_line(job_id, resource_type, url, number, &line) {
            Ok(entry) => {
                batch.entries.push(entry);
                batch.line_numbers.push(number);
            }
            Err(error) => batch.errors.push(error),
        }
    }
    batch
}

#[derive(Clone, Copy)]
struct ImportSource<'a> {
    index: usize,
    resource_type: &'a str,
    url: &'a str,
}

// Only parallelize CPU work. Jobs, checkpoint keys and database transactions
// retain their original boundaries, even when an individual line is invalid.
async fn prepare_batch(
    job_id: Uuid,
    source: ImportSource<'_>,
    lines: Vec<(usize, String)>,
    parallelism: usize,
) -> Result<PreparedBatch, String> {
    let total = lines.len();
    let bytes: usize = lines.iter().map(|(_, line)| line.len()).sum();
    const TASK_BYTES: usize = 256 * 1024;
    if bytes < TASK_BYTES && total < 256 {
        return Ok(prepare_lines(
            job_id,
            source.resource_type,
            source.url,
            lines,
        ));
    }

    // Cap blocking pool use per job and avoid spawning one task per resource.
    let workers = parallelism
        .clamp(1, 4)
        .min(bytes.div_ceil(TASK_BYTES).max(total.div_ceil(256)))
        .min(total);
    let width = total.div_ceil(workers);
    let mut tasks = Vec::with_capacity(workers);
    let mut lines = lines.into_iter();
    for _ in (0..total).step_by(width) {
        let part = lines.by_ref().take(width).collect();
        let resource_type = source.resource_type.to_owned();
        let url = source.url.to_owned();
        tasks.push(tokio::task::spawn_blocking(move || {
            prepare_lines(job_id, &resource_type, &url, part)
        }));
    }
    // Await in source order. A worker failure aborts the entire chunk.
    let mut batch = PreparedBatch {
        entries: Vec::with_capacity(total),
        line_numbers: Vec::with_capacity(total),
        errors: Vec::new(),
    };
    for task in tasks {
        let mut part = task.await.map_err(|_| "Import preparation worker failed")?;
        batch.entries.append(&mut part.entries);
        batch.line_numbers.append(&mut part.line_numbers);
        batch.errors.append(&mut part.errors);
    }
    Ok(batch)
}

async fn process_import_batch(
    state: &AppState,
    job_id: Uuid,
    source: ImportSource<'_>,
    lines: Vec<(usize, String)>,
    parallelism: usize,
    skip_validation: bool,
) -> Result<(usize, Vec<Value>), String> {
    let resource_type = source.resource_type;
    let source_url = source.url;
    let first_line = lines
        .first()
        .map(|(line, _)| *line)
        .ok_or("Empty import chunk")?;
    let mut step = crate::async_jobs::CheckpointStep::new(
        format!("import-{}-{first_line}", source.index),
        &json!({"source":source_url, "type":resource_type, "lines":lines, "skip_validation":skip_validation}),
    ).map_err(|error| error.to_string())?;
    step.count_only = true;
    crate::operations::OperationContext::for_job(state, job_id)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(record) = state
        .async_job_manager
        .restore_checkpoint(&step)
        .await
        .map_err(|error| error.to_string())?
    {
        let errors = record["metadata"]["errors"]
            .as_array()
            .cloned()
            .ok_or("Invalid import checkpoint errors")?;
        return Ok((
            record["result"]["created"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .ok_or("Invalid import checkpoint count")?,
            errors,
        ));
    }
    let PreparedBatch {
        entries,
        line_numbers,
        mut errors,
    } = prepare_batch(job_id, source, lines, parallelism).await?;
    let mut created = 0usize;

    if entries.is_empty() {
        step.metadata = json!({"errors": errors});
        state
            .async_job_manager
            .save_read_checkpoint(
                &step,
                &json!({"resourceType":"Bundle", "type":"transaction-response", "entry":[]}),
                state.config.search.include_limits.max_bytes,
            )
            .await
            .map_err(|error| error.to_string())?;
        return Ok((created, errors));
    }

    step.metadata = json!({"errors": errors});
    match crate::handlers::execute_worker_write_chunk(
        state,
        entries,
        crate::handlers::BundleValidation::new(skip_validation, parallelism),
        step.clone(),
    )
    .await
    {
        Ok(result) => {
            created = if let Some(entries) = result["entry"].as_array() {
                entries.len()
            } else {
                result["created"]
                    .as_u64()
                    .and_then(|count| usize::try_from(count).ok())
                    .ok_or("Invalid restored import count")?
            };
        }
        Err(error) => {
            // A failed native chunk has rolled back as a group. Report every
            // affected line; never fall back to weaker individual upserts.
            let outcome = error.to_operation_outcome();
            for line in line_numbers {
                errors.push(json!({"source":source_url, "line":line, "error":outcome}));
            }
            step.metadata = json!({"errors": errors});
            state
                .async_job_manager
                .save_read_checkpoint(
                    &step,
                    &json!({"resourceType":"Bundle", "type":"transaction-response", "entry":[]}),
                    state.config.search.include_limits.max_bytes,
                )
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    Ok((created, errors))
}

// Unwrap only the extractor's single-resource wrapper. Parameters themselves
// retain typed primitive values and repeats for strict validation.
fn effective_params(params: &Value) -> &Value {
    if let Some(parameters) = params["parameter"].as_array()
        && parameters.len() == 1
        && parameters[0]["name"] == "resource"
    {
        return parameters[0].get("resource").unwrap_or(params);
    }
    params
}

fn parameter<'a>(params: &'a Value, name: &str) -> Result<Option<&'a Value>, OperationError> {
    let Some(parameters) = params.get("parameter") else {
        return Ok(params.get(name));
    };
    let parameters = parameters
        .as_array()
        .ok_or_else(|| OperationError::InvalidParameters("parameter must be an array".into()))?;
    let mut values = parameters
        .iter()
        .filter(|parameter| parameter["name"] == name);
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(OperationError::InvalidParameters(format!(
            "{name} must occur once"
        )));
    }
    primitive_field(value, name).map(|(_, value)| Some(value))
}

// A Parameters item carries exactly one of value[x], resource or part.
// Mixing alternatives must not silently change how an import is interpreted.
fn primitive_field<'a>(
    item: &'a Value,
    name: &str,
) -> Result<(&'a str, &'a Value), OperationError> {
    let mut fields = item
        .as_object()
        .into_iter()
        .flat_map(|obj| obj.iter())
        .filter(|(key, _)| key.starts_with("value"));
    match (fields.next(), fields.next()) {
        (Some((key, value)), None)
            if item.get("part").is_none() && item.get("resource").is_none() =>
        {
            Ok((key.as_str(), value))
        }
        _ => Err(OperationError::InvalidParameters(format!(
            "{name} requires exactly one primitive value"
        ))),
    }
}

fn positive_parameter(params: &Value, name: &str, maximum: usize) -> Result<usize, OperationError> {
    let Some(value) = parameter(params, name)? else {
        return Ok(maximum);
    };
    let number = value
        .as_u64()
        .and_then(|number| usize::try_from(number).ok())
        .filter(|number| *number > 0 && *number <= maximum)
        .ok_or_else(|| {
            OperationError::InvalidParameters(format!("{name} must be between 1 and {maximum}"))
        })?;
    Ok(number)
}

pub(super) fn parse_source_url(value: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value).map_err(|_| "Invalid import source URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("Import requires an HTTP(S) source URL without credentials or fragment".into());
    }
    Ok(url)
}

/// HTTP client for import sources: only addresses `egress` allows, and redirects only within
/// the source's origin.
pub(super) fn source_client(
    timeout: std::time::Duration,
    egress: Arc<EgressPolicy>,
) -> Result<reqwest::Client, String> {
    egress
        .client_builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let target = attempt.url();
            if attempt.previous().len() >= 10 {
                return attempt.error("Import redirect limit exceeded");
            }
            if parse_source_url(target.as_str()).is_err()
                || egress.check_url(target).is_err()
                || attempt
                    .previous()
                    .first()
                    .is_some_and(|original| original.origin() != target.origin())
            {
                return attempt.error("Import redirect must retain the source origin");
            }
            attempt.follow()
        }))
        .build()
        .map_err(|_| "Cannot construct import HTTP client".into())
}

// Amortize Tokio filesystem calls for small HTTP frames and short NDJSON rows.
const SPOOL_BUFFER: usize = 128 * 1024;

/// Download and attest the entire source before any chunk is committed. An
/// unnamed temporary file drops on cancellation; memory is bounded by one HTTP
/// chunk and later one native transaction batch. A changed suffix or truncated
/// source is rejected before any further write on recovery.
pub(super) async fn download_source(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
    egress: &EgressPolicy,
    headers: &[(String, String)],
) -> Result<(tokio::fs::File, String), String> {
    let url = parse_source_url(url)?;
    egress.check_url(&url)?;
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let mut response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "Import source request timed out".into()
        } else {
            format!(
                "Import source request failed: {}",
                crate::egress::describe_error(&error.without_url())
            )
        }
    })?;
    if !response.status().is_success() {
        return Err(format!("Import source returned HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err("Import source exceeds the configured byte limit".into());
    }
    let file = tempfile::tempfile().map_err(|_| "Cannot create import source spool")?;
    let mut file =
        tokio::io::BufWriter::with_capacity(SPOOL_BUFFER, tokio::fs::File::from_std(file));
    let mut length = 0u64;
    let mut digest = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            "Import source read timed out".into()
        } else {
            format!("Import source read failed: {}", error.without_url())
        }
    })? {
        length = length
            .checked_add(chunk.len() as u64)
            .ok_or("Import source size overflow")?;
        if length > max_bytes {
            return Err("Import source exceeds the configured byte limit".into());
        }
        digest.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|_| "Cannot write import source spool")?;
    }
    file.flush()
        .await
        .map_err(|_| "Cannot flush import source spool")?;
    let mut file = file.into_inner();
    file.rewind()
        .await
        .map_err(|_| "Cannot rewind import source spool")?;
    Ok((file, hex::encode(digest.finalize())))
}

pub(super) async fn read_source_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    maximum: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    loop {
        let bytes = reader
            .fill_buf()
            .await
            .map_err(|_| "Cannot read import source spool")?;
        if bytes.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let newline = memchr::memchr(b'\n', bytes);
        let count = newline.map_or(bytes.len(), |index| index + 1);
        if count > maximum.saturating_sub(line.len()) {
            return Err("NDJSON line exceeds the configured byte limit".into());
        }
        line.extend_from_slice(&bytes[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some(line));
        }
    }
}

fn collect_errors(
    details: &mut Vec<Value>,
    mut errors: Vec<Value>,
    maximum: usize,
) -> Result<(), String> {
    if errors.len() > maximum.saturating_sub(details.len()) {
        return Err("Import partial failures exceed the configured error limit; committed chunks remain checkpointed".into());
    }
    details.append(&mut errors);
    Ok(())
}

/// Execute a bulk import job (called by async job executor).
pub async fn execute_bulk_import(
    state: AppState,
    job_id: Uuid,
    params: Value,
) -> Result<Value, String> {
    let config = &state.config.bulk_import;
    let inputs = ImportOperation::parse_inputs(&params).map_err(|error| error.to_string())?;
    if inputs.len() > config.max_sources {
        return Err("Import source count exceeds the configured limit".into());
    }
    let batch_size = positive_parameter(&params, "batch_size", config.batch_size)
        .map_err(|error| error.to_string())?;
    let parallelism = positive_parameter(&params, "parallelism", config.max_parallel_resources)
        .map_err(|error| error.to_string())?;
    let skip_validation = params["skip_validation"]
        .as_bool()
        .ok_or("Missing skip_validation in import job")?;
    let egress = Arc::new(EgressPolicy::from_server_config(&state.config.server)?);
    let http_client = source_client(state.config.read_timeout(), egress.clone())?;
    let mut total_created = 0usize;
    let mut error_details = Vec::new();
    for (idx, input) in inputs.iter().enumerate() {
        crate::operations::OperationContext::for_job(&state, job_id)
            .await
            .map_err(|error| error.to_string())?;
        tracing::info!(%job_id, resource_type = %input.resource_type, input_index = idx, "Downloading import source");
        let (file, digest) = download_source(
            &http_client,
            &input.url,
            config.max_source_bytes,
            &egress,
            &[],
        )
        .await?;
        let attestation = crate::async_jobs::CheckpointStep::new(format!("import-source-{idx}"), &json!({"url":input.url,"type":input.resource_type,"sha256":digest,"batch_size":batch_size,"max_batch_bytes":config.max_batch_bytes,"skip_validation":skip_validation})).map_err(|error| error.to_string())?;
        if state
            .async_job_manager
            .restore_checkpoint(&attestation)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
        {
            state
                .async_job_manager
                .save_read_checkpoint(
                    &attestation,
                    &Value::Null,
                    state.config.search.include_limits.max_bytes,
                )
                .await
                .map_err(|error| error.to_string())?;
        }
        let mut reader = tokio::io::BufReader::with_capacity(SPOOL_BUFFER, file);
        let mut line_number = 0usize;
        let mut pending = Vec::with_capacity(batch_size);
        let mut pending_bytes = 0usize;
        let mut source_created = 0usize;
        while let Some(bytes) = read_source_line(&mut reader, config.max_line_bytes).await? {
            line_number = line_number
                .checked_add(1)
                .ok_or("Import line number overflow")?;
            if bytes.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let line = String::from_utf8(bytes)
                .map_err(|_| format!("Input {idx}, line {line_number}: NDJSON must be UTF-8"))?;
            if !pending.is_empty()
                && (pending.len() == batch_size
                    || line.len() > config.max_batch_bytes.saturating_sub(pending_bytes))
            {
                let (created, errors) = process_import_batch(
                    &state,
                    job_id,
                    ImportSource {
                        index: idx,
                        resource_type: &input.resource_type,
                        url: &input.url,
                    },
                    std::mem::replace(&mut pending, Vec::with_capacity(batch_size)),
                    parallelism,
                    skip_validation,
                )
                .await?;
                source_created += created;
                collect_errors(&mut error_details, errors, config.max_errors)?;
                pending_bytes = 0;
            }
            pending_bytes += line.len();
            pending.push((line_number, line));
        }
        if !pending.is_empty() {
            let (created, errors) = process_import_batch(
                &state,
                job_id,
                ImportSource {
                    index: idx,
                    resource_type: &input.resource_type,
                    url: &input.url,
                },
                pending,
                parallelism,
                skip_validation,
            )
            .await?;
            source_created += created;
            collect_errors(&mut error_details, errors, config.max_errors)?;
        }
        total_created += source_created;
        state
            .async_job_manager
            .update_progress(job_id, (idx + 1) as f32 / inputs.len() as f32)
            .await
            .map_err(|error| error.to_string())?;
        tracing::info!(%job_id, input_index = idx, created = source_created, "Completed native import source");
    }
    let result = json!({"total_created":total_created, "total_errors":error_details.len(), "errors":error_details});
    crate::async_jobs::ensure_result_budget(&result, state.config.search.include_limits.max_bytes)
        .map_err(|error| error.to_string())?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    #[tokio::test]
    async fn import_preparation_preserves_order_verbs_and_rollback_line_numbers() {
        let source = ImportSource {
            index: 0,
            resource_type: "Patient",
            url: "https://example.org/patients.ndjson",
        };
        let lines: Vec<_> = (1..=521)
            .map(|number| {
                let text = match number {
                    1 => r#"{"resourceType":"Patient","active":true}"#.to_owned(),
                    2 => "{".to_owned(),
                    174 => r#"{"resourceType":"Observation"}"#.to_owned(),
                    350 => r#"{"resourceType":"Patient","id":"../bad"}"#.to_owned(),
                    521 => r#"{"resourceType":"Patient","id":null}"#.to_owned(),
                    _ => json!({"resourceType":"Patient","id":number.to_string()}).to_string(),
                };
                // Gaps stand for blank lines skipped before batching.
                (number * 2, text)
            })
            .collect();
        let job = Uuid::new_v4();
        let serial = prepare_lines(job, source.resource_type, source.url, lines.clone());
        let batch = prepare_batch(job, source, lines, 3).await.unwrap();
        assert_eq!(batch.entries, serial.entries);
        assert_eq!(batch.line_numbers, serial.line_numbers);
        assert_eq!(batch.errors, serial.errors);
        assert_eq!(batch.entries.len(), 517);
        assert_eq!(
            batch.entries[0],
            json!({
                "resource":{"resourceType":"Patient","active":true},
                "request":{"method":"POST","url":"Patient"}
            })
        );
        for (entry, line) in batch.entries.iter().zip(&batch.line_numbers).skip(1) {
            let id = (line / 2).to_string();
            assert_eq!(entry["request"]["method"], "PUT");
            assert_eq!(entry["request"]["url"], format!("Patient/{id}"));
            assert_eq!(entry["resource"]["id"], id);
        }
        let error_lines: Vec<_> = batch
            .errors
            .iter()
            .map(|error| {
                assert_eq!(error["source"], source.url);
                error["line"].as_u64().unwrap()
            })
            .collect();
        assert_eq!(error_lines, [4, 348, 700, 1042]);
    }

    #[tokio::test]
    async fn import_line_limit_includes_newline_across_buffer_boundaries() {
        let mut reader = tokio::io::BufReader::with_capacity(3, &b"abc\r\n1234\nend"[..]);
        for expected in [&b"abc\r\n"[..], b"1234\n", b"end"] {
            assert_eq!(
                read_source_line(&mut reader, 5).await.unwrap().unwrap(),
                expected
            );
        }
        assert!(read_source_line(&mut reader, 5).await.unwrap().is_none());
        let mut oversized = tokio::io::BufReader::with_capacity(3, &b"12345\n"[..]);
        assert!(read_source_line(&mut oversized, 5).await.is_err());
    }

    #[test]
    fn rejects_mixed_import_parameter_forms() {
        let input = json!({"name":"input","part":[
            {"name":"type","valueString":"Patient"},
            {"name":"url","valueUrl":"https://example.org/data"}
        ]});
        for key in ["valueBoolean", "resource", "part"] {
            let mut mixed = input.clone();
            mixed["part"][1][key] = json!(true);
            assert!(ImportOperation::parse_inputs(&json!({"parameter":[mixed]})).is_err());
        }
        let mut mixed = input.clone();
        mixed["valueString"] = json!("unexpected");
        assert!(ImportOperation::parse_inputs(&json!({"parameter":[mixed]})).is_err());
        let options =
            json!({"parameter":[{"name":"skipValidation","valueBoolean":true,"part":[]}]});
        assert!(parameter(&options, "skipValidation").is_err());
        let mut compatible = input;
        compatible["part"][1] = json!({"name":"url","valueString":"https://example.org/data"});
        assert!(ImportOperation::parse_inputs(&json!({"parameter":[compatible]})).is_ok());
    }

    #[test]
    fn import_parameters_reject_invalid_sources_duplicates_and_unbounded_options() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.org/a",
            "https://user:pass@example.org/a",
            "https://example.org/a#part",
            "not a url",
        ] {
            assert!(
                ImportOperation::parse_inputs(&json!({"input":[{"type":"Patient","url":url}]}))
                    .is_err()
            );
        }
        let input = json!({"resourceType":"Parameters", "parameter":[{"name":"input","part":[{"name":"type","valueString":"Patient"},{"name":"url","valueUrl":"https://example.org/a"}]}]});
        assert_eq!(ImportOperation::parse_inputs(&input).unwrap().len(), 1);
        let mut duplicate = input.clone();
        duplicate["parameter"][0]["part"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"type","valueString":"Observation"}));
        assert!(ImportOperation::parse_inputs(&duplicate).is_err());
        for number in [json!(0), json!(-1), json!(1001), json!("10"), json!(1.5)] {
            assert!(positive_parameter(&json!({"batchSize":number}), "batchSize", 1000).is_err());
        }
        assert_eq!(
            positive_parameter(
                &json!({"parameter":[{"name":"batchSize","valueInteger":10}]}),
                "batchSize",
                1000
            )
            .unwrap(),
            10
        );
        assert!(parameter(&json!({"parameter":[{"name":"skipValidation","valueBoolean":true},{"name":"skipValidation","valueBoolean":false}]}), "skipValidation").is_err());
    }

    #[tokio::test]
    async fn download_attests_full_input_and_bounds_bytes_redirects_and_timeouts() {
        let source = MockServer::start().await;
        let other = MockServer::start().await;
        let body = "{\"resourceType\":\"Patient\"}\n\n";
        Mock::given(method("GET"))
            .and(path("/data"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&source)
            .await;
        Mock::given(method("GET"))
            .and(path("/same"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/data"))
            .mount(&source)
            .await;
        Mock::given(method("GET"))
            .and(path("/other"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/data", other.uri())),
            )
            .mount(&source)
            .await;
        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(300)))
            .mount(&source)
            .await;
        let client = source_client(
            Duration::from_millis(100),
            Arc::new(EgressPolicy::permissive()),
        )
        .unwrap();
        let (file, digest) = download_source(
            &client,
            &format!("{}/same", source.uri()),
            1000,
            &EgressPolicy::permissive(),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(digest, hex::encode(Sha256::digest(body.as_bytes())));
        let mut reader = tokio::io::BufReader::with_capacity(2, file);
        assert_eq!(
            read_source_line(&mut reader, 100).await.unwrap().unwrap(),
            b"{\"resourceType\":\"Patient\"}\n"
        );
        assert_eq!(
            read_source_line(&mut reader, 100).await.unwrap().unwrap(),
            b"\n"
        );
        assert!(read_source_line(&mut reader, 100).await.unwrap().is_none());
        assert!(
            download_source(
                &client,
                &format!("{}/data", source.uri()),
                1,
                &EgressPolicy::permissive(),
                &[]
            )
            .await
            .is_err()
        );
        assert!(
            download_source(
                &client,
                &format!("{}/other", source.uri()),
                1000,
                &EgressPolicy::permissive(),
                &[]
            )
            .await
            .is_err()
        );
        assert!(other.received_requests().await.unwrap().is_empty());
        assert!(
            download_source(
                &client,
                &format!("{}/slow?secret=never-log", source.uri()),
                1000,
                &EgressPolicy::permissive(),
                &[]
            )
            .await
            .unwrap_err()
            .contains("timed out")
        );
        let mut oversized = tokio::io::BufReader::with_capacity(2, &b"abcde\n"[..]);
        assert!(read_source_line(&mut oversized, 4).await.is_err());
        let mut trailing = tokio::io::BufReader::with_capacity(2, &b"abcd"[..]);
        assert_eq!(
            read_source_line(&mut trailing, 4).await.unwrap().unwrap(),
            b"abcd"
        );
    }

    #[tokio::test]
    async fn import_refuses_private_sources_unless_allowed() {
        let strict = EgressPolicy::new(false, &[]).unwrap();
        let client = source_client(Duration::from_millis(500), Arc::new(strict.clone())).unwrap();
        for url in [
            "http://127.0.0.1:9/Patient.ndjson",
            "http://169.254.169.254/latest/meta-data",
            "http://localhost:9/Patient.ndjson",
        ] {
            let error = download_source(&client, url, 1000, &strict, &[])
                .await
                .unwrap_err();
            assert!(error.contains("outbound_allowlist"), "{url}: {error}");
        }
    }
}
