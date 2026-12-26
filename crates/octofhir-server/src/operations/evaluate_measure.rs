//! FHIR Measure evaluation. The server resolves authorized resources and executes
//! CQL. Population scoring and report assembly live in `octofhir_measure`.

use async_trait::async_trait;
use chrono::Utc;
use futures_util::{StreamExt, TryStreamExt, stream};
use indexmap::IndexMap;
use octofhir_core::fhir_reference::parse_reference;
use octofhir_cql_service::CqlService;
use octofhir_storage::{SearchConstraint, SearchParams, StoredResource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::cql::{map_cql_error, scoped_service};
use super::handler::OperationLevel;
use super::{OperationContext, OperationError, OperationHandler};
use crate::server::AppState;
use octofhir_measure::{MeasureError, Plan, ReportContext, composite};

/// Subjects evaluated by one compiled library on one blocking thread.
const SUBJECT_CHUNK: usize = 32;

/// Chunks evaluated at once.
const CHUNK_CONCURRENCY: usize = 4;

impl From<MeasureError> for OperationError {
    fn from(error: MeasureError) -> Self {
        match error {
            MeasureError::InvalidParameters(message) => Self::InvalidParameters(message),
            MeasureError::NotSupported(message) => Self::NotSupported(message),
        }
    }
}

/// What a request asks for.
struct Request {
    period: (String, String),
    report_type: Option<String>,
    subject: Option<String>,
    /// The patients of a `subjectGroup`, in place of `subject`.
    members: Option<Vec<String>>,
    reporter: Option<String>,
    location: Option<String>,
}

fn parameter<'a>(params: &'a Value, name: &str) -> Option<&'a Value> {
    params["parameter"]
        .as_array()?
        .iter()
        .find(|parameter| parameter["name"] == name)
}

pub(super) fn text_parameter<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    parameter(params, name)?
        .as_object()?
        .iter()
        .find(|(key, _)| key.starts_with("value"))?
        .1
        .as_str()
}

/// A date widened to the instant at the start or end of that day.
fn instant(value: &str, end: bool) -> String {
    if value.contains('T') {
        return value.to_owned();
    }
    let date = match value.len() {
        4 if end => format!("{value}-12-31"),
        4 => format!("{value}-01-01"),
        _ => value.to_owned(),
    };
    let time = if end { "23:59:59.999" } else { "00:00:00.000" };
    format!("{date}T{time}Z")
}

impl Request {
    fn parse(params: &Value) -> Result<Self, OperationError> {
        let required = |name: &str| {
            text_parameter(params, name)
                .ok_or_else(|| OperationError::InvalidParameters(format!("{name} is required")))
        };
        Ok(Self {
            period: (
                instant(required("periodStart")?, false),
                instant(required("periodEnd")?, true),
            ),
            report_type: text_parameter(params, "reportType").map(str::to_owned),
            subject: text_parameter(params, "subject").map(str::to_owned),
            members: None,
            reporter: text_parameter(params, "reporter").map(str::to_owned),
            location: text_parameter(params, "location").map(str::to_owned),
        })
    }
}

async fn read_patients(
    state: &AppState,
    context: &OperationContext,
    ids: &[String],
) -> Result<Vec<StoredResource>, OperationError> {
    let mut patients = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(500) {
        patients.extend(context.read_many(state, "Patient", chunk).await?);
    }
    Ok(patients)
}

/// Every Patient the caller may read, in id order.
async fn all_patients(
    state: &AppState,
    context: &OperationContext,
) -> Result<Vec<StoredResource>, OperationError> {
    let mut patients = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut search = SearchParams::new().with_count(500).with_sort("_id", false);
        search.constraint = after.clone().map(SearchConstraint::IdAfter);
        let result = context.search(state, "Patient", &search).await?;
        after = result.entries.last().map(|patient| patient.id.clone());
        let done = !result.has_more || result.entries.is_empty();
        patients.extend(result.entries);
        if done {
            return Ok(patients);
        }
    }
}

/// The canonical of a Measure's library and its CQL text.
pub(super) async fn measure_library<'m>(
    service: &CqlService,
    measure: &'m Value,
) -> Result<(&'m str, String), OperationError> {
    let library = measure["library"][0]
        .as_str()
        .or_else(|| measure["group"][0]["library"][0].as_str())
        .ok_or_else(|| OperationError::InvalidParameters("The Measure has no library".into()))?;
    let (url, version) = library
        .split_once('|')
        .map_or((library, None), |(url, version)| (url, Some(version)));
    let source = service
        .library_source(url, version)
        .await
        .map_err(map_cql_error)?;
    Ok((library, source))
}

async fn measure_by_url(
    state: &AppState,
    context: &OperationContext,
    url: &str,
) -> Result<Value, OperationError> {
    let (canonical, version) = url
        .split_once('|')
        .map_or((url, None), |(canonical, version)| {
            (canonical, Some(version))
        });
    let mut search = SearchParams::new()
        .with_count(1)
        .with_param("url", canonical);
    if let Some(version) = version {
        search = search.with_param("version", version);
    }
    context
        .search(state, "Measure", &search)
        .await?
        .entries
        .into_iter()
        .next()
        .map(|measure| measure.resource)
        .ok_or_else(|| OperationError::NotFound(format!("Measure {url} not found")))
}

/// Who a request evaluates.
struct Population {
    references: Vec<String>,
    /// The Patient resources, a chunk for each compiled library.
    chunks: Vec<Vec<Value>>,
    /// A report about one person.
    individual: bool,
}

/// The defines of each subject, in chunks.
async fn evaluate_chunks(
    service: &CqlService,
    source: &str,
    chunks: Vec<Vec<Value>>,
    request: &Request,
) -> Result<Vec<Vec<IndexMap<String, Value>>>, OperationError> {
    let period = (request.period.0.as_str(), request.period.1.as_str());
    stream::iter(chunks)
        .map(|chunk| service.evaluate_subjects(source, "Patient", chunk, period))
        .buffered(CHUNK_CONCURRENCY)
        .try_collect()
        .await
        .map_err(map_cql_error)
}

/// R5 turned the score into a choice element, and added `location` and `supplementalData`.
fn score_element(state: &AppState) -> &'static str {
    match state.fhir_version.as_str() {
        "R4" | "R4B" => "measureScore",
        _ => "measureScoreQuantity",
    }
}

fn report_context<'a>(
    state: &AppState,
    measure: &'a Value,
    request: &'a Request,
    population: &'a Population,
    now: &'a str,
) -> ReportContext<'a> {
    ReportContext {
        measure,
        period: &request.period,
        references: &population.references,
        individual: population.individual,
        subject_list: request.report_type.as_deref() == Some("subject-list"),
        score_element: score_element(state),
        now,
        reporter: request.reporter.as_deref(),
        location: request.location.as_deref(),
        subject: request.subject.as_deref(),
    }
}

pub struct EvaluateMeasureOperation;

impl EvaluateMeasureOperation {
    pub fn new() -> Self {
        Self
    }

    /// The subjects and whether this is a report about one person.
    async fn subjects(
        &self,
        state: &AppState,
        context: &OperationContext,
        subject: Option<&str>,
    ) -> Result<(Vec<StoredResource>, bool), OperationError> {
        let Some(subject) = subject else {
            return Ok((all_patients(state, context).await?, false));
        };
        let reference = parse_reference(subject, Some(&state.fhir_base_url()))
            .map_err(|_| OperationError::InvalidParameters(format!("Invalid subject {subject}")))?;
        match reference.resource_type.as_str() {
            "Patient" => {
                let patient = context
                    .read(state, "Patient", &reference.id)
                    .await?
                    .ok_or_else(|| OperationError::NotFound(format!("{subject} not found")))?;
                Ok((vec![patient], true))
            }
            "Group" => {
                let members = super::group::resolve_membership(
                    state,
                    context,
                    &reference.id,
                    OffsetDateTime::now_utc(),
                )
                .await?
                .patient_ids;
                Ok((read_patients(state, context, &members).await?, false))
            }
            other => Err(OperationError::InvalidParameters(format!(
                "A subject is a Patient or a Group, not {other}"
            ))),
        }
    }

    async fn evaluate(
        &self,
        state: &AppState,
        context: &OperationContext,
        measure: &Value,
        request: &Request,
    ) -> Result<Value, OperationError> {
        let service = state
            .cql_service
            .as_ref()
            .ok_or_else(|| OperationError::NotSupported("CQL service not enabled".into()))?;
        let service = scoped_service(state, context, service);
        if let Some(method) = composite::Method::of(measure)? {
            return self
                .evaluate_composite(state, context, &service, measure, method, request)
                .await;
        }
        let plan = Plan::parse(measure)?;
        let (_, mut source) = measure_library(&service, measure).await?;
        let prepared = plan.prepare(&mut source)?;
        let mut population = self.population(state, context, request).await?;
        let chunks = std::mem::take(&mut population.chunks);
        let evaluated = evaluate_chunks(&service, &source, chunks, request).await?;
        let now = Utc::now().to_rfc3339();
        let context = report_context(state, measure, request, &population, &now);
        Ok(prepared.score(&context, &evaluated)?)
    }

    /// Who the request is about.
    async fn population(
        &self,
        state: &AppState,
        context: &OperationContext,
        request: &Request,
    ) -> Result<Population, OperationError> {
        let (subjects, individual) = match &request.members {
            Some(members) => (read_patients(state, context, members).await?, false),
            None => {
                self.subjects(state, context, request.subject.as_deref())
                    .await?
            }
        };
        Ok(Population {
            references: subjects
                .iter()
                .map(|patient| format!("Patient/{}", patient.id))
                .collect(),
            chunks: subjects
                .chunks(SUBJECT_CHUNK)
                .map(|chunk| chunk.iter().map(|p| p.resource.clone()).collect())
                .collect(),
            individual,
        })
    }

    /// A composite measure, from the populations of its components.
    async fn evaluate_composite(
        &self,
        state: &AppState,
        context: &OperationContext,
        service: &CqlService,
        measure: &Value,
        method: composite::Method,
        request: &Request,
    ) -> Result<Value, OperationError> {
        let references = composite::components(measure)?;
        let population = self.population(state, context, request).await?;
        let mut components = Vec::with_capacity(references.len());
        for reference in &references {
            let component = measure_by_url(state, context, reference.canonical).await?;
            let plan = reference.prepare(measure, &component)?;
            let (_, source) = measure_library(service, &component).await?;
            let evaluated =
                evaluate_chunks(service, &source, population.chunks.clone(), request).await?;
            components.push(plan.classify(&evaluated));
        }
        let outcome = composite::evaluate(method, &components, &population.references);
        let now = Utc::now().to_rfc3339();
        let context = report_context(state, measure, request, &population, &now);
        Ok(outcome.report(&context))
    }
}

impl Default for EvaluateMeasureOperation {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OperationHandler for EvaluateMeasureOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        matches!(level, OperationLevel::Type | OperationLevel::Instance)
            && resource_type == Some("Measure")
    }

    fn code(&self) -> &str {
        "evaluate-measure"
    }

    /// `Measure/$evaluate-measure?measure=`: the Measure by canonical URL.
    async fn handle_type(
        &self,
        state: &AppState,
        context: &OperationContext,
        _resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let url = text_parameter(params, "measure").ok_or_else(|| {
            OperationError::InvalidParameters("measure is required at this level".into())
        })?;
        let measure = measure_by_url(state, context, url).await?;
        self.evaluate(state, context, &measure, &Request::parse(params)?)
            .await
    }

    async fn handle_instance(
        &self,
        state: &AppState,
        context: &OperationContext,
        _resource_type: &str,
        id: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let measure = context
            .read(state, "Measure", id)
            .await?
            .ok_or_else(|| OperationError::NotFound(format!("Measure/{id} not found")))?;
        self.evaluate(state, context, &measure.resource, &Request::parse(params)?)
            .await
    }
}

/// `Measure/$evaluate` (R6): any number of measures, the reports as Bundles organized by
/// subject in the `return` parameters.
pub struct EvaluateOperation;

impl EvaluateOperation {
    /// The report type asked for, or the default for this subject. `subject` and
    /// `population` are the older names the definition keeps for compatibility.
    fn report_type(params: &Value, group: bool) -> Result<&'static str, OperationError> {
        let subject = text_parameter(params, "subject");
        match text_parameter(params, "reportType") {
            Some("individual" | "subject") => Ok("individual"),
            Some("summary" | "population") => Ok("summary"),
            Some("subject-list") => Ok("subject-list"),
            Some(other) => Err(OperationError::InvalidParameters(format!(
                "Unknown reportType {other}"
            ))),
            None if subject.is_some() && !group => Ok("individual"),
            None => Ok("summary"),
        }
    }

    /// The patients of a `subjectGroup`: a Group sent with the request, not stored here.
    fn subject_group(
        state: &AppState,
        params: &Value,
    ) -> Result<Option<Vec<String>>, OperationError> {
        let Some(parameter) = parameter(params, "subjectGroup") else {
            return Ok(None);
        };
        if text_parameter(params, "subject").is_some() {
            return Err(OperationError::InvalidParameters(
                "subject and subjectGroup cannot go together".into(),
            ));
        }
        let members = super::group::active_members(
            &parameter["resource"],
            &state.fhir_base_url(),
            OffsetDateTime::now_utc(),
        )?;
        members
            .into_iter()
            .map(|member| {
                if member.resource_type == "Patient" {
                    Ok(member.id)
                } else {
                    Err(OperationError::NotSupported(
                        "A subjectGroup lists Patients, not other Groups".into(),
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    async fn bundle(
        state: &AppState,
        context: &OperationContext,
        measures: &[Value],
        request: &Request,
    ) -> Result<Value, OperationError> {
        let mut entry = Vec::with_capacity(measures.len());
        for measure in measures {
            let report = EvaluateMeasureOperation
                .evaluate(state, context, measure, request)
                .await?;
            entry.push(json!({"resource": report}));
        }
        Ok(json!({"name": "return", "resource": {
            "resourceType": "Bundle",
            "type": "collection",
            "entry": entry,
        }}))
    }
}

#[async_trait]
impl OperationHandler for EvaluateOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::Type && resource_type == Some("Measure")
    }

    fn code(&self) -> &str {
        "evaluate"
    }

    async fn handle_type(
        &self,
        state: &AppState,
        context: &OperationContext,
        _resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        for name in ["reporterResource", "manifest"] {
            if parameter(params, name).is_some() {
                return Err(OperationError::NotSupported(format!(
                    "The {name} parameter is not supported"
                )));
            }
        }
        let urls: Vec<&str> = params["parameter"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|parameter| parameter["name"] == "measureUrl")
            .filter_map(|parameter| {
                parameter["valueCanonical"]
                    .as_str()
                    .or_else(|| parameter["valueString"].as_str())
            })
            .collect();
        if urls.is_empty() {
            return Err(OperationError::InvalidParameters(
                "measureUrl is required".into(),
            ));
        }
        let mut measures = Vec::with_capacity(urls.len());
        for url in urls {
            measures.push(measure_by_url(state, context, url).await?);
        }

        let mut request = Request::parse(params)?;
        request.members = Self::subject_group(state, params)?;
        let group = request.members.is_some()
            || request
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("Group/"));
        let report_type = Self::report_type(params, group)?;
        request.report_type = Some(report_type.to_owned());

        let mut bundles = Vec::new();
        if report_type == "individual" {
            let subjects = match request.members.take() {
                Some(members) => read_patients(state, context, &members).await?,
                None => {
                    EvaluateMeasureOperation
                        .subjects(state, context, request.subject.as_deref())
                        .await?
                        .0
                }
            };
            for subject in subjects {
                request.subject = Some(format!("Patient/{}", subject.id));
                bundles.push(Self::bundle(state, context, &measures, &request).await?);
            }
        } else {
            bundles.push(Self::bundle(state, context, &measures, &request).await?);
        }
        Ok(json!({"resourceType": "Parameters", "parameter": bundles}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_type_defaults_by_subject() {
        let params = |parameters: Value| json!({"parameter": parameters});
        let of = |parameters: Value, group| {
            EvaluateOperation::report_type(&params(parameters), group)
                .unwrap()
                .to_owned()
        };
        assert_eq!(of(json!([]), false), "summary");
        assert_eq!(
            of(
                json!([{"name": "subject", "valueString": "Patient/1"}]),
                false
            ),
            "individual"
        );
        assert_eq!(
            of(json!([{"name": "subject", "valueString": "Group/1"}]), true),
            "summary"
        );
        assert_eq!(
            of(
                json!([{"name": "reportType", "valueCode": "population"}]),
                false
            ),
            "summary"
        );
        assert!(
            EvaluateOperation::report_type(
                &params(json!([{"name": "reportType", "valueCode": "x"}])),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn dates_widen_to_the_whole_day() {
        assert_eq!(instant("2024-01-01", false), "2024-01-01T00:00:00.000Z");
        assert_eq!(instant("2024-12-31", true), "2024-12-31T23:59:59.999Z");
        assert_eq!(instant("2024", true), "2024-12-31T23:59:59.999Z");
        assert_eq!(
            instant("2024-05-05T10:00:00Z", true),
            "2024-05-05T10:00:00Z"
        );
    }
}
