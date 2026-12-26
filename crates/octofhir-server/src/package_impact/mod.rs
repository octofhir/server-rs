//! Operator-initiated review. Only installed packages and authorized PostgreSQL
//! snapshots are read. Neither the live validator nor any resource is mutated.

mod access;
mod graph;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use fhir_toolbox::impact::Impact;
use octofhir_api::ApiError;
use octofhir_auth::middleware::AuthContext;
use octofhir_storage::RawStoredResource;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{async_jobs::TrustedJobAuthorization, lifecycle::BackgroundRuntime, server::AppState};

const MAX_ROWS: u32 = 500;
const MAX_DETAILS: usize = 100;
const RETENTION: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) struct Reviews {
    runtime: BackgroundRuntime,
    slots: Arc<Semaphore>,
    jobs: Mutex<HashMap<Uuid, Arc<Job>>>,
}

impl Reviews {
    pub(crate) fn new(runtime: BackgroundRuntime) -> Self {
        Self {
            runtime,
            slots: Arc::new(Semaphore::new(1)),
            jobs: Mutex::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    old: String,
    new: String,
    resource_type: String,
    profile: String,
    limit: u32,
}

impl Request {
    fn check(&self) -> Result<(), ApiError> {
        let (name, _) = graph::split_id(&self.old)?;
        let (other, _) = graph::split_id(&self.new)?;
        if name != other || self.old == self.new {
            return Err(ApiError::bad_request(
                "Select two distinct installed versions of one package",
            ));
        }
        if !(1..=MAX_ROWS).contains(&self.limit)
            || self
                .resource_type
                .parse::<octofhir_core::ResourceType>()
                .is_err()
        {
            return Err(ApiError::bad_request(
                "Expected a FHIR resource type and a limit from 1 to 500",
            ));
        }
        if !self.profile.contains(':')
            || self.profile.contains('|')
            || self.profile.len() > 1024
            || self.profile.chars().any(char::is_whitespace)
        {
            return Err(ApiError::bad_request(
                "Expected an unversioned profile canonical URL",
            ));
        }
        Ok(())
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    total: u32,
    previously_valid: u32,
    newly_invalid: u32,
    newly_valid: u32,
    unchanged_valid: u32,
    unchanged_invalid: u32,
    unresolved: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    id: Uuid,
    status: &'static str,
    summary: Summary,
    affected: Vec<Value>,
    truncated: bool,
    reports_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    graph_digest: Option<String>,
    #[serde(skip)]
    versions: Vec<(String, String)>,
}

impl Report {
    fn empty(id: Uuid, status: &'static str) -> Self {
        Self {
            id,
            status,
            summary: Summary::default(),
            affected: Vec::new(),
            truncated: false,
            reports_truncated: false,
            error: None,
            graph_digest: None,
            versions: Vec::new(),
        }
    }

    fn add(&mut self, id: &str, result: &Value) {
        let s = &mut self.summary;
        s.total += 1;
        s.previously_valid += u32::from(result["before"]["valid"] == true);
        let status = match result["status"].as_str() {
            Some("newly_invalid") => {
                s.newly_invalid += 1;
                "newly_invalid"
            }
            Some("newly_valid") => {
                s.newly_valid += 1;
                return;
            }
            Some("unchanged_valid") => {
                s.unchanged_valid += 1;
                return;
            }
            Some("unchanged_invalid") => {
                s.unchanged_invalid += 1;
                return;
            }
            _ => {
                s.unresolved += 1;
                "unresolved"
            }
        };
        if self.affected.len() >= MAX_DETAILS {
            self.reports_truncated = true;
            return;
        }
        let mut issues = Vec::new();
        for side in ["after", "before"] {
            if side == "before" && status != "unresolved" {
                continue;
            }
            for issue in result[side]["issues"].as_array().into_iter().flatten() {
                if issues.len() >= 10 {
                    self.reports_truncated = true;
                    break;
                }
                // Only structural issue fields. Never retain free-form messages, input values or raw JSON.
                let path: Vec<Value> = issue["path"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(32)
                    .map(|part| {
                        if part.is_u64()
                            || part.as_str().is_some_and(|s| {
                                s.len() <= 128
                                    && s.bytes()
                                        .all(|b| b.is_ascii_alphanumeric() || b"_[]".contains(&b))
                            })
                        {
                            part.clone()
                        } else {
                            json!("?")
                        }
                    })
                    .collect();
                issues.push(json!({"side":side,"code":issue["code"],"path":path}));
            }
        }
        self.affected
            .push(json!({"id":id,"status":status,"issues":issues}));
    }
}

struct Job {
    request: Request,
    owner: TrustedJobAuthorization,
    cancel: CancellationToken,
    report: Mutex<Report>,
}

fn response(code: StatusCode, report: &Report) -> Response {
    (code, [(header::CACHE_CONTROL, "no-store")], Json(report)).into_response()
}

fn principal(
    state: &AppState,
    auth: Option<Extension<Arc<AuthContext>>>,
) -> Result<Arc<AuthContext>, ApiError> {
    let auth = auth
        .map(|Extension(a)| a)
        .filter(|a| !state.is_anonymous_context(a))
        .ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
    access::require(Some(&auth))?;
    if !state.config.packages.impact_enabled {
        return Err(ApiError::forbidden("Package impact is disabled"));
    }
    Ok(auth)
}

async fn fresh(
    state: &AppState,
    owner: &TrustedJobAuthorization,
) -> Result<Arc<AuthContext>, ApiError> {
    let auth = owner
        .resume(state)
        .await?
        .ok_or_else(|| ApiError::forbidden("Delegation required"))?;
    access::require(Some(&auth))?;
    if auth.token_claims.exp <= chrono::Utc::now().timestamp() {
        return Err(ApiError::forbidden("Delegation expired"));
    }
    Ok(auth)
}

fn versions(rows: &[RawStoredResource]) -> Vec<(String, String)> {
    let mut ids: Vec<_> = rows
        .iter()
        .map(|r| (r.id.clone(), r.version_id.clone()))
        .collect();
    ids.sort_unstable();
    ids
}

async fn run(state: &AppState, job: &Job, id: Uuid) -> Result<Report, ApiError> {
    let req = &job.request;
    let auth = fresh(state, &job.owner).await?;
    let (old, new, digest) = graph::load(&state.db_pool, &req.old, &req.new).await?;
    for side in [&old, &new] {
        let mut selected = side
            .package
            .definitions
            .iter()
            .filter(|d| d.json["url"] == req.profile);
        if !selected.next().is_some_and(|d| {
            d.json["type"] == req.resource_type && d.json["derivation"] == "constraint"
        }) || selected.next().is_some()
        {
            return Err(ApiError::bad_request(
                "Select one matching root profile in both guides",
            ));
        }
    }
    let engine = Impact::new(old, new)
        .await
        .map_err(|_| ApiError::bad_request("Cannot prepare the installed guides"))?;
    if Some(engine.version()) != octofhir_fhirschema::FhirVersion::parse(&state.config.fhir.version)
    {
        return Err(ApiError::bad_request(
            "Guides must match the server FHIR release",
        ));
    }
    let (rows, truncated) = access::records(state, auth, &req.resource_type, req.limit).await?;
    let mut report = Report::empty(id, "completed");
    report.graph_digest = Some(digest);
    report.truncated = truncated;
    report.versions = versions(&rows);
    for row in rows {
        let resource: Value = serde_json::from_str(&row.resource_json)
            .map_err(|_| ApiError::internal("Cannot read resource snapshot"))?;
        let result = engine.assess(&resource, Some(&req.profile)).await;
        report.add(&row.id, &result);
        tokio::task::yield_now().await;
    }
    fresh(state, &job.owner).await?;
    Ok(report)
}

pub(crate) async fn start(
    State(state): State<AppState>,
    auth: Option<Extension<Arc<AuthContext>>>,
    Json(request): Json<Request>,
) -> Result<Response, ApiError> {
    let auth = principal(&state, auth)?;
    request.check()?;
    let reviews = &state.package_reviews;
    let permit = reviews
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::conflict("A package review is already running"))?;
    let owner = TrustedJobAuthorization::capture(Some(&auth), false)?;
    let id = Uuid::new_v4();
    let queued = Report::empty(id, "queued");
    let accepted = response(StatusCode::ACCEPTED, &queued);
    let job = Arc::new(Job {
        request,
        owner,
        cancel: CancellationToken::new(),
        report: Mutex::new(queued),
    });
    {
        let mut jobs = reviews.jobs.lock().await;
        if jobs.len() >= 32 {
            return Err(ApiError::conflict("Package review capacity reached"));
        }
        jobs.insert(id, job.clone());
    }
    let runtime = reviews.runtime.clone();
    let worker_state = state.clone();
    let worker = runtime.spawn(async move {
        let _permit = permit;
        {
            let mut report = job.report.lock().await;
            if report.status == "queued" {
                report.status = "running";
            }
        }
        let outcome = tokio::select! {
            biased;
            _ = job.cancel.cancelled() => return,
            result = tokio::time::timeout(TIMEOUT, run(&worker_state, &job, id)) => result,
        };
        let result = match outcome {
            Ok(Ok(report)) => report,
            error => {
                let mut report = Report::empty(id, "failed");
                report.error = Some(match error {
                    Err(_) => "Review timed out",
                    Ok(Err(ApiError::Forbidden(_) | ApiError::Unauthorized(_))) => "Access was denied or expired",
                    Ok(Err(ApiError::BadRequest(_) | ApiError::NotFound(_) | ApiError::Conflict(_))) => "Check both installed guides, dependency pins, FHIR release, common profile and snapshot size",
                    _ => "The local review could not be completed",
                });
                report
            }
        };
        let mut report = job.report.lock().await;
        if !job.cancel.is_cancelled() {
            *report = result;
        }
    });
    runtime.spawn(async move {
        if worker.await.is_err() {
            state.package_reviews.jobs.lock().await.remove(&id);
            return;
        }
        tokio::time::sleep(RETENTION).await;
        if let Some(expired) = state.package_reviews.jobs.lock().await.remove(&id) {
            expired.cancel.cancel();
        }
    });
    Ok(accepted)
}

async fn owned(
    state: &AppState,
    auth: Option<Extension<Arc<AuthContext>>>,
    id: Uuid,
) -> Result<Arc<Job>, ApiError> {
    let auth = principal(state, auth)?;
    let jobs = state.package_reviews.jobs.lock().await;
    jobs.get(&id)
        .filter(|job| job.owner.permits_owner(Some(&auth), false))
        .cloned()
        .ok_or_else(|| ApiError::not_found("Package review not found"))
}

pub(crate) async fn status(
    State(state): State<AppState>,
    auth: Option<Extension<Arc<AuthContext>>>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let job = owned(&state, auth, id).await?;
    let (expected, was_truncated) = {
        let report = job.report.lock().await;
        if report.status != "completed" {
            return Ok(response(StatusCode::OK, &report));
        }
        (report.versions.clone(), report.truncated)
    };
    let auth = fresh(&state, &job.owner)
        .await
        .map_err(|_| ApiError::forbidden("Review authorization unavailable"))?;
    let (rows, truncated) =
        access::records(&state, auth, &job.request.resource_type, job.request.limit)
            .await
            .map_err(|error| match error {
                ApiError::Unauthorized(_) | ApiError::Forbidden(_) => {
                    ApiError::forbidden("Review access denied")
                }
                _ => ApiError::internal("Could not verify the resource snapshot"),
            })?;
    let report = job.report.lock().await;
    if job.cancel.is_cancelled() && report.status != "cancelled" {
        return Err(ApiError::not_found("Package review expired"));
    }
    if report.status == "completed" && (truncated != was_truncated || versions(&rows) != expected) {
        return Err(ApiError::conflict(
            "Visible resource versions changed. Start a new review.",
        ));
    }
    Ok(response(StatusCode::OK, &report))
}

pub(crate) async fn cancel(
    State(state): State<AppState>,
    auth: Option<Extension<Arc<AuthContext>>>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let job = owned(&state, auth, id).await?;
    let mut report = job.report.lock().await;
    job.cancel.cancel();
    *report = Report::empty(id, "cancelled");
    Ok(response(StatusCode::OK, &report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_bounds_details_and_excludes_diagnostics_and_snapshot_versions() {
        let mut report = Report::empty(Uuid::nil(), "completed");
        report.versions.push(("patient".into(), "private".into()));
        let result = json!({
            "status":"newly_invalid", "before":{"valid":true},
            "after":{"issues":[{"code":"FS1011","message":"private","path":["Patient", "name", 0, "private:value"]}]}
        });
        for i in 0..=MAX_DETAILS {
            report.add(&i.to_string(), &result);
        }
        assert_eq!(report.affected.len(), MAX_DETAILS);
        assert!(report.reports_truncated);
        assert_eq!(report.summary.newly_invalid as usize, MAX_DETAILS + 1);
        assert_eq!(report.summary.previously_valid, report.summary.total);
        assert_eq!(
            report.affected[0]["issues"][0]["path"],
            json!(["Patient", "name", 0, "?"])
        );
        assert!(!serde_json::to_string(&report).unwrap().contains("private"));
    }

    #[test]
    fn unknown_outcomes_are_unresolved() {
        let mut report = Report::empty(Uuid::nil(), "completed");
        report.add("example", &json!({"status":"unknown"}));
        assert_eq!(report.summary.unresolved, 1);
        assert_eq!(report.affected[0]["status"], "unresolved");
    }
}
