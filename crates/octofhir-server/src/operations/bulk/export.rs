//! Bulk export operation handler ($export)
//!
//! Implements the FHIR Bulk Data Access $export operation for system,
//! patient, group, and ViewDefinition level exports.
//!
//! - System: `/$export` - Export all resources
//! - Patient: `/Patient/$export` - Export patient compartment data
//! - Group: `/Group/{id}/$export` - Export group member data
//! - ViewDefinition: `/ViewDefinition/$export` - Export ViewDefinition results (SQL on FHIR)

use crate::operations::handler::OperationLevel;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use octofhir_api::{ApiError, OperationOutcomeIssue};
use octofhir_auth::smart::scopes::FhirOperation;
use octofhir_core::fhir_reference::parse_reference;
use octofhir_storage::{
    HistoryMethod, HistoryParams, RawSearchResult, RawStoredResource, SearchConstraint,
    SearchParams,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::async_jobs::AsyncJobRequest;
use crate::config::{BulkExportConfig, BulkExportS3Config, BulkSpecVersion};
use crate::operations::OperationContext;
use crate::operations::handler::{OperationError, OperationHandler};
use crate::server::AppState;
use octofhir_sof::ViewDefinition;

use super::manifest::{ManifestFile, ManifestHeader, ManifestPages};
use super::s3::{ExportBucket, check_destination, job_destination};
use super::status::{AssociatedData, BulkExportLevel, BulkExportParams};
use super::writer::{ClosedFile, NdjsonWriter};
use octofhir_bulk::{block_owners, latest_provenance};

/// File group names beside resource types (which always start with a capital).
const OUTCOME_FILE: &str = "outcome";
const DELETED_FILE: &str = "deleted";
const PATIENT_BLOCKS_FILE: &str = "Patient-blocks";

/// Patients whose resource blocks are assembled together. One search per resource
/// type serves a whole chunk, and a chunk's resources are what the job holds in memory.
const BLOCK_PATIENTS: usize = 100;

/// Target references per Provenance search.
const PROVENANCE_TARGETS: usize = 200;

fn bad_input(message: String) -> OperationError {
    OperationError::InvalidParameters(message)
}

fn to_offset(instant: DateTime<Utc>) -> Result<OffsetDateTime, String> {
    instant
        .timestamp_nanos_opt()
        .and_then(|nanos| OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos)).ok())
        .ok_or_else(|| "Export time is out of range".to_owned())
}

/// The $export operation handler
///
/// This unified handler supports:
/// - Bulk Data Access exports (system, patient, group level)
/// - SQL on FHIR ViewDefinition exports
pub struct ExportOperation {
    /// Configuration for bulk exports
    config: BulkExportConfig,
    /// Whether SQL on FHIR is enabled
    sql_on_fhir_enabled: bool,
}

impl ExportOperation {
    /// Create a new export operation handler with the given configuration
    pub fn new(config: BulkExportConfig) -> Self {
        Self {
            config,
            sql_on_fhir_enabled: false,
        }
    }

    /// Create a new export operation handler with SQL on FHIR support
    pub fn with_sql_on_fhir(config: BulkExportConfig, sql_on_fhir_enabled: bool) -> Self {
        Self {
            config,
            sql_on_fhir_enabled,
        }
    }

    fn parse_params(
        &self,
        params: &Value,
        lenient: bool,
    ) -> Result<BulkExportParams, OperationError> {
        octofhir_bulk::parse_params(
            self.config.spec_version,
            params,
            lenient,
            |provider, bucket| {
                let destination = BulkExportS3Config { provider, bucket };
                destination.validate()?;
                Ok(destination)
            },
        )
        .map_err(bad_input)
    }

    /// Resolve `patient` to Patient ids this export can serve. The IG asks for an
    /// error when one is absent or, for a Group, not a member; lenient requests
    /// continue with the rest.
    async fn resolve_patients(
        &self,
        state: &AppState,
        context: &OperationContext,
        level: BulkExportLevel,
        params: &mut BulkExportParams,
        members: Option<&[String]>,
    ) -> Result<(), OperationError> {
        if params.patients.is_empty() {
            return Ok(());
        }
        if level == BulkExportLevel::System {
            if context.lenient() {
                params.patients.clear();
                params
                    .ignored
                    .push("Ignored patient: it does not apply to a system level export".into());
                return Ok(());
            }
            return Err(bad_input(
                "The patient parameter does not apply to a system level export".into(),
            ));
        }
        let mut ids = Vec::with_capacity(params.patients.len());
        for reference in &params.patients {
            let parsed = parse_reference(reference, Some(&state.fhir_base_url()))
                .ok()
                .filter(|parsed| parsed.resource_type == "Patient")
                .ok_or_else(|| {
                    bad_input(format!(
                        "patient requires a Patient reference, not {reference}"
                    ))
                })?;
            ids.push(parsed.id);
        }
        ids.sort();
        ids.dedup();
        let present: HashSet<String> = context
            .read_many(state, "Patient", &ids)
            .await?
            .into_iter()
            .map(|patient| patient.id)
            .collect();
        let mut known = Vec::with_capacity(ids.len());
        for id in ids {
            let problem = if !present.contains(&id) {
                Some("was not found")
            } else if members.is_some_and(|members| !members.contains(&id)) {
                Some("is not a member of the Group")
            } else {
                None
            };
            match problem {
                None => known.push(id),
                Some(problem) if context.lenient() => {
                    params
                        .ignored
                        .push(format!("Ignored Patient/{id}: it {problem}"));
                }
                Some(problem) => {
                    return Err(bad_input(format!("Patient/{id} {problem}")));
                }
            }
        }
        if known.is_empty() {
            return Err(bad_input("No requested patient can be exported".into()));
        }
        params.patients = known;
        Ok(())
    }

    /// Submit an export job and return the status URL
    async fn submit_export(
        &self,
        state: &AppState,
        context: &OperationContext,
        level: BulkExportLevel,
        mut params: BulkExportParams,
        _request_url: &str,
    ) -> Result<Value, OperationError> {
        let request_url = context.request_url();
        if !self.config.enabled {
            return Err(OperationError::NotSupported(
                "Bulk export is disabled on this server".to_string(),
            ));
        }
        if self.config.spec_version == BulkSpecVersion::Stu4 && context.is_get() {
            return Err(ApiError::issues(
                StatusCode::METHOD_NOT_ALLOWED,
                vec![OperationOutcomeIssue::error(
                    "not-supported",
                    "Kick-off requires POST with a Parameters resource",
                    None,
                )],
            )
            .into());
        }

        let lenient = context.lenient();
        let organized = params.organize_output_by.is_some();
        let compartment = state
            .compartment_registry
            .get("Patient")
            .map_err(|error| OperationError::Internal(error.to_string()))?;
        let members = if level == BulkExportLevel::Group {
            let group_id = params.group_id.as_deref().ok_or_else(|| {
                OperationError::InvalidParameters("Group export requires an instance".into())
            })?;
            Some(
                crate::operations::group::resolve_membership(
                    state,
                    context,
                    group_id,
                    OffsetDateTime::now_utc(),
                )
                .await?
                .patient_ids,
            )
        } else {
            None
        };
        self.resolve_patients(state, context, level, &mut params, members.as_deref())
            .await?;
        let requested = params.get_resource_types();
        let explicit = !requested.is_empty();
        let candidates = if explicit {
            requested
        } else {
            get_all_resource_types(state)
                .await
                .map_err(OperationError::Internal)?
        };
        let mut permitted = Vec::new();
        for resource_type in candidates {
            if !state.resource_type_set.load().contains(&resource_type)
                || !octofhir_api::is_standard_fhir_resource(&resource_type)
            {
                if lenient {
                    params
                        .ignored
                        .push(format!("Ignored unsupported resource type {resource_type}"));
                    continue;
                }
                return Err(OperationError::InvalidParameters(format!(
                    "Unsupported export resource type: {resource_type}"
                )));
            }
            if (level != BulkExportLevel::System || organized)
                && resource_type != "Patient"
                && compartment
                    .get_inclusion_params(&resource_type)
                    .is_none_or(|params| params.is_empty())
            {
                if explicit && (lenient || organized) {
                    // Organized output may omit what cannot join a resource block.
                    params.ignored.push(format!(
                        "Omitted {resource_type}: it is outside the Patient compartment"
                    ));
                    continue;
                }
                if explicit {
                    return Err(OperationError::InvalidParameters(format!(
                        "{resource_type} is outside the supported Patient export compartment"
                    )));
                }
                continue;
            }
            match context.policy_context(
                state,
                FhirOperation::Search,
                &resource_type,
                None,
                &SearchParams::new(),
            ) {
                Ok(_) => permitted.push(resource_type),
                Err(error) if error.is_forbidden() && !explicit => {}
                Err(error) => return Err(error),
            }
        }
        if permitted.is_empty() {
            return Err(
                ApiError::forbidden("No search grant permits an export resource type").into(),
            );
        }
        // Blocks are headed by Patients and Provenance is searched separately, so
        // both need a grant of their own even when `_type` leaves them out.
        if organized {
            context.policy_context(
                state,
                FhirOperation::Search,
                "Patient",
                None,
                &SearchParams::new(),
            )?;
        }
        if params.associated_data.is_some()
            && let Err(error) = context.policy_context(
                state,
                FhirOperation::Search,
                "Provenance",
                None,
                &SearchParams::new(),
            )
        {
            if !(lenient && error.is_forbidden()) {
                return Err(error);
            }
            params.associated_data = None;
            params
                .ignored
                .push("Ignored includeAssociatedData: Provenance is not readable".into());
        }
        let registry = state.search_config.config().registry.snapshot();
        for (resource_type, query) in params
            .get_type_filters()
            .map_err(OperationError::InvalidParameters)?
        {
            if !permitted.contains(&resource_type) {
                return Err(OperationError::InvalidParameters(format!(
                    "_typeFilter resource {resource_type} is not selected for export"
                )));
            }
            for (name, _) in url::form_urlencoded::parse(query.as_bytes()) {
                if matches!(
                    name.as_ref(),
                    "_sort"
                        | "_count"
                        | "_offset"
                        | "_total"
                        | "_summary"
                        | "_elements"
                        | "_format"
                ) || name.starts_with("_include")
                    || name.starts_with("_revinclude")
                {
                    return Err(OperationError::InvalidParameters(
                        "_typeFilter cannot contain search response parameters".into(),
                    ));
                }
                let root = name.split([':', '.']).next().unwrap_or_default();
                if !name.starts_with("_has:") && registry.get(&resource_type, root).is_none() {
                    return Err(OperationError::InvalidParameters(format!(
                        "Unsupported _typeFilter parameter {resource_type}.{name}"
                    )));
                }
            }
        }
        permitted.sort();
        permitted.dedup();
        params.resource_types = Some(permitted.join(","));

        let s3_destination = params
            .s3_destination
            .take()
            .or_else(|| self.config.s3.clone());
        if let Some(destination) = &s3_destination {
            check_destination(state, destination)
                .await
                .map_err(ApiError::forbidden)?;
        }

        // Store job parameters as JSON for the async job
        // The async job manager will assign its own job ID
        let job_params = json!({
            "level": level.to_string(),
            "params": params,
            "config": {
                "export_path": self.config.export_path,
                "s3": s3_destination,
                "max_resources_per_file": self.config.max_resources_per_file,
                "max_files_per_manifest": self.config.max_files_per_manifest,
                "batch_size": self.config.batch_size,
                "max_parallel_types": self.config.max_parallel_types,
                "retention_hours": self.config.retention_hours,
            },
            "spec": self.config.spec_version,
            "separate_status": context.separate_status(),
            "request_url": request_url,
        });

        // Submit to async job manager
        let async_request = AsyncJobRequest {
            request_type: "bulk_export".to_string(),
            method: if context.is_get() { "GET" } else { "POST" }.to_string(),
            url: request_url.to_string(),
            body: Some(job_params),
            headers: None,
            client_id: context.auth().map(|auth| auth.client_id().to_owned()),
            authorization: context.job_authorization(state)?,
        };

        let job_id = state
            .async_job_manager
            .submit_job(async_request)
            .await
            .map_err(|e| OperationError::Internal(format!("Failed to submit export job: {}", e)))?;

        tracing::info!(
            job_id = %job_id,
            level = %level,
            "Bulk export job submitted"
        );

        // Return accepted response with status location
        // The actual response headers are set by the router
        Ok(json!({
            "status": "accepted",
            "job_id": job_id.to_string(),
            "status_url": format!("{}/_async-status/{}", state.fhir_base_url(), job_id),
            "separate_status": context.separate_status(),
        }))
    }

    /// Check if SQL on FHIR is enabled
    fn check_sql_on_fhir_enabled(&self) -> Result<(), OperationError> {
        if !self.sql_on_fhir_enabled {
            return Err(OperationError::NotSupported(
                "SQL on FHIR export is not enabled. Please set sql_on_fhir.enabled = true in configuration.".to_string(),
            ));
        }
        if !self.config.enabled {
            return Err(OperationError::NotSupported(
                "Bulk export is disabled on this server".to_string(),
            ));
        }
        Ok(())
    }

    /// Extract ViewDefinition from Parameters resource
    fn extract_view_definition(&self, params: &Value) -> Result<ViewDefinition, OperationError> {
        let parameters = params
            .get("parameter")
            .and_then(|p| p.as_array())
            .ok_or_else(|| {
                OperationError::InvalidParameters("Missing 'parameter' array".to_string())
            })?;

        for param in parameters {
            let name = param.get("name").and_then(|n| n.as_str());
            if name == Some("viewDefinition")
                && let Some(resource) = param.get("resource")
            {
                return ViewDefinition::from_json(resource).map_err(|e| {
                    OperationError::InvalidParameters(format!("Invalid ViewDefinition: {}", e))
                });
            }
        }

        Err(OperationError::InvalidParameters(
            "Missing 'viewDefinition' parameter".to_string(),
        ))
    }

    /// Submit a ViewDefinition export job
    async fn submit_viewdefinition_export(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        view_def: ViewDefinition,
        _request_url: &str,
    ) -> Result<Value, OperationError> {
        super::super::sof::ViewDefinitionExportOperation::new(
            self.sql_on_fhir_enabled,
            self.config.clone(),
        )
        .submit_export(state, context, view_def, _request_url)
        .await
    }
}

#[async_trait]
impl OperationHandler for ExportOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        match (level, resource_type) {
            (OperationLevel::System, _)
            | (OperationLevel::Type, Some("Patient"))
            | (OperationLevel::Instance, Some("Group")) => self.config.enabled,
            (OperationLevel::Type | OperationLevel::Instance, Some("ViewDefinition")) => {
                self.config.enabled && self.sql_on_fhir_enabled
            }
            _ => false,
        }
    }

    fn code(&self) -> &str {
        "export"
    }

    /// System-level export: GET /$export
    async fn handle_system(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let export_params = self.parse_params(params, context.lenient())?;
        let request_url = format!("{}/fhir/$export", state.base_url);

        self.submit_export(
            state,
            context,
            BulkExportLevel::System,
            export_params,
            &request_url,
        )
        .await
    }

    /// Type-level export: GET /Patient/$export or POST /ViewDefinition/$export
    async fn handle_type(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        match resource_type {
            "Patient" => {
                let export_params = self.parse_params(params, context.lenient())?;
                let request_url = format!("{}/fhir/Patient/$export", state.base_url);

                self.submit_export(
                    state,
                    context,
                    BulkExportLevel::Patient,
                    export_params,
                    &request_url,
                )
                .await
            }
            "ViewDefinition" => {
                self.check_sql_on_fhir_enabled()?;
                let view_def = self.extract_view_definition(params)?;
                let request_url = format!("{}/fhir/ViewDefinition/$export", state.base_url);
                self.submit_viewdefinition_export(state, context, view_def, &request_url)
                    .await
            }
            _ => Err(OperationError::NotSupported(format!(
                "$export is only supported on Patient or ViewDefinition, not {}",
                resource_type
            ))),
        }
    }

    /// Instance-level export: GET /Group/{id}/$export or POST /ViewDefinition/{id}/$export
    async fn handle_instance(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        resource_type: &str,
        id: &str,
        _params: &Value,
    ) -> Result<Value, OperationError> {
        match resource_type {
            "Group" => {
                let mut export_params = self.parse_params(_params, context.lenient())?;
                export_params.group_id = Some(id.to_string());

                let request_url = format!("{}/fhir/Group/{}/$export", state.base_url, id);

                self.submit_export(
                    state,
                    context,
                    BulkExportLevel::Group,
                    export_params,
                    &request_url,
                )
                .await
            }
            "ViewDefinition" => {
                self.check_sql_on_fhir_enabled()?;

                // Load the ViewDefinition from storage
                let stored = context
                    .read(state, "ViewDefinition", id)
                    .await?
                    .ok_or_else(|| {
                        OperationError::NotFound(format!("ViewDefinition/{} not found", id))
                    })?;

                let view_def = ViewDefinition::from_json(&stored.resource).map_err(|e| {
                    OperationError::Internal(format!("Invalid stored ViewDefinition: {}", e))
                })?;

                let request_url = format!("{}/fhir/ViewDefinition/{}/$export", state.base_url, id);

                self.submit_viewdefinition_export(state, context, view_def, &request_url)
                    .await
            }
            _ => Err(OperationError::NotSupported(format!(
                "$export is only supported on Group or ViewDefinition instances, not {}",
                resource_type
            ))),
        }
    }
}

/// Where finished output files go: one manifest at the end, or pages as they close.
enum ManifestSink {
    Whole(Vec<ManifestFile>),
    Paged(ManifestPages),
}

/// One running export: what it selects, and the files written so far.
struct ExportRun<'a> {
    state: &'a AppState,
    context: &'a OperationContext,
    job_id: Uuid,
    params: &'a BulkExportParams,
    level: BulkExportLevel,
    batch_size: u32,
    started_at: DateTime<Utc>,
    writer: NdjsonWriter,
    sink: ManifestSink,
    deleted: Vec<ManifestFile>,
    outcome: Vec<ManifestFile>,
    /// Exported with the resources they describe rather than as a type of their own.
    provenance: Option<AssociatedData>,
    written_provenance: HashSet<String>,
    /// Root elements `_elements` must keep per type: the schema's mandatory ones.
    mandatory: HashMap<String, HashSet<String>>,
    /// Resources selected through a linked Patient outside their block.
    unplaced: usize,
}

/// Execute a bulk export job
///
/// This function is called by the async job executor to perform the actual export.
pub async fn execute_bulk_export(
    state: AppState,
    job_id: Uuid,
    params: Value,
) -> Result<Value, String> {
    tracing::info!(job_id = %job_id, "Starting bulk export execution");
    let context = OperationContext::for_job(&state, job_id)
        .await
        .map_err(|error| error.to_string())?;

    // Parse job parameters
    let level: BulkExportLevel = params
        .get("level")
        .and_then(|v| v.as_str())
        .and_then(|s| match s {
            "system" => Some(BulkExportLevel::System),
            "patient" => Some(BulkExportLevel::Patient),
            "group" => Some(BulkExportLevel::Group),
            _ => None,
        })
        .ok_or_else(|| "Missing or invalid export level".to_string())?;

    let export_params: BulkExportParams = params
        .get("params")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .ok_or_else(|| "Missing or invalid export params".to_string())?;
    let spec: BulkSpecVersion = serde_json::from_value(params["spec"].clone()).unwrap_or_default();

    let started_at = Utc::now();
    let group_members = if level == BulkExportLevel::Group {
        let group_id = export_params
            .group_id
            .as_deref()
            .ok_or("Missing Group instance")?;
        Some(
            crate::operations::group::resolve_membership(
                &state,
                &context,
                group_id,
                OffsetDateTime::now_utc(),
            )
            .await
            .map_err(|error| error.to_string())?
            .patient_ids,
        )
    } else {
        None
    };
    // `patient` narrows the selection; it was checked against the Group at kick-off.
    let selected = if export_params.patients.is_empty() {
        group_members
    } else {
        Some(export_params.patients.clone())
    };

    let bucket = match job_destination(Some(&params))? {
        Some(destination) => Some(ExportBucket::open_for_upload(&state, destination).await?),
        None => None,
    };
    let config = params.get("config").ok_or("Missing config")?;
    // Jobs submitted before this setting existed retain sequential execution.
    let parallelism = config["max_parallel_types"]
        .as_u64()
        .unwrap_or(1)
        .clamp(1, 16) as usize;
    let parallel_s3 = bucket.is_some()
        && parallelism > 1
        && level == BulkExportLevel::System
        && !export_params.allow_partial_manifests;
    let export_path = config
        .get("export_path")
        .and_then(|v| v.as_str())
        .ok_or("Missing export_path")?;
    let max_resources_per_file = config
        .get("max_resources_per_file")
        .and_then(|v| v.as_u64())
        .unwrap_or(100_000) as usize;
    let batch_size = config
        .get("batch_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(1000) as usize;

    if batch_size == 0 || batch_size > u32::MAX as usize {
        return Err("Export batch size must fit a positive search page".into());
    }

    let request_url = params
        .get("request_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let header = ManifestHeader {
        spec,
        transaction_time: started_at,
        request: request_url.to_owned(),
        requires_access_token: context.auth().is_some(),
        organized_by: export_params.organize_output_by.clone(),
    };
    let sink = if export_params.allow_partial_manifests {
        let per_page = config["max_files_per_manifest"].as_u64().unwrap_or(100) as usize;
        let status_url = format!("{}/_async-status/{job_id}", state.fhir_base_url());
        ManifestSink::Paged(
            ManifestPages::new(export_path, job_id, header.clone(), per_page, &status_url).await?,
        )
    } else {
        ManifestSink::Whole(Vec::new())
    };

    // Create NDJSON writer
    let writer = NdjsonWriter::for_destination(export_path, job_id, max_resources_per_file, bucket)
        .await
        .map_err(|e| format!("Failed to create NDJSON writer: {}", e))?;

    // Determine resource types to export
    let mut resource_types = if export_params.get_resource_types().is_empty() {
        // Get all resource types from storage if not specified
        get_all_resource_types(&state).await?
    } else {
        export_params.get_resource_types()
    };

    // A Patient-level export owes the Provenance of every resource in the compartment,
    // not only the ones targeting a Patient, so it follows the exported resources.
    let provenance = export_params.associated_data.or_else(|| {
        (level != BulkExportLevel::System
            && resource_types.len() > 1
            && resource_types.iter().any(|name| name == "Provenance"))
        .then_some(AssociatedData::RelevantProvenanceResources)
    });
    if provenance.is_some() {
        resource_types.retain(|name| name != "Provenance");
    }

    tracing::info!(
        job_id = %job_id,
        resource_types = ?resource_types,
        "Exporting resource types"
    );

    let new_run = |writer, sink| ExportRun {
        state: &state,
        context: &context,
        job_id,
        params: &export_params,
        level,
        batch_size: batch_size as u32,
        started_at,
        writer,
        sink,
        deleted: Vec::new(),
        outcome: Vec::new(),
        provenance,
        written_provenance: HashSet::new(),
        mandatory: HashMap::new(),
        unplaced: 0,
    };
    let mut run = new_run(writer, sink);
    if export_params.organize_output_by.is_some() {
        run.export_blocks(&resource_types, selected).await?;
    } else if parallel_s3 && provenance.is_none() && resource_types.len() > 1 {
        // Poll in the job task: cancellation drops outstanding branches and the
        // execution claim stays in scope. Only the coordinator writes progress.
        let mut order = resource_types.clone();
        largest_first(&state, &mut order).await;
        let mut pending = stream::iter(order)
            .map(|name| {
                let mut branch = new_run(
                    run.writer.for_independent_type(),
                    ManifestSink::Whole(Vec::new()),
                );
                async move {
                    branch.export_one(&name, None).await?;
                    let ManifestSink::Whole(files) = branch.sink else {
                        unreachable!()
                    };
                    Ok::<_, String>(files)
                }
            })
            .buffer_unordered(parallelism);
        let mut completed = 0;
        let mut output = Vec::new();
        while let Some(files) = pending.next().await {
            output.extend(files?);
            completed += 1;
            run.report_progress(completed, resource_types.len()).await;
        }
        // finish() stably sorts by type, preserving file order within each type.
        run.sink = ManifestSink::Whole(output);
    } else {
        run.export_types(&resource_types, selected.as_deref())
            .await?;
    }
    run.write_deleted(&resource_types).await?;
    run.write_messages().await?;
    let result = run.finish(&header).await?;
    tracing::info!(job_id = %job_id, "Bulk export completed");
    Ok(result)
}

/// Planner statistics are scheduling hints, never a filter. Missing or stale
/// estimates must not exclude empty-looking tables or change authorization.
async fn largest_first(state: &AppState, types: &mut [String]) {
    let names: Vec<_> = types.iter().map(|name| name.to_ascii_lowercase()).collect();
    let rows = sqlx_core::query_as::query_as::<_, (String, i32)>(
        "SELECT relname::text, relpages FROM pg_catalog.pg_class
         WHERE relnamespace = 'public'::regnamespace AND relname = ANY($1::text[])",
    )
    .bind(names)
    .fetch_all(&*state.db_pool)
    .await;
    if let Ok(rows) = rows {
        let sizes: HashMap<_, _> = rows.into_iter().collect();
        types.sort_by_cached_key(|name| {
            std::cmp::Reverse(sizes.get(&name.to_ascii_lowercase()).copied().unwrap_or(0))
        });
    }
}

impl ExportRun<'_> {
    fn file_url(&self, name: &str) -> String {
        format!(
            "{}/_bulk-files/{}/{name}",
            self.state.fhir_base_url(),
            self.job_id
        )
    }

    /// File finished output, publishing it right away when pages are in use.
    async fn collect_closed(&mut self) -> Result<(), String> {
        for ClosedFile {
            key,
            path,
            count,
            bytes,
        } in self.writer.take_closed()
        {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Invalid export file name")?;
            let mut file = ManifestFile {
                resource_type: None,
                url: self.file_url(name),
                count,
                bytes,
                severities: Vec::new(),
            };
            match key.as_str() {
                DELETED_FILE => self.deleted.push(file),
                OUTCOME_FILE => {
                    file.resource_type = Some("OperationOutcome".into());
                    file.severities = self.message_severities();
                    self.outcome.push(file);
                }
                PATIENT_BLOCKS_FILE => self.add_output(file).await?,
                _ => {
                    file.resource_type = Some(key);
                    self.add_output(file).await?;
                }
            }
        }
        Ok(())
    }

    async fn add_output(&mut self, file: ManifestFile) -> Result<(), String> {
        match &mut self.sink {
            ManifestSink::Whole(files) => {
                files.push(file);
                Ok(())
            }
            ManifestSink::Paged(pages) => pages.add(file).await,
        }
    }

    async fn export_one(
        &mut self,
        resource_type: &str,
        selected: Option<&[String]>,
    ) -> Result<(), String> {
        let constraint =
            export_membership_constraint(self.state, self.level, selected, resource_type)?;
        let search = export_search_params(
            resource_type,
            self.params,
            self.batch_size,
            constraint,
            self.started_at,
        )?;
        self.export_type(resource_type, &search).await?;
        self.writer
            .close(resource_type)
            .await
            .map_err(|error| format!("Failed to write resource: {error}"))?;
        self.collect_closed().await
    }

    async fn report_progress(&self, completed: usize, total: usize) {
        let progress = completed as f32 / total as f32;
        if let Err(e) = self
            .state
            .async_job_manager
            .update_progress(self.job_id, progress)
            .await
        {
            tracing::warn!(error = %e, "Failed to update job progress");
        }
    }

    async fn export_types(
        &mut self,
        resource_types: &[String],
        selected: Option<&[String]>,
    ) -> Result<(), String> {
        for (index, resource_type) in resource_types.iter().enumerate() {
            self.export_one(resource_type, selected).await?;
            self.report_progress(index + 1, resource_types.len()).await;
        }
        if self.provenance.is_some() {
            self.writer
                .close("Provenance")
                .await
                .map_err(|error| format!("Failed to write resource: {error}"))?;
            self.collect_closed().await?;
        }
        Ok(())
    }

    /// One page of a search read in `_id` order, after the given id. Seeking keeps
    /// each page's cost flat and, unlike an offset, skips nothing when a resource
    /// is updated out of the result while the export runs.
    async fn page(
        &self,
        resource_type: &str,
        params: &SearchParams,
        after: Option<&str>,
    ) -> Result<RawSearchResult, String> {
        let mut search = params.clone();
        if search.sort.is_none() {
            search = search.with_sort("_id", false);
        }
        if let Some(after) = after {
            let seek = SearchConstraint::IdAfter(after.to_owned());
            search.constraint = Some(match search.constraint.take() {
                Some(existing) => SearchConstraint::And(vec![existing, seek]),
                None => seek,
            });
        }
        self.context
            .search_raw(self.state, resource_type, &search)
            .await
            .map_err(|e| format!("Search failed for {resource_type}: {e}"))
    }

    /// Export a single resource type to NDJSON files
    async fn export_type(
        &mut self,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<(), String> {
        let mut after: Option<String> = None;
        loop {
            let result = self.page(resource_type, params, after.as_deref()).await?;
            let Some(last) = result.entries.last() else {
                break;
            };
            after = Some(last.id.clone());
            let mut targets = Vec::new();
            for entry in &result.entries {
                if self.params.elements.is_empty() {
                    self.writer
                        .write_raw(resource_type, &entry.resource_json)
                        .await
                } else {
                    let resource = parse_stored(entry)?;
                    let line = self.project(resource_type, &resource).await?;
                    self.writer.write_resource(resource_type, &line).await
                }
                .map_err(|e| format!("Failed to write resource: {e}"))?;
                if self.provenance.is_some() {
                    targets.push(format!("{resource_type}/{}", entry.id));
                }
            }
            for provenance in self.provenance_of(&targets).await? {
                self.writer
                    .write_resource("Provenance", &provenance)
                    .await
                    .map_err(|e| format!("Failed to write resource: {e}"))?;
            }
            self.collect_closed().await?;
            // Check if we've retrieved all resources
            if !result.has_more {
                break;
            }
        }
        Ok(())
    }

    /// `_elements`: keep what was asked for and what the type cannot do without,
    /// and tag the rest of the resource as missing.
    async fn project<'r>(
        &mut self,
        resource_type: &str,
        resource: &'r Value,
    ) -> Result<Cow<'r, Value>, String> {
        if self.params.elements.is_empty() {
            return Ok(Cow::Borrowed(resource));
        }
        if !self.mandatory.contains_key(resource_type) {
            let required = self
                .state
                .model_provider
                .get_schema(resource_type)
                .await
                .and_then(|schema| schema.required.clone())
                .unwrap_or_default();
            self.mandatory
                .insert(resource_type.to_owned(), required.into_iter().collect());
        }
        let mandatory = &self.mandatory[resource_type];
        let requested = |name: &str| {
            self.params
                .elements
                .iter()
                .any(|element| match element.split_once('.') {
                    Some((owner, element)) => owner == resource_type && element == name,
                    None => element == name,
                })
        };
        let keep = |name: &str| {
            let base = name.strip_prefix('_').unwrap_or(name);
            matches!(base, "resourceType" | "id" | "meta")
                || mandatory.contains(base)
                || requested(base)
        };
        let Some(fields) = resource.as_object() else {
            return Ok(Cow::Borrowed(resource));
        };
        let mut projected = Value::Object(
            fields
                .iter()
                .filter(|(name, _)| keep(name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        );
        crate::handlers::add_subsetted_tag(&mut projected);
        Ok(Cow::Owned(projected))
    }

    /// Provenance of `targets` (`Type/id`) that was not written yet.
    async fn provenance_of(&mut self, targets: &[String]) -> Result<Vec<Value>, String> {
        let Some(mode) = self.provenance else {
            return Ok(Vec::new());
        };
        let mut found: HashMap<String, Value> = HashMap::new();
        for chunk in targets.chunks(PROVENANCE_TARGETS) {
            let params = SearchParams::new()
                .with_count(self.batch_size)
                .with_param("target", chunk.join(","))
                .with_param(
                    "_lastUpdated",
                    format!("le{}", self.started_at.to_rfc3339()),
                );
            let mut after: Option<String> = None;
            loop {
                let result = self.page("Provenance", &params, after.as_deref()).await?;
                after = result.entries.last().map(|entry| entry.id.clone());
                let done = !result.has_more || result.entries.is_empty();
                for entry in &result.entries {
                    found.insert(entry.id.clone(), parse_stored(entry)?);
                }
                if done {
                    break;
                }
            }
        }
        let chosen: Vec<&String> = match mode {
            AssociatedData::RelevantProvenanceResources => found.keys().collect(),
            AssociatedData::LatestProvenanceResources => latest_provenance(&found, targets),
        };
        let chosen: Vec<String> = chosen.into_iter().cloned().collect();
        let mut lines = Vec::with_capacity(chosen.len());
        for id in chosen {
            if self.written_provenance.insert(id.clone())
                && let Some(resource) = found.remove(&id)
            {
                lines.push(self.project("Provenance", &resource).await?.into_owned());
            }
        }
        lines.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        Ok(lines)
    }

    /// `organizeOutputBy=Patient`: a header per Patient, then the Patient and what
    /// references it. Resources of one chunk of Patients are fetched together.
    async fn export_blocks(
        &mut self,
        resource_types: &[String],
        selected: Option<Vec<String>>,
    ) -> Result<(), String> {
        if let Some(mut ids) = selected {
            ids.sort();
            ids.dedup();
            let chunks = ids.len().div_ceil(BLOCK_PATIENTS).max(1);
            for (index, chunk) in ids.chunks(BLOCK_PATIENTS).enumerate() {
                self.export_block_chunk(chunk, resource_types).await?;
                let progress = (index + 1) as f32 / chunks as f32;
                if let Err(e) = self
                    .state
                    .async_job_manager
                    .update_progress(self.job_id, progress)
                    .await
                {
                    tracing::warn!(error = %e, "Failed to update job progress");
                }
            }
        } else {
            let search = SearchParams::new()
                .with_count(BLOCK_PATIENTS as u32)
                .with_param(
                    "_lastUpdated",
                    format!("le{}", self.started_at.to_rfc3339()),
                );
            let mut after: Option<String> = None;
            loop {
                let result = self.page("Patient", &search, after.as_deref()).await?;
                let ids: Vec<String> = result.entries.into_iter().map(|entry| entry.id).collect();
                let Some(last) = ids.last() else {
                    break;
                };
                after = Some(last.clone());
                self.export_block_chunk(&ids, resource_types).await?;
                if !result.has_more {
                    break;
                }
            }
        }
        self.writer
            .close(PATIENT_BLOCKS_FILE)
            .await
            .map_err(|error| format!("Failed to write resource: {error}"))?;
        self.collect_closed().await
    }

    async fn export_block_chunk(
        &mut self,
        patients: &[String],
        resource_types: &[String],
    ) -> Result<(), String> {
        let members: HashSet<&str> = patients.iter().map(String::as_str).collect();
        let mut blocks: HashMap<String, Vec<(String, Value)>> = HashMap::new();
        for resource_type in resource_types {
            let constraint = export_membership_constraint(
                self.state,
                BulkExportLevel::Group,
                Some(patients),
                resource_type,
            )?;
            let params = export_search_params(
                resource_type,
                self.params,
                self.batch_size,
                constraint,
                self.started_at,
            )?;
            let mut after: Option<String> = None;
            loop {
                let result = self.page(resource_type, &params, after.as_deref()).await?;
                after = result.entries.last().map(|entry| entry.id.clone());
                let done = !result.has_more || result.entries.is_empty();
                for entry in &result.entries {
                    let resource = parse_stored(entry)?;
                    let owners = block_owners(resource_type, &entry.id, &resource, &members);
                    if owners.is_empty() {
                        self.unplaced += 1;
                        continue;
                    }
                    let line = self.project(resource_type, &resource).await?.into_owned();
                    let target = format!("{resource_type}/{}", entry.id);
                    for owner in owners {
                        blocks
                            .entry(owner)
                            .or_default()
                            .push((target.clone(), line.clone()));
                    }
                }
                if done {
                    break;
                }
            }
        }
        for patient in patients {
            let Some(mut block) = blocks.remove(patient) else {
                continue;
            };
            let own = format!("Patient/{patient}");
            let targets: Vec<String> = block.iter().map(|(target, _)| target.clone()).collect();
            let provenance = self.provenance_of(&targets).await?;
            // The Patient comes right after its header.
            block.sort_by_key(|(target, _)| *target != own);
            let mut lines = Vec::with_capacity(block.len() + provenance.len() + 1);
            lines.push(json!({"resourceType": "Parameters", "parameter": [{
                "name": "header",
                "valueReference": {"reference": own},
            }]}));
            lines.extend(block.into_iter().map(|(_, line)| line));
            lines.extend(provenance);
            self.writer
                .write_block(PATIENT_BLOCKS_FILE, &lines)
                .await
                .map_err(|e| format!("Failed to write resource: {e}"))?;
            self.collect_closed().await?;
        }
        Ok(())
    }

    /// `deleted`: with `_since`, a transaction Bundle per resource deleted since then.
    /// History keeps no search values and no reliable body for a deleted resource, so
    /// only a system level export without `_typeFilter` can tell it matched the request;
    /// the IG lets a server omit the rest.
    async fn write_deleted(&mut self, resource_types: &[String]) -> Result<(), String> {
        let Some(since) = self.params.since else {
            return Ok(());
        };
        if self.level != BulkExportLevel::System || self.params.organize_output_by.is_some() {
            return Ok(());
        }
        let filtered: HashSet<String> = self
            .params
            .get_type_filters()?
            .into_iter()
            .map(|(resource_type, _)| resource_type)
            .collect();
        for resource_type in resource_types {
            if filtered.contains(resource_type) || self.has_filtered_grant(resource_type)? {
                continue;
            }
            self.write_deleted_type(resource_type, since).await?;
        }
        self.writer
            .close(DELETED_FILE)
            .await
            .map_err(|error| format!("Failed to write resource: {error}"))?;
        self.collect_closed().await
    }

    /// Whether the caller sees only part of this type: then a deletion cannot be
    /// shown, because its resource may be outside that part.
    fn has_filtered_grant(&self, resource_type: &str) -> Result<bool, String> {
        let Some(policy) = self
            .context
            .policy_context(
                self.state,
                FhirOperation::Search,
                resource_type,
                None,
                &SearchParams::new(),
            )
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        crate::authorization::query_visibility(
            &policy,
            &self.state.compartment_registry,
            &self.state.base_url,
        )
        .map(|visibility| visibility.is_some())
        .map_err(|error| error.to_string())
    }

    async fn write_deleted_type(
        &mut self,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> Result<(), String> {
        let end = to_offset(self.started_at)?;
        let until = self.params.until.map(to_offset).transpose()?;
        let mut deleted = Vec::new();
        let mut seen = HashSet::new();
        let mut offset = 0u32;
        loop {
            let mut history = HistoryParams::new().since(to_offset(since)?);
            history.count = Some(self.batch_size);
            history.offset = Some(offset);
            let entries = self
                .state
                .storage
                .history(resource_type, None, &history)
                .await
                .map_err(|error| format!("History failed for {resource_type}: {error}"))?
                .entries;
            if entries.is_empty() {
                break;
            }
            offset = offset.saturating_add(entries.len() as u32);
            for entry in entries {
                let at = entry.resource.last_updated;
                if entry.method == HistoryMethod::Delete
                    && at <= end
                    && until.is_none_or(|until| at < until)
                    && seen.insert(entry.resource.id.clone())
                {
                    deleted.push(entry.resource.id);
                }
            }
        }
        // A resource written again since then is in `output`, and must not be here too.
        let live: HashSet<String> = self
            .state
            .storage
            .read_many(resource_type, &deleted)
            .await
            .map_err(|error| format!("Read failed for {resource_type}: {error}"))?
            .into_iter()
            .map(|resource| resource.id)
            .collect();
        deleted.sort();
        for id in deleted.iter().filter(|id| !live.contains(*id)) {
            let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": [{
                "request": {"method": "DELETE", "url": format!("{resource_type}/{id}")},
            }]});
            self.writer
                .write_resource(DELETED_FILE, &bundle)
                .await
                .map_err(|e| format!("Failed to write resource: {e}"))?;
        }
        Ok(())
    }

    /// One OperationOutcome per ignored parameter, as the IG recommends, plus a note
    /// about anything organized output had to leave out.
    async fn write_messages(&mut self) -> Result<(), String> {
        let mut messages: Vec<(&str, &str, String)> = self
            .params
            .ignored
            .iter()
            .map(|message| ("warning", "not-supported", message.clone()))
            .collect();
        if self.unplaced > 0 {
            messages.push((
                "information",
                "informational",
                format!(
                    "Omitted {} resources that reference no Patient of the export directly",
                    self.unplaced
                ),
            ));
        }
        for (severity, code, diagnostics) in messages {
            let outcome = json!({"resourceType": "OperationOutcome", "issue": [{
                "severity": severity, "code": code, "diagnostics": diagnostics,
            }]});
            self.writer
                .write_resource(OUTCOME_FILE, &outcome)
                .await
                .map_err(|e| format!("Failed to write resource: {e}"))?;
        }
        self.writer
            .close(OUTCOME_FILE)
            .await
            .map_err(|error| format!("Failed to write resource: {error}"))?;
        self.collect_closed().await
    }

    fn message_severities(&self) -> Vec<(String, usize)> {
        let mut counts = Vec::new();
        if !self.params.ignored.is_empty() {
            counts.push(("warning".to_owned(), self.params.ignored.len()));
        }
        if self.unplaced > 0 {
            counts.push(("information".to_owned(), 1));
        }
        counts
    }

    async fn finish(mut self, header: &ManifestHeader) -> Result<Value, String> {
        self.writer
            .close_all()
            .await
            .map_err(|e| format!("Failed to finish writing: {e}"))?;
        self.collect_closed().await?;
        match self.sink {
            ManifestSink::Whole(mut output) => {
                // Stable: the files of one type stay in the order they were written.
                output.sort_by(|left, right| left.resource_type.cmp(&right.resource_type));
                Ok(header.document(&output, &self.deleted, &self.outcome))
            }
            ManifestSink::Paged(pages) => pages.finish(&self.deleted, &self.outcome).await,
        }
    }
}

fn parse_stored(entry: &RawStoredResource) -> Result<Value, String> {
    serde_json::from_str(&entry.resource_json)
        .map_err(|error| format!("Stored {} is not JSON: {error}", entry.id))
}

/// Get all available resource types from storage
async fn get_all_resource_types(state: &AppState) -> Result<Vec<String>, String> {
    let mut types: Vec<_> = state
        .resource_type_set
        .load()
        .iter()
        .filter(|resource_type| octofhir_api::is_standard_fhir_resource(resource_type))
        .cloned()
        .collect();
    types.sort();
    Ok(types)
}

fn export_membership_constraint(
    state: &AppState,
    level: BulkExportLevel,
    patient_ids: Option<&[String]>,
    resource_type: &str,
) -> Result<Option<SearchConstraint>, String> {
    if level == BulkExportLevel::System {
        return Ok(None);
    }
    let definition = state
        .compartment_registry
        .get("Patient")
        .map_err(|error| error.to_string())?;
    let parameters = definition
        .get_inclusion_params(resource_type)
        .unwrap_or_default()
        .to_vec();
    if resource_type != "Patient" && parameters.is_empty() {
        return Err(format!(
            "{resource_type} is outside the supported Patient export compartment"
        ));
    }
    // `patient` narrows a Patient level export the way membership narrows a Group's.
    Ok(Some(match (level, patient_ids) {
        (BulkExportLevel::Patient, None) => SearchConstraint::AllPatients {
            fhir_base_url: state.fhir_base_url(),
            parameters,
        },
        (_, Some(patient_ids)) => SearchConstraint::LinkedPatients {
            patient_ids: patient_ids.to_vec(),
            fhir_base_url: state.fhir_base_url(),
            parameters,
        },
        (_, None) => return Err("Missing resolved Group membership".into()),
    }))
}

/// Native disjunctions preserve repeated type filters while grants and
/// compartment membership remain independent conjunctions.
fn export_search_params(
    resource_type: &str,
    params: &BulkExportParams,
    count: u32,
    membership: Option<SearchConstraint>,
    started_at: DateTime<Utc>,
) -> Result<SearchParams, String> {
    let mut search = SearchParams::new()
        .with_count(count)
        .with_sort("_id", false);
    let mut constraints = membership.into_iter().collect::<Vec<_>>();
    let mut filters = Vec::new();
    for (filter_type, query) in params.get_type_filters()? {
        if filter_type == resource_type {
            let mut parameters: HashMap<String, Vec<String>> = HashMap::new();
            for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
                parameters
                    .entry(key.into_owned())
                    .or_default()
                    .push(value.into_owned());
            }
            filters.push(SearchConstraint::Query(parameters));
        }
    }
    if !filters.is_empty() {
        constraints.push(SearchConstraint::Or(filters));
    }
    search.constraint = Some(SearchConstraint::And(constraints));
    if let Some(since) = &params.since {
        search = search.with_param("_lastUpdated", format!("gt{}", since.to_rfc3339()));
    }
    if let Some(until) = &params.until {
        search = search.with_param("_lastUpdated", format!("lt{}", until.to_rfc3339()));
    }
    Ok(search.with_param("_lastUpdated", format!("le{}", started_at.to_rfc3339())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_export_parameters_select_a_destination_and_require_both_values() {
        let operation = ExportOperation::new(BulkExportConfig::default());
        let get = json!({"_storageProvider": "local-rustfs", "_storageBucket": "private-a"});
        let post = json!({"resourceType": "Parameters", "parameter": [
            {"name": "_storageProvider", "valueString": "local-rustfs"},
            {"name": "_storageBucket", "valueString": "private-b"}
        ]});
        for (input, expected) in [(get, "private-a"), (post, "private-b")] {
            let destination = operation
                .parse_params(&input, false)
                .unwrap()
                .s3_destination
                .unwrap();
            assert_eq!(destination.provider, "local-rustfs");
            assert_eq!(destination.bucket, expected);
        }

        for invalid in [
            json!({"_storageProvider": "local-rustfs"}),
            json!({"_storageProvider": "local-rustfs", "_storageBucket": "../other"}),
        ] {
            assert!(operation.parse_params(&invalid, true).is_err());
        }
    }
}
