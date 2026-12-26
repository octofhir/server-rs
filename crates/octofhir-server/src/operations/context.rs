//! Trusted identity and resource access for a named operation invocation.
//!
//! # Contents
//! Invocation identity, authorized reads/searches and metadata updates. Primary
//! reads supply authoritative snapshots to operations that subsequently write.
//!
//! # Invariants
//! Selecting a primary pool never bypasses SQL grant predicates or resource policy
//! checks. Ordinary reads keep their existing replica behavior.

use std::{collections::HashMap, sync::Arc};

use axum::{extract::FromRequestParts, http::request::Parts};
use octofhir_api::ApiError;
use octofhir_auth::{
    middleware::AuthContext,
    policy::{AccessDecision, PolicyContext, PolicyContextBuilder, ResourceContext},
    smart::scopes::FhirOperation,
};
use octofhir_storage::{
    RawStoredResource, SearchConstraint, SearchParams, SearchResult, StoredResource,
};

use super::OperationError;
use crate::server::AppState;

/// Captured from request extensions, never from operation Parameters. Cloning
/// this context preserves the caller when an operation delegates work.
#[derive(Clone)]
pub struct OperationContext {
    auth: Option<Arc<AuthContext>>,
    request_id: String,
    if_match: Option<String>,
    request_url: String,
    /// The request carried `Prefer: respond-async`.
    respond_async: bool,
    /// The request carried `Prefer: handling=lenient`.
    lenient: bool,
    /// The request carried `Prefer: separate-export-status`.
    separate_status: bool,
    /// The request was a GET.
    is_get: bool,
    /// The request's `Accept` header.
    accept: Option<String>,
    /// The request's `Content-Type` header.
    content_type: Option<String>,
}

impl FromRequestParts<AppState> for OperationContext {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if parts
            .headers
            .get_all(axum::http::header::IF_MATCH)
            .iter()
            .count()
            > 1
        {
            return Err(ApiError::bad_request(
                "If-Match requires a single version ETag",
            ));
        }
        let uri = parts
            .extensions
            .get::<axum::extract::OriginalUri>()
            .map(|original| &original.0)
            .unwrap_or(&parts.uri);
        let prefers = |wanted: &str| {
            parts
                .headers
                .get_all("prefer")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .any(|part| part.trim().eq_ignore_ascii_case(wanted))
        };
        Ok(Self {
            request_url: format!("{}{}", state.base_url.trim_end_matches('/'), uri),
            auth: parts
                .extensions
                .get::<Arc<AuthContext>>()
                .filter(|auth| !state.is_anonymous_context(auth))
                .cloned(),
            request_id: parts
                .headers
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("operation")
                .into(),
            if_match: parts
                .headers
                .get(axum::http::header::IF_MATCH)
                .map(|value| value.to_str().map(String::from))
                .transpose()
                .map_err(|_| ApiError::bad_request("Invalid If-Match header"))?,
            respond_async: prefers("respond-async"),
            lenient: prefers("handling=lenient"),
            separate_status: prefers("separate-export-status"),
            is_get: parts.method == axum::http::Method::GET,
            accept: parts
                .headers
                .get_all(axum::http::header::ACCEPT)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .reduce(|first, _| first)
                .map(str::to_owned),
            content_type: parts
                .headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        })
    }
}

impl OperationContext {
    /// Administrator-selected backend identity. No HTTP request or PACS token may
    /// select its scopes; current client registration and resource policies apply.
    pub(crate) async fn for_service(
        state: &AppState,
        client_id: &str,
        scopes: &[String],
    ) -> Result<Self, OperationError> {
        Self::for_service_operation(state, client_id, scopes, "$dicom-sync").await
    }

    pub(crate) async fn for_service_operation(
        state: &AppState,
        client_id: &str,
        scopes: &[String],
        operation: &str,
    ) -> Result<Self, OperationError> {
        use octofhir_auth::{middleware::AuthContext, token::AccessTokenClaims, types::GrantType};
        let client = state
            .auth_state
            .client_storage
            .find_by_client_id(client_id)
            .await
            .map_err(|_| ApiError::internal("Cannot resolve backend service identity"))?
            .filter(|client| {
                client.active && client.is_grant_type_allowed(GrantType::ClientCredentials)
            })
            .ok_or_else(|| ApiError::forbidden("Backend client is inactive or unavailable"))?;
        if scopes.is_empty()
            || scopes
                .iter()
                .any(|scope| !scope.starts_with("system/") || !client.is_scope_allowed(scope))
        {
            return Err(ApiError::forbidden(
                "Backend service scopes exceed current client registration",
            )
            .into());
        }
        let auth = Arc::new(AuthContext {
            token_claims: Arc::new(
                AccessTokenClaims::builder(&state.config.auth.issuer, client_id, client_id)
                    .audience(vec![state.fhir_base_url()])
                    .scope(scopes.join(" "))
                    .build(),
            ),
            client,
            user: None,
            patient: None,
            encounter: None,
        });
        Ok(Self {
            auth: Some(auth),
            request_id: uuid::Uuid::new_v4().to_string(),
            if_match: None,
            request_url: format!("{}/{operation}", state.fhir_base_url()),
            respond_async: false,
            lenient: false,
            separate_status: false,
            is_get: false,
            accept: None,
            content_type: None,
        })
    }

    /// Delegate an authorized operation to a worker with a refreshed principal.
    pub(crate) fn for_delegation(auth: Arc<AuthContext>) -> Self {
        Self {
            auth: Some(auth),
            request_id: uuid::Uuid::new_v4().to_string(),
            if_match: None,
            request_url: String::new(),
            respond_async: false,
            lenient: false,
            separate_status: false,
            is_get: false,
            accept: None,
            content_type: None,
        }
    }

    pub(crate) async fn for_job(
        state: &AppState,
        job_id: uuid::Uuid,
    ) -> Result<Self, OperationError> {
        let job = state
            .async_job_manager
            .get_job(job_id)
            .await
            .map_err(|error| OperationError::Internal(error.to_string()))?;
        Ok(Self {
            auth: job.authorization()?.resume(state).await?,
            request_id: job_id.to_string(),
            if_match: None,
            request_url: job.request_url,
            respond_async: false,
            lenient: false,
            separate_status: false,
            is_get: false,
            accept: None,
            content_type: None,
        })
    }

    /// The request's `Content-Type` header.
    pub(crate) fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// The request's `Accept` header.
    pub(crate) fn accept(&self) -> Option<&str> {
        self.accept.as_deref()
    }

    /// Whether the request asked for the asynchronous pattern
    /// (`Prefer: respond-async`).
    pub(crate) fn respond_async(&self) -> bool {
        self.respond_async
    }

    /// Whether the client accepts unsupported input being ignored
    /// (`Prefer: handling=lenient`) instead of an error.
    pub(crate) fn lenient(&self) -> bool {
        self.lenient
    }

    /// Whether status responses should report the job in `X-Export-Status`
    /// (`Prefer: separate-export-status`).
    pub(crate) fn separate_status(&self) -> bool {
        self.separate_status
    }

    /// Whether the request was a GET.
    pub(crate) fn is_get(&self) -> bool {
        self.is_get
    }

    pub(crate) fn request_url(&self) -> &str {
        &self.request_url
    }

    pub fn auth(&self) -> Option<&AuthContext> {
        self.auth.as_deref()
    }

    pub(crate) fn job_authorization(
        &self,
        state: &AppState,
    ) -> Result<crate::async_jobs::TrustedJobAuthorization, OperationError> {
        crate::async_jobs::TrustedJobAuthorization::capture(
            self.auth(),
            state.config.auth.policy.anonymous_access,
        )
        .map_err(Into::into)
    }

    pub(crate) fn policy_context(
        &self,
        state: &AppState,
        operation: FhirOperation,
        resource_type: &str,
        id: Option<&str>,
        params: &SearchParams,
    ) -> Result<Option<PolicyContext>, OperationError> {
        if self.auth.is_none() && state.config.auth.policy.anonymous_access {
            return Ok(None);
        }
        let auth = self
            .auth()
            .ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
        let path = match id {
            Some(id) => format!("/{resource_type}/{id}"),
            None => format!("/{resource_type}"),
        };
        let query = params
            .parameters
            .iter()
            .filter_map(|(key, values)| values.last().map(|value| (key.clone(), value.clone())))
            .collect::<HashMap<_, _>>();
        let mut context = PolicyContextBuilder::new()
            .with_auth_context(auth)
            .with_request(
                match operation {
                    FhirOperation::Create => "POST",
                    FhirOperation::Update => "PUT",
                    FhirOperation::Delete => "DELETE",
                    _ => "GET",
                },
                &path,
                query,
                None,
            )
            .with_environment(self.request_id.clone(), None)
            .with_launch_context(auth.patient.clone(), auth.encounter.clone())
            .build()
            .map_err(|error| OperationError::Internal(error.to_string()))?;
        context.request.operation = operation;
        context.request.path = format!("/fhir{path}");
        if !context.scopes.parsed.permits(
            resource_type,
            operation,
            context.environment.patient_context.as_deref(),
        ) {
            return Err(
                ApiError::forbidden("Insufficient scope for operation resource access").into(),
            );
        }
        Ok(Some(context))
    }

    pub(super) async fn evaluate(
        state: &AppState,
        context: &PolicyContext,
    ) -> Result<(), OperationError> {
        Self::policy_decision(state.policy_evaluator.evaluate(context).await)
    }

    fn policy_decision(decision: AccessDecision) -> Result<(), OperationError> {
        match decision {
            AccessDecision::Allow => Ok(()),
            AccessDecision::Deny(reason)
                if matches!(
                    reason.code.as_str(),
                    "policy-error" | "script-error" | "script-timeout" | "script-memory-limit"
                ) =>
            {
                tracing::error!(policy_id = ?reason.policy_id, code = %reason.code, "Operation resource policy failed");
                Err(OperationError::Internal(
                    "Resource policy evaluation failed".into(),
                ))
            }
            AccessDecision::Deny(reason) => Err(ApiError::forbidden(reason.message).into()),
            AccessDecision::Abstain => {
                Err(ApiError::forbidden("No policy allows operation resource access").into())
            }
        }
    }

    pub(super) fn if_match(&self) -> Option<&str> {
        self.if_match.as_deref()
    }

    async fn query(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, OperationError> {
        let result = self.query_raw(state, resource_type, params).await?;
        Ok(SearchResult {
            entries: result
                .entries
                .into_iter()
                .map(stored_resource)
                .collect::<Result<_, _>>()?,
            total: result.total,
            has_more: result.has_more,
        })
    }

    async fn query_raw(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<octofhir_storage::RawSearchResult, OperationError> {
        self.query_raw_on(state, resource_type, params, false).await
    }

    async fn query_raw_on(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
        primary: bool,
    ) -> Result<octofhir_storage::RawSearchResult, OperationError> {
        let cfg = state.search_config.config();
        octofhir_db_postgres::queries::execute_search_raw_with_terminology_options(
            if primary {
                &state.db_pool
            } else {
                &state.read_db_pool
            },
            resource_type,
            params,
            Some(&cfg.registry),
            if primary {
                None
            } else {
                state.query_cache.as_deref()
            },
            state.terminology_provider.as_ref(),
            Self::raw_search_options(state),
        )
        .await
        .map_err(crate::handlers::map_storage_error)
        .map_err(Into::into)
    }

    /// Fetch the authorized snapshot with grant predicates in SQL. The resource
    /// policy then evaluates that same snapshot; there is no separate read of a
    /// resource whose compartment or grant attributes might have changed.
    pub async fn read(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, OperationError> {
        self.read_for(state, resource_type, id, FhirOperation::Read, false)
            .await
    }

    /// Read a set of known identities with read grants, using one native query
    /// for the type. Each returned snapshot still receives its own resource
    /// policy evaluation; a denied member is omitted from operation traversal.
    pub(super) async fn read_many(
        &self,
        state: &AppState,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<StoredResource>, OperationError> {
        let mut ids = ids.to_vec();
        ids.sort();
        ids.dedup();
        for id in &ids {
            octofhir_core::validate_id(id)
                .map_err(|error| ApiError::bad_request(error.to_string()))?;
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let count = u32::try_from(ids.len()).map_err(|_| {
            OperationError::InvalidParameters("Too many operation references".into())
        })?;
        let mut params = SearchParams::new()
            .with_count(count)
            .with_param("_id", ids.join(","));
        let Some(context) =
            self.policy_context(state, FhirOperation::Read, resource_type, None, &params)?
        else {
            return state
                .storage
                .read_many(resource_type, &ids)
                .await
                .map_err(crate::handlers::map_storage_error)
                .map_err(Into::into);
        };
        params.constraint = crate::authorization::query_visibility(
            &context,
            &state.compartment_registry,
            &state.base_url,
        )?;
        let snapshots = self.query(state, resource_type, &params).await?.entries;
        let policies = state
            .policy_evaluator
            .prepare(resource_type)
            .await
            .map_err(|error| OperationError::Internal(error.to_string()))?;
        let mut allowed = Vec::with_capacity(snapshots.len());
        for (index, snapshot) in snapshots.into_iter().enumerate() {
            let mut context = context.clone();
            context.request.path = format!("/fhir/{resource_type}/{}", snapshot.id);
            context.request.resource_id = Some(snapshot.id.clone());
            context
                .request
                .query_params
                .insert("_id".into(), snapshot.id.clone());
            context.resource = Some(ResourceContext::from_resource(snapshot.resource.clone()));
            match Self::policy_decision(policies.evaluate(&context)) {
                Ok(()) => allowed.push(snapshot),
                Err(error) if error.is_forbidden() => {}
                Err(error) => return Err(error),
            }
            if index % 32 == 31 {
                tokio::task::yield_now().await;
            }
        }
        Ok(allowed)
    }

    /// Reference validation cannot conclude that an invisible target is
    /// nonexistent. Preserve that uncertainty as a masked access error.
    pub(crate) async fn read_reference(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, OperationError> {
        self.read_for(state, resource_type, id, FhirOperation::Read, true)
            .await
    }

    /// Authorize the requested historical body through the same native proposed
    /// snapshot source as HTTP vread; never substitute the current revision.
    pub(crate) async fn vread_reference(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<StoredResource>, OperationError> {
        octofhir_core::validate_id(id).map_err(|error| ApiError::bad_request(error.to_string()))?;
        octofhir_core::validate_id(version)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        let params = SearchParams::new().with_param("_id", id);
        let mut context = self.policy_context(
            state,
            FhirOperation::VRead,
            resource_type,
            Some(id),
            &params,
        )?;
        if let Some(context) = &mut context {
            context.request.path = format!("/fhir/{resource_type}/{id}/_history/{version}");
        }
        let snapshot = state
            .storage
            .version_snapshot(resource_type, id, version)
            .await
            .map_err(crate::handlers::map_storage_error)?;
        let stored = snapshot
            .as_ref()
            .map(|snapshot| crate::handlers::stored_snapshot(&snapshot.resource))
            .transpose()?;
        if let Some(context) = context {
            let constrained = crate::authorization::query_visibility(
                &context,
                &state.compartment_registry,
                &state.base_url,
            )?
            .is_some();
            let prepared = crate::authorization::AuthorizedRead(context)
                .prepare(state)
                .await?;
            if let Some(stored) = &stored {
                prepared.authorize(state, &stored.resource).await?;
            } else if constrained {
                return Err(ApiError::not_found("Referenced resource is unavailable").into());
            }
        }
        if snapshot
            .is_some_and(|snapshot| snapshot.method == octofhir_storage::HistoryMethod::Delete)
        {
            return Err(ApiError::gone("Referenced revision records a deletion").into());
        }
        Ok(stored)
    }

    /// A write operation may load its target without acquiring read permission.
    /// The current and resulting resource are checked before committing update.
    pub async fn read_for_update(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, OperationError> {
        self.read_for(state, resource_type, id, FhirOperation::Update, false)
            .await
    }

    async fn read_for(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
        operation: FhirOperation,
        error_on_hidden_reference: bool,
    ) -> Result<Option<StoredResource>, OperationError> {
        self.read_for_on(
            state,
            resource_type,
            id,
            operation,
            error_on_hidden_reference,
            false,
        )
        .await
    }

    /// Admit an external command against a currently readable, update-authorized
    /// resource. This does not substitute for the worker's ordinary FHIR writes.
    pub(crate) async fn command_target(
        &self,
        state: &AppState,
        kind: &str,
        id: &str,
    ) -> Result<StoredResource, OperationError> {
        let visible = self
            .read_primary(state, kind, id)
            .await?
            .ok_or_else(|| ApiError::not_found("Command target is unavailable"))?;
        let current = self
            .read_for_on(state, kind, id, FhirOperation::Update, false, true)
            .await?
            .ok_or_else(|| ApiError::not_found("Command target is unavailable"))?;
        if current.version_id != visible.version_id {
            return Err(ApiError::conflict("Command target changed; retry the operation").into());
        }
        if let Some(mut context) = self.policy_context(
            state,
            FhirOperation::Update,
            kind,
            Some(id),
            &SearchParams::new(),
        )? {
            context.resource = Some(ResourceContext::from_resource(current.resource.clone()));
            context.request.body = Some(current.resource.clone());
            Self::evaluate(state, &context).await?;
        }
        Ok(current)
    }

    /// Authorize the authoritative snapshot before composing a conditional write.
    /// Replica lag must never turn an existing resource into an unguarded upsert.
    pub(crate) async fn read_primary(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, OperationError> {
        self.read_for_on(state, resource_type, id, FhirOperation::Read, false, true)
            .await
    }

    async fn read_for_on(
        &self,
        state: &AppState,
        resource_type: &str,
        id: &str,
        operation: FhirOperation,
        error_on_hidden_reference: bool,
        primary: bool,
    ) -> Result<Option<StoredResource>, OperationError> {
        octofhir_core::validate_id(id).map_err(|error| ApiError::bad_request(error.to_string()))?;
        let mut params = SearchParams::new().with_count(1).with_param("_id", id);
        let Some(mut context) =
            self.policy_context(state, operation, resource_type, Some(id), &params)?
        else {
            if primary {
                return self
                    .query_raw_on(state, resource_type, &params, true)
                    .await?
                    .entries
                    .into_iter()
                    .next()
                    .map(stored_resource)
                    .transpose();
            }
            return state
                .storage
                .read(resource_type, id)
                .await
                .map_err(crate::handlers::map_storage_error)
                .map_err(Into::into);
        };
        params.constraint = crate::authorization::query_visibility(
            &context,
            &state.compartment_registry,
            &state.base_url,
        )?;
        let stored = self
            .query_raw_on(state, resource_type, &params, primary)
            .await?
            .entries
            .into_iter()
            .next()
            .map(stored_resource)
            .transpose()?;
        if error_on_hidden_reference && params.constraint.is_some() && stored.is_none() {
            return Err(ApiError::not_found("Referenced resource is unavailable").into());
        }
        if operation == FhirOperation::Read
            && let Some(stored) = &stored
        {
            context.resource = Some(ResourceContext::from_resource(stored.resource.clone()));
            Self::evaluate(state, &context).await?;
        }
        Ok(stored)
    }

    /// Validate a metadata edit after policy checks, pin the selected version,
    /// and authorize the new grant attributes inside the write transaction.
    pub(super) async fn update_metadata(
        &self,
        state: &AppState,
        previous: &StoredResource,
        resource: &serde_json::Value,
        metadata: &serde_json::Value,
    ) -> Result<StoredResource, OperationError> {
        let mut params = SearchParams::new()
            .with_count(1)
            .with_param("_id", &previous.id);
        let mut context = self.policy_context(
            state,
            FhirOperation::Update,
            &previous.resource_type,
            Some(&previous.id),
            &params,
        )?;
        if let Some(context) = &mut context {
            params.constraint = crate::authorization::query_visibility(
                context,
                &state.compartment_registry,
                &state.base_url,
            )?;
            context.request.body = Some(resource.clone());
            context.resource = Some(ResourceContext::from_resource(previous.resource.clone()));
            Self::evaluate(state, context).await?;
            context.resource = Some(ResourceContext::from_resource(resource.clone()));
            Self::evaluate(state, context).await?;
        }
        super::meta::validate_metadata_update(state, metadata, resource).await?;
        let cfg = state.search_config.config();
        let types = [&*previous.resource_type];
        let params = octofhir_db_postgres::queries::search::prepare_system_search_params(
            &types,
            &params,
            &cfg.registry,
            state.terminology_provider.as_ref(),
            state.config.search.max_valueset_expansion,
        )
        .await
        .map_err(crate::handlers::map_storage_error)?;
        let mut tx = state
            .storage
            .begin_transaction()
            .await
            .map_err(crate::handlers::map_storage_error)?;
        let result = async {
            let updated = tx
                .update(resource, Some(&previous.version_id))
                .await
                .map_err(crate::handlers::map_storage_error)?;
            if context.is_some() {
                let visible = tx
                    .search_system_raw(&types, &params, state.config.search.include_limits, false)
                    .await
                    .map_err(crate::handlers::map_storage_error)?;
                if !visible
                    .entries
                    .iter()
                    .any(|entry| entry.id == updated.id && entry.version_id == updated.version_id)
                {
                    return Err(ApiError::forbidden(
                        "Updated resource is outside the granted scope",
                    ));
                }
            }
            Ok(updated)
        }
        .await;
        match result {
            Ok(updated) => {
                tx.commit()
                    .await
                    .map_err(crate::handlers::map_storage_error)?;
                if let Some(cache) = &state.resource_cache {
                    cache.invalidate(&updated.resource_type, &updated.id).await;
                }
                Ok(updated)
            }
            Err(error) => {
                tx.rollback()
                    .await
                    .map_err(crate::handlers::map_storage_error)?;
                Err(error.into())
            }
        }
    }

    /// Admit the caller to search `resource_type` and fold their trusted
    /// visibility (patient membership, filtered SMART grants) into `params`.
    /// Rows that a resource policy must judge one by one come back as a
    /// snapshot plan instead of a direct query.
    async fn plan_search(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchPlan, OperationError> {
        let mut params = params.clone();
        let Some(context) =
            self.policy_context(state, FhirOperation::Search, resource_type, None, &params)?
        else {
            return Ok(SearchPlan::Direct(params));
        };
        let policies = state
            .policy_evaluator
            .prepare(resource_type)
            .await
            .map_err(|error| OperationError::Internal(error.to_string()))?;
        match policies.evaluate_admission(&context) {
            AccessDecision::Allow => {}
            AccessDecision::Deny(reason) => {
                return Err(ApiError::forbidden(reason.message).into());
            }
            AccessDecision::Abstain => {
                return Err(
                    ApiError::forbidden("No policy allows operation resource access").into(),
                );
            }
        }
        if let Some(grant) = crate::authorization::query_visibility(
            &context,
            &state.compartment_registry,
            &state.base_url,
        )? {
            params.constraint = Some(match params.constraint.take() {
                Some(existing) => SearchConstraint::And(vec![existing, grant]),
                None => grant,
            });
        }
        let visibility =
            crate::authorization::AuthorizedSearch::for_prepared_context(context.clone());
        visibility.apply(state, &mut params).await?;
        if policies.requires_snapshots(&context) || params.included_visibility.is_some() {
            let prepared = visibility
                .prepare_snapshots(state, &[resource_type], &params)
                .await?;
            if prepared.required() {
                return Ok(SearchPlan::Snapshots(params, prepared));
            }
        }
        Ok(SearchPlan::Direct(params))
    }

    fn raw_search_options(state: &AppState) -> octofhir_db_postgres::queries::RawSearchOptions {
        octofhir_db_postgres::queries::RawSearchOptions {
            include_limits: state.config.search.include_limits,
            unknown_param_handling: Some(octofhir_search::UnknownParamHandling::Strict),
            max_valueset_expansion: Some(state.config.search.max_valueset_expansion),
            ..Default::default()
        }
    }

    /// Enumerated resources, pages and totals share the caller's trusted search
    /// predicates, including patient membership and filtered SMART grants.
    pub async fn search(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, OperationError> {
        match self.plan_search(state, resource_type, params).await? {
            SearchPlan::Direct(params) => self.query(state, resource_type, &params).await,
            SearchPlan::Snapshots(params, prepared) => {
                let result = prepared
                    .execute(
                        state,
                        &[resource_type],
                        &params,
                        Self::raw_search_options(state),
                    )
                    .await?;
                Ok(SearchResult {
                    entries: result
                        .entries
                        .into_iter()
                        .map(stored_resource)
                        .collect::<Result<_, _>>()?,
                    total: result.total,
                    has_more: result.has_more,
                })
            }
        }
    }

    /// Primary-backed search for identity resolution immediately before writes.
    pub(crate) async fn search_primary(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, OperationError> {
        let result = self
            .search_raw_primary(state, resource_type, params)
            .await?;
        Ok(SearchResult {
            entries: result
                .entries
                .into_iter()
                .map(stored_resource)
                .collect::<Result<_, _>>()?,
            total: result.total,
            has_more: result.has_more,
        })
    }

    /// [`OperationContext::search`] keeping each resource as the JSON text the database
    /// returned, for callers that pass it on without reading it.
    pub async fn search_raw(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<octofhir_storage::RawSearchResult, OperationError> {
        self.search_raw_on(state, resource_type, params, false)
            .await
    }

    /// Read the authorized page from the primary when a replica could still
    /// expose a resource that has been deleted or whose visibility changed.
    pub(crate) async fn search_raw_primary(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<octofhir_storage::RawSearchResult, OperationError> {
        self.search_raw_on(state, resource_type, params, true).await
    }

    async fn search_raw_on(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
        primary: bool,
    ) -> Result<octofhir_storage::RawSearchResult, OperationError> {
        match self.plan_search(state, resource_type, params).await? {
            SearchPlan::Direct(params) => {
                self.query_raw_on(state, resource_type, &params, primary)
                    .await
            }
            // Snapshot policy evaluation already uses the primary.
            SearchPlan::Snapshots(params, prepared) => Ok(prepared
                .execute(
                    state,
                    &[resource_type],
                    &params,
                    Self::raw_search_options(state),
                )
                .await?),
        }
    }

    /// The rows of `resource_type` this caller may read, as one SQL relation
    /// for a set-based consumer such as a SQL-on-FHIR view: the same admission,
    /// grants and patient membership as [`OperationContext::search`] with
    /// `params`, unordered and unpaginated. When a resource policy must judge
    /// each row, no such relation exists and the consumer has to go through
    /// `search` instead.
    pub async fn authorized_source(
        &self,
        state: &AppState,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<AuthorizedSource, OperationError> {
        let params = match self.plan_search(state, resource_type, params).await? {
            SearchPlan::Direct(params) => params,
            SearchPlan::Snapshots(..) => return Ok(AuthorizedSource::PerResourcePolicy),
        };
        let cfg = state.search_config.config();
        let query = octofhir_db_postgres::queries::build_search_source_query(
            resource_type,
            &params,
            Some(&cfg.registry),
            state.terminology_provider.as_ref(),
            Self::raw_search_options(state),
        )
        .await
        .map_err(crate::handlers::map_storage_error)?;
        Ok(AuthorizedSource::Sql(query))
    }
}

/// How [`OperationContext::search`] answers once the caller is admitted.
enum SearchPlan {
    /// One query whose predicates carry every grant.
    Direct(SearchParams),
    /// A resource policy judges each candidate snapshot.
    Snapshots(SearchParams, crate::authorization::PreparedSnapshotSearch),
}

/// The caller's readable rows of one resource type, for set-based reads.
pub enum AuthorizedSource {
    /// Every readable row, and only those: `resource`, `id`, `txid`,
    /// `created_at`, `updated_at`.
    Sql(octofhir_search::BuiltQuery),
    /// A resource policy decides row by row; read through `search`.
    PerResourcePolicy,
}

fn stored_resource(raw: RawStoredResource) -> Result<StoredResource, OperationError> {
    Ok(StoredResource {
        id: raw.id,
        version_id: raw.version_id,
        resource_type: raw.resource_type,
        resource: serde_json::from_str(&raw.resource_json)
            .map_err(|error| OperationError::Internal(error.to_string()))?,
        last_updated: raw.last_updated,
        created_at: raw.created_at,
    })
}
