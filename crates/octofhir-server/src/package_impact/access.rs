//! Authorization for a bounded comparison against stored resource snapshots.

use std::sync::Arc;

use octofhir_api::ApiError;
use octofhir_auth::{
    middleware::AuthContext,
    smart::scopes::{FhirOperation, ResourceType, ScopeContext, SmartScope},
};
use octofhir_storage::{RawStoredResource, SearchParams, TotalMode};

use crate::{authorization::AuthorizedRead, operations::OperationContext, server::AppState};

const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

fn denied() -> ApiError {
    ApiError::forbidden(
        "Package impact requires an administrator with unrestricted read and search",
    )
}

/// Authentication middleware and TrustedJobAuthorization::resume load an
/// active user. Neither a service credential nor anonymous mode is sufficient.
pub(super) fn require(auth: Option<&AuthContext>) -> Result<(), ApiError> {
    let auth = auth.ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
    let claims = &auth.token_claims;
    let user = auth.user.as_ref().ok_or_else(denied)?;
    if !auth.client.active
        || auth.client.client_id != claims.client_id
        || user.id.is_empty()
        || user.id != claims.sub
        || claims.sub == claims.client_id
        || !user.has_any_role(&["admin", "superuser"])
        || auth.patient.is_some()
        || auth.encounter.is_some()
        || claims.patient.is_some()
        || claims.encounter.is_some()
    {
        return Err(denied());
    }

    // SmartScopes::parse ignores malformed resource grants. Inspect every
    // grant individually so an accompanying wildcard cannot mask one.
    let mut broad = false;
    for raw in auth.scopes() {
        if raw == "launch" || raw.starts_with("launch/") || raw.starts_with("patient/") {
            return Err(denied());
        }
        if !raw.starts_with("user/") && !raw.starts_with("system/") {
            continue;
        }
        let scope = SmartScope::parse(raw).map_err(|_| denied())?;
        if !matches!(scope.context, ScopeContext::User | ScopeContext::System)
            || scope.resource_type != ResourceType::Wildcard
            || scope.filter.is_some()
            || !auth.client.is_scope_allowed(raw)
        {
            return Err(denied());
        }
        broad |= scope.permissions.read && scope.permissions.search;
    }
    broad.then_some(()).ok_or_else(denied)
}

/// One bounded, deterministic search. Check Read on each exact Search snapshot
/// before disclosing a result, including the lookahead that signals truncation.
pub(super) async fn records(
    state: &AppState,
    auth: Arc<AuthContext>,
    kind: &str,
    limit: u32,
) -> Result<(Vec<RawStoredResource>, bool), ApiError> {
    require(Some(&auth))?;
    if !(1..=super::MAX_ROWS).contains(&limit) {
        return Err(ApiError::bad_request(
            "Package impact limit must be 1 through 500",
        ));
    }
    if !state.resource_type_set.load().contains(kind) {
        return Err(ApiError::bad_request("Unknown resource type"));
    }
    let context = OperationContext::for_delegation(auth);
    let params = SearchParams::new()
        .with_count(limit + 1)
        .with_sort("_id", false)
        .with_total(TotalMode::None);
    let mut page = tokio::time::timeout(state.config.read_timeout(), async {
        let _slot = state.acquire_search_slot().await;
        context.search_raw_primary(state, kind, &params).await
    })
    .await
    .map_err(|_| ApiError::internal("Package impact search timed out"))??;

    let mut remaining = MAX_SNAPSHOT_BYTES;
    for (index, row) in page.entries.iter().enumerate() {
        remaining = remaining
            .checked_sub(row.resource_json.len())
            .ok_or_else(|| ApiError::bad_request("Snapshot too large for package impact"))?;
        if row.resource_type != kind || octofhir_core::validate_id(&row.id).is_err() {
            return Err(ApiError::internal(
                "Invalid resource identity in package impact search",
            ));
        }
        let request = SearchParams::new().with_count(1).with_param("_id", &row.id);
        let policy = context
            .policy_context(state, FhirOperation::Read, kind, Some(&row.id), &request)?
            .ok_or_else(denied)?;
        let body: serde_json::Value = serde_json::from_str(&row.resource_json)
            .map_err(|_| ApiError::internal("Invalid stored resource JSON"))?;
        if body["resourceType"] != kind || body["id"] != row.id {
            return Err(ApiError::internal(
                "Package impact resource identity mismatch",
            ));
        }
        AuthorizedRead(policy)
            .prepare(state)
            .await?
            .authorize(state, &body)
            .await?;
        if index % 32 == 31 {
            tokio::task::yield_now().await;
        }
    }
    let truncated = page.has_more || page.entries.len() > limit as usize;
    page.entries.truncate(limit as usize);
    Ok((page.entries, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octofhir_auth::middleware::UserContext;

    fn principal(role: &str, scope: &str) -> AuthContext {
        let mut auth = AuthContext::system_anonymous();
        let claims = Arc::make_mut(&mut auth.token_claims);
        claims.iss = "https://example.org".into();
        claims.client_id = "console".into();
        claims.sub = "reviewer".into();
        claims.scope = scope.into();
        auth.client.client_id = claims.client_id.clone();
        auth.user = Some(UserContext {
            id: claims.sub.clone(),
            username: "reviewer".into(),
            name: None,
            email: None,
            fhir_user: None,
            roles: vec![role.into()],
            attributes: Default::default(),
        });
        auth
    }

    #[test]
    fn requires_both_administration_and_wildcard_access() {
        assert!(matches!(require(None), Err(ApiError::Unauthorized(_))));
        assert!(require(Some(&AuthContext::system_anonymous())).is_err());
        assert!(require(Some(&principal("reader", "system/*.cruds"))).is_err());
        assert!(require(Some(&principal("admin", "openid user/*.rs"))).is_ok());
        assert!(require(Some(&principal("superuser", "system/*.cruds"))).is_ok());
        let mut auth = principal("admin", "user/*.rs");
        auth.client.active = false;
        assert!(require(Some(&auth)).is_err());
        auth.client.active = true;
        auth.client.scopes = vec!["user/Patient.rs".into()];
        assert!(require(Some(&auth)).is_err());
    }

    #[test]
    fn rejects_scoped_grants_launch_context_and_malformed_grants() {
        for scope in [
            "openid",
            "user/*.r",
            "system/*.s",
            "user/Patient.rs",
            "patient/*.rs",
            "user/*.rs?active=true",
            "user/*.rs patient/Patient.rs",
            "user/*.rs system/*.rs?active=true",
            "user/*.rs user/Patient.rs",
            "system/*.rs user/*.invalid",
            "launch system/*.cruds",
            "launch/encounter user/*.rs",
        ] {
            assert!(
                require(Some(&principal("admin", scope))).is_err(),
                "{scope}"
            );
        }
        let mut auth = principal("admin", "system/*.rs");
        auth.patient = Some("example".into());
        assert!(require(Some(&auth)).is_err());
        auth.patient = None;
        Arc::make_mut(&mut auth.token_claims).encounter = Some("visit".into());
        assert!(require(Some(&auth)).is_err());
    }
}
