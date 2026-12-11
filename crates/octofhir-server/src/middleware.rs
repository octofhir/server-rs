use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::{
    Json,
    body::Body,
    http::{
        HeaderName, HeaderValue, Request, StatusCode,
        header::{AUTHORIZATION, COOKIE, UPGRADE},
    },
    middleware::Next,
    response::Response,
};
use serde_json::{Value, json};
use uuid::Uuid;

use base64::{Engine, engine::general_purpose::STANDARD};
use octofhir_auth::config::CookieConfig;
use octofhir_auth::middleware::{AuthContext, AuthState, UserContext};
use octofhir_auth::policy::{
    AccessDecision, DenyReason, PolicyContext, PolicyContextBuilder, PolicyEvaluator,
};
use octofhir_auth::token::jwt::AccessTokenClaims;

use crate::bootstrap::DEFAULT_UI_CLIENT_ID;
use crate::cache::{AuthContextCache, JwtVerificationCache};
use crate::operation_registry::OperationRegistryService;

#[derive(Clone, Copy)]
pub(crate) struct RequestTimeouts {
    pub read: std::time::Duration,
    pub write: std::time::Duration,
    /// Batch/transaction Bundles carry thousands of entries; holding them to
    /// the single-resource write budget fails large imports under load.
    pub bundle: std::time::Duration,
    pub binary_uploads: bool,
}

fn is_native_binary_upload(request: &Request<Body>, enabled: bool) -> bool {
    enabled
        && request.method() == axum::http::Method::POST
        && request.uri().path() == "/fhir/Binary"
        && crate::binary_s3::upload_content_type(request.headers()).is_some()
}

/// Bound request processing, including extraction and storage futures. Dropping
/// a timed-out handler also drops uncommitted checked-out transactions.
pub(crate) async fn request_timeout_middleware(
    State(timeouts): State<RequestTimeouts>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) || (request.method() == axum::http::Method::POST
        && request.uri().path().ends_with("/_search"));
    // Bundles, and package comparisons that may download guides from the registry, get the
    // long budget.
    let bundle = request.method() == axum::http::Method::POST
        && matches!(
            request.uri().path().trim_end_matches('/'),
            "/fhir" | "/api/packages/diff"
        );
    let duration = if read {
        timeouts.read
    } else if bundle || is_native_binary_upload(&request, timeouts.binary_uploads) {
        timeouts.bundle
    } else {
        timeouts.write
    };
    match tokio::time::timeout(duration, next.run(request)).await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            [(axum::http::header::CONTENT_TYPE, "application/fhir+json")],
            Json(json!({"resourceType":"OperationOutcome", "issue":[{"severity":"error", "code":"timeout", "diagnostics":"Request exceeded the configured processing timeout"}]})),
        ).into_response(),
    }
}

// =============================================================================
// Extended Auth State
// =============================================================================

/// Combined authentication state that includes operation registry and auth context cache.
#[derive(Clone)]
pub struct ExtendedAuthState {
    /// Core authentication state.
    pub auth_state: AuthState,
    /// Operation registry for public path lookups (source of truth).
    pub operation_registry: Arc<OperationRegistryService>,
    /// Cache for authenticated contexts (reduces DB queries per request).
    pub auth_cache: Arc<dyn AuthContextCache>,
    /// Cache for JWT verification (reduces signature verification overhead).
    pub jwt_cache: Arc<JwtVerificationCache>,
}

impl ExtendedAuthState {
    /// Creates a new extended auth state.
    pub fn new(
        auth_state: AuthState,
        operation_registry: Arc<OperationRegistryService>,
        auth_cache: Arc<dyn AuthContextCache>,
        jwt_cache: Arc<JwtVerificationCache>,
    ) -> Self {
        Self {
            auth_state,
            operation_registry,
            auth_cache,
            jwt_cache,
        }
    }
}

// =============================================================================
// Authentication Middleware
// =============================================================================

/// Authentication middleware that validates Bearer tokens and injects AuthContext.
///
/// This middleware:
/// 1. Checks if the path should skip authentication (public endpoints from registry + hardcoded)
/// 2. Extracts and validates Bearer tokens
/// 3. Stores the `AuthContext` in request extensions for downstream use
///
/// If authentication fails, returns 401 Unauthorized with FHIR OperationOutcome.
/// If no token is present for protected routes, returns 401.
///
/// # Requirements
///
/// - `ExtendedAuthState` must be available via `FromRef<S>`
pub async fn authentication_middleware(
    State(state): State<ExtendedAuthState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // Skip authentication for public endpoints (from registry + hardcoded)
    if should_skip_authentication(&req, &state.operation_registry) {
        return next.run(req).await;
    }

    // Get the core auth state for token validation
    let auth_state = &state.auth_state;

    // 1. Try Authorization header first
    let auth_header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());

    if let Some(auth_header) = &auth_header {
        // Handle Basic auth
        if let Some(encoded) = auth_header.strip_prefix("Basic ") {
            let encoded = encoded.to_string();
            return handle_basic_auth(auth_state, &encoded, req, next).await;
        }

        // Handle Bearer token
        if let Some(token) = auth_header.strip_prefix("Bearer ")
            && !token.is_empty()
        {
            return handle_bearer_token(
                auth_state,
                &state.auth_cache,
                &state.jwt_cache,
                token,
                req,
                next,
            )
            .await;
        }

        return unauthorized_response("Invalid Authorization header format");
    }

    // 2. If no Authorization header, try cookie (if enabled)
    if let Some(token) = extract_token_from_cookie(&req, &auth_state.cookie_config) {
        return handle_bearer_token(
            auth_state,
            &state.auth_cache,
            &state.jwt_cache,
            &token,
            req,
            next,
        )
        .await;
    }

    // 3. For WebSocket upgrade requests, also try query parameter ?token=...
    // This is needed because browsers can't set Authorization header for WebSocket connections
    if is_websocket_upgrade(&req) {
        if let Some(token) = extract_token_from_query(&req) {
            return handle_bearer_token(
                auth_state,
                &state.auth_cache,
                &state.jwt_cache,
                &token,
                req,
                next,
            )
            .await;
        }
        tracing::debug!(path = %req.uri().path(), "WebSocket: No token in header, cookie, or query");
    } else {
        tracing::debug!(path = %req.uri().path(), "No Authorization header or cookie");
    }

    unauthorized_response("Authentication required")
}

/// Handles Bearer token authentication flow.
async fn handle_bearer_token(
    auth_state: &AuthState,
    auth_cache: &Arc<dyn AuthContextCache>,
    jwt_cache: &Arc<JwtVerificationCache>,
    token: &str,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    match validate_token(auth_state, auth_cache, jwt_cache, token).await {
        Ok(auth_context) => {
            tracing::debug!(
                client_id = %auth_context.client_id(),
                subject = %auth_context.subject(),
                "Token validated successfully"
            );
            req.extensions_mut().insert(auth_context);
            next.run(req).await
        }
        Err(e) => {
            tracing::debug!(error = %e, "Token validation failed");
            match e {
                octofhir_auth::AuthError::TokenExpired => unauthorized_response("Token expired"),
                octofhir_auth::AuthError::TokenRevoked => unauthorized_response("Token revoked"),
                _ => unauthorized_response(&e.to_string()),
            }
        }
    }
}

/// Handles HTTP Basic authentication.
///
/// Decodes base64 credentials, verifies username/password against the user store,
/// and creates a synthetic AuthContext for the request.
async fn handle_basic_auth(
    auth_state: &AuthState,
    encoded: &str,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Decode base64 credentials
    let decoded = match STANDARD.decode(encoded) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(_) => return unauthorized_response("Invalid Basic auth encoding"),
        },
        Err(_) => return unauthorized_response("Invalid Basic auth encoding"),
    };

    // Split into username:password
    let (username, password) = match decoded.split_once(':') {
        Some((u, p)) => (u.to_string(), p.to_string()),
        None => return unauthorized_response("Invalid Basic auth format"),
    };

    // Find user by username
    let user = match auth_state.user_storage.find_by_username(&username).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            tracing::debug!(username = %username, "Basic auth: user not found");
            return unauthorized_response("Invalid credentials");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: failed to look up user");
            return unauthorized_response("Authentication error");
        }
    };

    if !user.active {
        tracing::debug!(username = %username, "Basic auth: user is inactive");
        return unauthorized_response("User is inactive");
    }

    // Verify password (argon2 is CPU-intensive, use spawn_blocking)
    let user_id = user.id.clone();
    let user_storage = Arc::clone(&auth_state.user_storage);
    let password_valid = match tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current()
            .block_on(user_storage.verify_password(&user_id, &password))
    })
    .await
    {
        Ok(Ok(valid)) => valid,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "Basic auth: password verification failed");
            return unauthorized_response("Authentication error");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: password verification task panicked");
            return unauthorized_response("Authentication error");
        }
    };

    if !password_valid {
        tracing::debug!(username = %username, "Basic auth: invalid password");
        return unauthorized_response("Invalid credentials");
    }

    // Load the default client
    let client = match auth_state
        .client_storage
        .find_by_client_id(DEFAULT_UI_CLIENT_ID)
        .await
    {
        Ok(Some(c)) => c,
        Ok(None) => {
            tracing::error!(
                "Basic auth: default client '{}' not found",
                DEFAULT_UI_CLIENT_ID
            );
            return internal_error_response("Server configuration error");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: failed to load default client");
            return internal_error_response("Server configuration error");
        }
    };

    // Build synthetic AccessTokenClaims
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let claims = Arc::new(AccessTokenClaims {
        iss: "octofhir".to_string(),
        sub: user.id.clone(),
        aud: vec![],
        exp: now + 3600, // 1 hour
        iat: now,
        jti: Uuid::new_v4().to_string(),
        scope: "user/*.cruds system/*.cruds".to_string(),
        client_id: DEFAULT_UI_CLIENT_ID.to_string(),
        patient: None,
        encounter: None,
        fhir_user: user.fhir_user.clone(),
        sid: None,
    });

    // Build UserContext
    let user_context = UserContext {
        id: user.id,
        username: user.username,
        name: user.name,
        email: user.email,
        fhir_user: user.fhir_user,
        roles: user.roles,
        attributes: user.attributes,
    };

    let auth_context = Arc::new(AuthContext {
        patient: None,
        encounter: None,
        token_claims: claims,
        client,
        user: Some(user_context),
    });

    tracing::debug!(
        client_id = %auth_context.client_id(),
        subject = %auth_context.subject(),
        "Basic auth validated successfully"
    );

    req.extensions_mut().insert(auth_context);
    next.run(req).await
}

/// Validates a Bearer token and returns the AuthContext.
///
/// Uses a two-level caching strategy:
/// 1. **JWT Cache**: Check if token signature was recently verified (avoids crypto)
/// 2. **Auth Cache**: Check if auth context is cached by JTI (avoids DB queries)
///
/// Cache lookup flow:
/// 1. Check JWT cache by token hash -> get verified claims if cached
/// 2. If not cached, decode JWT (signature verification)
/// 3. Check authoritative revocation, current client permissions and user state
/// 4. Cache the resulting context for consumers, never as an authorization proof
async fn validate_token(
    state: &AuthState,
    auth_cache: &Arc<dyn AuthContextCache>,
    jwt_cache: &Arc<JwtVerificationCache>,
    token: &str,
) -> Result<Arc<AuthContext>, octofhir_auth::AuthError> {
    // Try JWT verification cache first (avoids expensive signature verification)
    let claims = if let Some(cached_claims) = jwt_cache.get(token) {
        tracing::trace!(jti = %cached_claims.jti, "JWT verification cache hit");
        cached_claims
    } else {
        // Cache miss - perform full JWT decode with signature verification
        // Use spawn_blocking to avoid blocking the tokio runtime with CPU-intensive
        // cryptographic operations (RS256/ES384 signature verification takes 1-3ms)
        let decoded_claims = {
            let jwt_service = Arc::clone(&state.jwt_service);
            let token_string = token.to_string();
            tokio::task::spawn_blocking(move || {
                jwt_service.decode::<AccessTokenClaims>(&token_string)
            })
            .await
            .map_err(|_| octofhir_auth::AuthError::internal("JWT decode task panicked"))?
            .map_err(|e| octofhir_auth::AuthError::invalid_token(e.to_string()))?
        };
        let decoded_claims = Arc::new(decoded_claims.claims);

        // Cache the verified claims for future requests
        jwt_cache.insert(token, decoded_claims.clone());
        tracing::trace!(jti = %decoded_claims.jti, "JWT verification cache miss - cached");

        decoded_claims
    };

    state.validate_access_claims(&claims)?;
    if state.revoked_token_storage.is_revoked(&claims.jti).await? {
        auth_cache.invalidate(&claims.jti).await;
        jwt_cache.invalidate(token);
        return Err(octofhir_auth::AuthError::TokenRevoked);
    }
    let jti = claims.jti.clone();
    let auth_context = match state.load_current_context(claims).await {
        Ok(context) => context,
        Err(error) => {
            auth_cache.invalidate(&jti).await;
            return Err(error);
        }
    };

    // Cache the result and get Arc back (avoids extra allocation)
    let arc_context = auth_cache.insert(jti, auth_context).await;

    Ok(arc_context)
}

/// Extract token from cookie if cookie auth is enabled.
fn extract_token_from_cookie(req: &Request<Body>, cookie_config: &CookieConfig) -> Option<String> {
    // Only try cookie auth if enabled
    if !cookie_config.enabled {
        return None;
    }

    // Get Cookie header
    let cookie_header = req.headers().get(COOKIE)?.to_str().ok()?;

    // Parse cookies (simple key=value; key=value format)
    let cookie_name = &cookie_config.name;
    for cookie in cookie_header.split(';') {
        let cookie = cookie.trim();
        if let Some((name, value)) = cookie.split_once('=')
            && name.trim() == cookie_name
        {
            let value = value.trim();
            if !value.is_empty() {
                tracing::debug!(cookie_name = %cookie_name, "Token extracted from cookie");
                return Some(value.to_string());
            }
        }
    }

    None
}

fn has_request_credentials(req: &Request<Body>, cookie_config: &CookieConfig) -> bool {
    if req.headers().contains_key(AUTHORIZATION) {
        return true;
    }
    if cookie_config.enabled
        && req.headers().get_all(COOKIE).iter().any(|header| {
            header.to_str().map_or(true, |cookies| {
                cookies.split(';').any(|cookie| {
                    cookie
                        .trim()
                        .split_once('=')
                        .is_some_and(|(name, _)| name.trim() == cookie_config.name)
                })
            })
        })
    {
        return true;
    }
    is_websocket_upgrade(req)
        && req.uri().query().is_some_and(|query| {
            url::form_urlencoded::parse(query.as_bytes()).any(|(name, _)| name == "token")
        })
}

/// Check if the request is a WebSocket upgrade request.
fn is_websocket_upgrade(req: &Request<Body>) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|h| h.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

/// Extract token from query parameter `?token=...`.
///
/// Used for WebSocket connections where Authorization header cannot be set by browsers.
fn extract_token_from_query(req: &Request<Body>) -> Option<String> {
    let query = req.uri().query()?;

    for param in query.split('&') {
        if let Some((key, value)) = param.split_once('=')
            && key == "token"
            && !value.is_empty()
        {
            // URL-decode the token value
            let decoded = urlencoding::decode(value).ok()?;
            tracing::debug!("Token extracted from query parameter");
            return Some(decoded.into_owned());
        }
    }

    None
}

/// Check if a request should skip authentication.
///
/// Uses the operation registry's public paths cache as the primary source of truth.
/// Static file paths (/ui) are handled separately as they're not in the registry.
fn should_skip_authentication(req: &Request<Body>, registry: &OperationRegistryService) -> bool {
    let path = req.uri().path();

    // Check the operation registry for public endpoints (O(1) in-memory lookup)
    // This includes /metadata, /healthz, /readyz, /metrics, /.well-known/*, /auth/*, etc.
    if registry.is_path_public(path) {
        tracing::debug!(path = %path, "Skipping authentication: public operation from registry");
        return true;
    }

    // UI paths are always public (not in operation registry as they're static files)
    if path.starts_with("/ui") {
        tracing::debug!(path = %path, "Skipping authentication: static UI path");
        return true;
    }

    false
}

// =============================================================================
// Other Middleware
// =============================================================================

/// Combined tracing + metrics middleware.
///
/// Replaces the separate `TraceLayer` (tower-http) and `metrics_middleware` (from_fn)
/// with a single middleware layer, eliminating one BoxCloneSyncService clone+drop per request.
///
/// This middleware:
/// - Generates/extracts `x-request-id` and mirrors it on the response
/// - Creates a tracing span for non-noisy endpoints
/// - Records HTTP request metrics (count, latency, active connections)
/// - Skips tracing and metrics for noisy infrastructure endpoints
pub async fn trace_metrics_middleware(req: Request<Body>, next: Next) -> Response {
    use crate::metrics;
    use std::time::Instant;
    use tracing::Instrument;

    let path = req.uri().path();

    // Fast path: skip tracing + metrics for noisy infrastructure endpoints
    if is_noisy_endpoint(path) {
        return next.run(req).await;
    }

    let method = req.method().clone();
    let uri = req.uri().clone();

    // 64-bit random hex is unique enough for in-flight tracing and ~3x
    // cheaper than UUID v4.
    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| format!("{:016x}", rand::random::<u64>()));

    // Create tracing span
    let span = tracing::info_span!(
        "http.request",
        http.method = %method,
        http.target = %uri,
        http.status_code = tracing::field::Empty,
        request_id = %req_id,
    );

    let method_str = method.to_string();
    let path_str = uri.path().to_string();
    let start = Instant::now();
    let plain_json = asks_plain_json(req.headers());

    metrics::increment_active_connections();

    // Execute the request inside the span
    let response = next.run(req).instrument(span.clone()).await;

    let status = response.status().as_u16();
    let duration = start.elapsed();

    // Success path at debug; 4xx → warn; 5xx → error.
    span.record("http.status_code", tracing::field::display(status));
    let _enter = span.enter();
    if status >= 500 {
        tracing::error!(
            http.status = %status,
            elapsed_ms = %duration.as_millis(),
            "request handled"
        );
    } else if status >= 400 {
        tracing::warn!(
            http.status = %status,
            elapsed_ms = %duration.as_millis(),
            "request handled"
        );
    } else {
        tracing::debug!(
            http.status = %status,
            elapsed_ms = %duration.as_millis(),
            "request handled"
        );
    }
    drop(_enter);

    // Record metrics and mirror request ID on response
    metrics::record_http_request(&method_str, &path_str, status, duration);
    metrics::decrement_active_connections();

    let mut response = response;
    if let Ok(header_value) = HeaderValue::from_str(&req_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-request-id"), header_value);
    }
    if !plain_json
        && response
            .extensions()
            .get::<crate::binary::NativeBinaryResponse>()
            .is_none()
    {
        mark_fhir_json(&path_str, response.headers_mut());
    }

    response
}

/// Whether the client named `application/json` and not the FHIR media type.
fn asks_plain_json(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .is_some_and(|accept| {
            let accept = accept.as_bytes();
            contains_ignore_ascii_case(accept, b"application/json")
                && !contains_ignore_ascii_case(accept, b"application/fhir+json")
        })
}

/// A JSON body of the FHIR API is `application/fhir+json`, whichever handler built it. The
/// discovery documents under `.well-known` and the manifests of async jobs are plain JSON by
/// their own specifications.
fn mark_fhir_json(path: &str, headers: &mut axum::http::HeaderMap) {
    let fhir_api = (path == "/fhir" || path.starts_with("/fhir/"))
        && !path.contains("/.well-known/")
        && !path.starts_with("/fhir/_async-status");
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
    if fhir_api && json {
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/fhir+json"),
        );
    }
}

/// Check if an endpoint is noisy (should skip tracing + metrics).
///
/// Excludes high-frequency infrastructure endpoints that would create noise:
/// - Health checks (/healthz, /readyz, /livez, /api/health)
/// - Metrics endpoint (/metrics) - avoid self-referential metrics
/// - Favicon (/favicon.ico) - browser noise
#[inline]
fn is_noisy_endpoint(path: &str) -> bool {
    matches!(
        path,
        "/healthz" | "/readyz" | "/livez" | "/metrics" | "/favicon.ico" | "/api/health"
    )
}

/// Case-insensitive substring search without allocation.
#[inline]
fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Case-insensitive prefix check without allocation.
#[inline]
fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len() && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Paths whose responses are rows in a negotiated format: `$sql-run`,
/// `$viewdefinition-run` (any level) and the files of an export.
fn is_row_output_path(path: &str) -> bool {
    path.ends_with("/$sql-run")
        || path.ends_with("/$viewdefinition-run")
        || path.starts_with("/fhir/_bulk-files/")
}

/// Check content negotiation for FHIR paths.
///
/// Returns `Some(error_response)` if the request has an unsupported Accept or Content-Type
/// for FHIR paths (`/fhir/*`). Returns `None` if the request is acceptable or not a FHIR path.
///
/// This is called inline from `auth_middleware` to avoid a separate middleware layer.
fn check_content_negotiation(req: &Request<Body>, binary_uploads: bool) -> Option<Response> {
    let path = req.uri().path();

    // Only enforce for FHIR paths
    if !path.starts_with("/fhir/") {
        return None;
    }

    if matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && crate::binary::is_read_path(path)
    {
        return None;
    }

    // SQL on FHIR operations return rows in the format's own media type and
    // negotiate `Accept` themselves (csv, ndjson, parquet, octet-stream, or a
    // FHIR Binary envelope); their exported files have those types too.
    if is_row_output_path(path) {
        return None;
    }
    // Bulk export files are NDJSON; the Bulk Data IG lets clients ask for exactly that.
    let ndjson_path = path.starts_with("/fhir/_bulk-files/");
    let accepts_hdr = req.headers().get("accept").and_then(|v| v.to_str().ok());
    let accept_ok = accepts_hdr
        .map(|v| {
            let v_lower = v.as_bytes();
            contains_ignore_ascii_case(v_lower, b"application/fhir+json")
                || contains_ignore_ascii_case(v_lower, b"application/json")
                || contains_ignore_ascii_case(v_lower, b"text/event-stream")
                || (ndjson_path
                    && (contains_ignore_ascii_case(v_lower, b"application/fhir+ndjson")
                        || contains_ignore_ascii_case(v_lower, b"application/ndjson")))
                || v.contains("*/*")
        })
        .unwrap_or(true);

    if !accept_ok {
        return Some(error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Only JSON is supported (application/fhir+json or application/json) in Accept",
        ));
    }

    let method = req.method();
    let needs_body_type = method == axum::http::Method::POST || method == axum::http::Method::PUT;

    if needs_body_type && !is_native_binary_upload(req, binary_uploads) {
        let is_search_post = path.ends_with("/_search");

        let content_type = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok());
        let content_ok = content_type
            .map(|s| {
                let bytes = s.as_bytes();
                starts_with_ignore_ascii_case(bytes, b"application/fhir+json")
                    || starts_with_ignore_ascii_case(bytes, b"application/json")
                    || (is_search_post
                        && starts_with_ignore_ascii_case(
                            bytes,
                            b"application/x-www-form-urlencoded",
                        ))
            })
            .unwrap_or(false);
        if !content_ok {
            return Some(error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/fhir+json or application/json",
            ));
        }
    }

    None
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    let body: Value = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "invalid",
            "diagnostics": msg,
        }]
    });
    (status, Json(body)).into_response()
}

/// Helper function to check if the request has the `Prefer: respond-async` header.
///
/// This is used to detect when a client wants to use the FHIR asynchronous request pattern
/// for long-running operations.
///
/// ## FHIR Specification
/// Per FHIR spec, the client sends:
/// ```text
/// Prefer: respond-async
/// ```
///
/// The server should then:
/// 1. Return 202 Accepted
/// 2. Include `Content-Location` header pointing to the status endpoint
/// 3. Process the request asynchronously
pub fn has_prefer_async_header(req: &Request<Body>) -> bool {
    if let Some(prefer) = req.headers().get("prefer")
        && let Ok(prefer_str) = prefer.to_str()
    {
        return prefer_str
            .split(',')
            .any(|v| v.trim().eq_ignore_ascii_case("respond-async"));
    }
    false
}

// =============================================================================
// Authorization Middleware
// =============================================================================

/// State required for authorization middleware.
#[derive(Clone)]
pub struct AuthorizationState {
    /// Policy evaluator for access control.
    pub policy_evaluator: Arc<PolicyEvaluator>,
    /// Operation registry for public path lookups.
    pub operation_registry: Arc<OperationRegistryService>,
}

impl AuthorizationState {
    /// Creates a new authorization state.
    #[must_use]
    pub fn new(
        policy_evaluator: Arc<PolicyEvaluator>,
        operation_registry: Arc<OperationRegistryService>,
    ) -> Self {
        Self {
            policy_evaluator,
            operation_registry,
        }
    }
}

// =============================================================================
// Combined Auth State (authentication + authorization in one layer)
// =============================================================================

/// Combined state for the merged authentication + authorization middleware.
///
/// Merging authn + authz into a single middleware layer reduces Tower
/// BoxCloneSyncService clone overhead by eliminating one layer.
#[derive(Clone)]
pub struct CombinedAuthState {
    /// Core authentication state.
    pub auth_state: AuthState,
    /// Operation registry for public path lookups (source of truth).
    pub operation_registry: Arc<OperationRegistryService>,
    /// Cache for authenticated contexts (reduces DB queries per request).
    pub auth_cache: Arc<dyn AuthContextCache>,
    /// Cache for JWT verification (reduces signature verification overhead).
    pub jwt_cache: Arc<JwtVerificationCache>,
    /// Policy evaluator for access control.
    pub policy_evaluator: Arc<PolicyEvaluator>,
    /// When `true`, requests without credentials use a synthetic system context.
    /// Presented credentials retain their own grants and policies.
    pub anonymous_access: bool,
    /// Shared anonymous AuthContext used when `anonymous_access` is true.
    pub anonymous_context: Arc<AuthContext>,
}

/// Authorization middleware that enforces policy-based access control.
///
/// This middleware:
/// 1. Checks if the path should skip authorization (public endpoints from registry)
/// 2. Extracts the `AuthContext` from request extensions
/// 3. Builds a `PolicyContext` from the request
/// 4. Evaluates policies using the `PolicyEvaluator`
/// 5. Returns 403 Forbidden if access is denied
///
/// # Requirements
///
/// - `AuthContext` must be present in request extensions (set by `BearerAuth` extractor)
/// - `AuthorizationState` must be available via `FromRef<S>`
pub async fn authorization_middleware(
    State(state): State<AuthorizationState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // Skip authorization for public endpoints (from operation registry)
    if should_skip_authorization(&req, &state.operation_registry) {
        return next.run(req).await;
    }

    // Get auth context from request extensions (set by authentication_middleware)
    // Now stored as Arc<AuthContext> for cheap cloning
    let auth_context = match req.extensions().get::<Arc<AuthContext>>() {
        Some(ctx) => Arc::clone(ctx),
        None => {
            // No auth context means not authenticated - return 401
            return unauthorized_response("Authentication required");
        }
    };

    // Build policy context from request
    // Deref Arc to get &AuthContext
    let policy_context = match build_policy_context(&req, &auth_context) {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::error!(error = %e, "Failed to build policy context");
            return internal_error_response("Policy evaluation failed");
        }
    };

    // Evaluate policies
    let decision = state.policy_evaluator.evaluate(&policy_context).await;

    match decision {
        AccessDecision::Allow => {
            // Store policy context for use by handlers (e.g., search filtering)
            let mut req = req;
            req.extensions_mut().insert(policy_context);
            next.run(req).await
        }
        AccessDecision::Deny(reason) => {
            tracing::info!(
                reason = %reason.message,
                code = %reason.code,
                user = ?auth_context.user.as_ref().map(|u| &u.username),
                path = %req.uri().path(),
                "Access denied"
            );
            forbidden_response(&reason)
        }
        AccessDecision::Abstain => {
            // Default deny if all policies abstain
            tracing::info!(
                user = ?auth_context.user.as_ref().map(|u| &u.username),
                path = %req.uri().path(),
                "Access denied: no matching policy"
            );
            forbidden_response(&DenyReason {
                code: "no-matching-policy".to_string(),
                message: "No policy matched this request".to_string(),
                details: None,
                policy_id: None,
            })
        }
    }
}

/// Check if a request should skip authorization.
///
/// Uses the operation registry's public paths cache to determine
/// if the endpoint is marked as public.
fn should_skip_authorization(req: &Request<Body>, registry: &OperationRegistryService) -> bool {
    let path = req.uri().path();

    // Check the operation registry for public endpoints (O(1) in-memory lookup)
    if registry.is_path_public(path) {
        tracing::debug!(path = %path, "Skipping authorization: public operation from registry");
        return true;
    }

    // UI paths are always public (not in operation registry as they're static files)
    path.starts_with("/ui")
}

// =============================================================================
// Combined Auth Middleware (authn + authz in one layer)
// =============================================================================

/// Combined authentication + authorization middleware.
///
/// Merges two separate middleware layers into one, reducing Tower
/// BoxCloneSyncService clone+drop overhead by ~10% (one fewer layer).
///
/// This middleware:
/// 1. Checks if the path should skip auth (single check instead of two)
/// 2. Authenticates (validates Bearer/Basic/Cookie tokens)
/// 3. Authorizes (evaluates access policies)
/// 4. Inserts AuthContext + PolicyContext into request extensions
pub async fn auth_middleware(
    State(state): State<crate::server::AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Content negotiation check (merged from separate middleware layer)
    if let Some(response) = check_content_negotiation(&req, state.config.files.s3.is_some()) {
        return response;
    }

    // Single public-path check (replaces two separate checks in authn + authz)
    if should_skip_auth(&req, &state.operation_registry) {
        return next.run(req).await;
    }

    // Only credential-free development requests use the shared anonymous context.
    if state.config.auth.policy.anonymous_access
        && !has_request_credentials(&req, &state.auth_state.cookie_config)
    {
        req.extensions_mut()
            .insert(Arc::clone(&state.anonymous_auth_context));
        return next.run(req).await;
    }

    // --- Authentication phase ---
    let auth_state = &state.auth_state;

    if req.headers().contains_key(AUTHORIZATION)
        && (req.headers().get_all(AUTHORIZATION).iter().count() != 1
            || req.headers()[AUTHORIZATION].to_str().is_err())
    {
        return unauthorized_response("Invalid Authorization header format");
    }

    // 1. Try Authorization header first
    let auth_header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());

    let mut req = if let Some(auth_header) = &auth_header {
        // Handle Basic auth
        if let Some(encoded) = auth_header.strip_prefix("Basic ") {
            let encoded = encoded.to_string();
            return handle_basic_auth_then_authorize(
                auth_state,
                &encoded,
                &state.policy_evaluator,
                req,
                next,
            )
            .await;
        }

        // Handle Bearer token
        if let Some(token) = auth_header.strip_prefix("Bearer ")
            && !token.is_empty()
        {
            match validate_token(auth_state, &state.auth_cache, &state.jwt_cache, token).await {
                Ok(auth_context) => {
                    tracing::debug!(
                        client_id = %auth_context.client_id(),
                        subject = %auth_context.subject(),
                        "Token validated successfully"
                    );
                    req.extensions_mut().insert(auth_context);
                    req
                }
                Err(e) => {
                    tracing::debug!(error = %e, "Token validation failed");
                    return match e {
                        octofhir_auth::AuthError::TokenExpired => {
                            unauthorized_response("Token expired")
                        }
                        octofhir_auth::AuthError::TokenRevoked => {
                            unauthorized_response("Token revoked")
                        }
                        _ => unauthorized_response(&e.to_string()),
                    };
                }
            }
        } else {
            return unauthorized_response("Invalid Authorization header format");
        }
    } else if let Some(token) = extract_token_from_cookie(&req, &auth_state.cookie_config) {
        // 2. Try cookie
        match validate_token(auth_state, &state.auth_cache, &state.jwt_cache, &token).await {
            Ok(auth_context) => {
                tracing::debug!(
                    client_id = %auth_context.client_id(),
                    subject = %auth_context.subject(),
                    "Token validated successfully"
                );
                req.extensions_mut().insert(auth_context);
                req
            }
            Err(e) => {
                tracing::debug!(error = %e, "Token validation failed");
                return match e {
                    octofhir_auth::AuthError::TokenExpired => {
                        unauthorized_response("Token expired")
                    }
                    octofhir_auth::AuthError::TokenRevoked => {
                        unauthorized_response("Token revoked")
                    }
                    _ => unauthorized_response(&e.to_string()),
                };
            }
        }
    } else if is_websocket_upgrade(&req) {
        // 3. WebSocket: try query parameter ?token=...
        if let Some(token) = extract_token_from_query(&req) {
            match validate_token(auth_state, &state.auth_cache, &state.jwt_cache, &token).await {
                Ok(auth_context) => {
                    req.extensions_mut().insert(auth_context);
                    req
                }
                Err(e) => {
                    tracing::debug!(error = %e, "Token validation failed");
                    return match e {
                        octofhir_auth::AuthError::TokenExpired => {
                            unauthorized_response("Token expired")
                        }
                        octofhir_auth::AuthError::TokenRevoked => {
                            unauthorized_response("Token revoked")
                        }
                        _ => unauthorized_response(&e.to_string()),
                    };
                }
            }
        } else {
            tracing::debug!(path = %req.uri().path(), "WebSocket: No token in header, cookie, or query");
            return unauthorized_response("Authentication required");
        }
    } else {
        tracing::debug!(path = %req.uri().path(), "No Authorization header or cookie");
        return unauthorized_response("Authentication required");
    };

    // --- Authorization phase ---
    if is_owned_job_request(&req) || is_dicom_gateway_request(&req) {
        // These handlers authorize persisted job ownership and delegated grants;
        // the path's _async-status/_bulk-files segment is not a resource type.
        return next.run(req).await;
    }
    let auth_context = match req.extensions().get::<Arc<AuthContext>>() {
        Some(ctx) => Arc::clone(ctx),
        None => {
            return unauthorized_response("Authentication required");
        }
    };

    let mut policy_context = match build_policy_context(&req, &auth_context) {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::error!(error = %e, "Failed to build policy context");
            return internal_error_response("Policy evaluation failed");
        }
    };

    if let Err(error) =
        crate::authorization::hydrate_scope_context(&state, &mut req, &mut policy_context).await
    {
        return (error.status_code(), Json(error.to_operation_outcome())).into_response();
    }
    let decision = if req
        .extensions()
        .get::<crate::write::AuthorizedWrite>()
        .is_some()
        || req
            .extensions()
            .get::<crate::authorization::AuthorizedRead>()
            .is_some()
        || req
            .extensions()
            .get::<crate::authorization::AuthorizedHistory>()
            .is_some()
        || req
            .extensions()
            .get::<crate::authorization::AuthorizedSearch>()
            .is_some_and(|search| search.is_deferred())
    {
        // Aggregate handlers evaluate concrete types before SQL. Primary write
        // handlers evaluate the exact locked and proposed rows in their transaction.
        AccessDecision::Allow
    } else if req
        .extensions()
        .get::<crate::authorization::AuthorizedSearch>()
        .is_some()
    {
        // Type searches also defer resource-dependent policies until their
        // exact rows are selected. Static denials still gate admission here.
        match state
            .policy_evaluator
            .prepare(&policy_context.request.resource_type)
            .await
        {
            Ok(policies) => policies.evaluate_admission(&policy_context),
            Err(error) => {
                tracing::error!(%error, "Cannot prepare search policies");
                return internal_error_response("Policy evaluation failed");
            }
        }
    } else {
        state.policy_evaluator.evaluate(&policy_context).await
    };

    match decision {
        AccessDecision::Allow => {
            if req
                .extensions()
                .get::<crate::authorization::AuthorizedSearch>()
                .is_none()
                && req
                    .extensions()
                    .get::<crate::write::AuthorizedWrite>()
                    .is_none()
                && req
                    .extensions()
                    .get::<crate::authorization::AuthorizedRead>()
                    .is_none()
                && req
                    .extensions()
                    .get::<crate::authorization::AuthorizedHistory>()
                    .is_none()
                && let Err(error) =
                    crate::authorization::check_resource_scope(&policy_context, &state.base_url)
            {
                return (error.status_code(), Json(error.to_operation_outcome())).into_response();
            }
            req.extensions_mut().insert(policy_context);
            next.run(req).await
        }
        AccessDecision::Deny(reason)
            if matches!(
                reason.code.as_str(),
                "policy-error" | "script-error" | "script-timeout" | "script-memory-limit"
            ) =>
        {
            tracing::error!(policy_id = ?reason.policy_id, code = %reason.code, "Request policy evaluation failed");
            internal_error_response("Policy evaluation failed")
        }
        AccessDecision::Deny(reason) => {
            tracing::info!(
                reason = %reason.message,
                code = %reason.code,
                user = ?auth_context.user.as_ref().map(|u| &u.username),
                path = %req.uri().path(),
                "Access denied"
            );
            forbidden_response(&reason)
        }
        AccessDecision::Abstain => {
            tracing::info!(
                user = ?auth_context.user.as_ref().map(|u| &u.username),
                path = %req.uri().path(),
                "Access denied: no matching policy"
            );
            forbidden_response(&DenyReason {
                code: "no-matching-policy".to_string(),
                message: "No policy matched this request".to_string(),
                details: None,
                policy_id: None,
            })
        }
    }
}

/// Helper for Basic auth that continues into authorization after successful authn.
async fn handle_basic_auth_then_authorize(
    auth_state: &AuthState,
    encoded: &str,
    policy_evaluator: &PolicyEvaluator,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Decode base64 credentials
    let decoded = match STANDARD.decode(encoded) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(_) => return unauthorized_response("Invalid Basic auth encoding"),
        },
        Err(_) => return unauthorized_response("Invalid Basic auth encoding"),
    };

    let (username, password) = match decoded.split_once(':') {
        Some((u, p)) => (u.to_string(), p.to_string()),
        None => return unauthorized_response("Invalid Basic auth format"),
    };

    let user = match auth_state.user_storage.find_by_username(&username).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            tracing::debug!(username = %username, "Basic auth: user not found");
            return unauthorized_response("Invalid credentials");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: failed to look up user");
            return unauthorized_response("Authentication error");
        }
    };

    if !user.active {
        tracing::debug!(username = %username, "Basic auth: user is inactive");
        return unauthorized_response("User is inactive");
    }

    let user_id = user.id.clone();
    let user_storage = Arc::clone(&auth_state.user_storage);
    let password_valid = match tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current()
            .block_on(user_storage.verify_password(&user_id, &password))
    })
    .await
    {
        Ok(Ok(valid)) => valid,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "Basic auth: password verification failed");
            return unauthorized_response("Authentication error");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: password verification task panicked");
            return unauthorized_response("Authentication error");
        }
    };

    if !password_valid {
        tracing::debug!(username = %username, "Basic auth: invalid password");
        return unauthorized_response("Invalid credentials");
    }

    let client = match auth_state
        .client_storage
        .find_by_client_id(DEFAULT_UI_CLIENT_ID)
        .await
    {
        Ok(Some(c)) => c,
        Ok(None) => {
            tracing::error!(
                "Basic auth: default client '{}' not found",
                DEFAULT_UI_CLIENT_ID
            );
            return internal_error_response("Server configuration error");
        }
        Err(e) => {
            tracing::error!(error = %e, "Basic auth: failed to load default client");
            return internal_error_response("Server configuration error");
        }
    };

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let claims = Arc::new(AccessTokenClaims {
        iss: "octofhir".to_string(),
        sub: user.id.clone(),
        aud: vec![],
        exp: now + 3600,
        iat: now,
        jti: Uuid::new_v4().to_string(),
        scope: "user/*.cruds system/*.cruds".to_string(),
        client_id: DEFAULT_UI_CLIENT_ID.to_string(),
        patient: None,
        encounter: None,
        fhir_user: user.fhir_user.clone(),
        sid: None,
    });

    let user_context = UserContext {
        id: user.id,
        username: user.username,
        name: user.name,
        email: user.email,
        fhir_user: user.fhir_user,
        roles: user.roles,
        attributes: user.attributes,
    };

    let auth_context = Arc::new(AuthContext {
        patient: None,
        encounter: None,
        token_claims: claims,
        client,
        user: Some(user_context),
    });

    tracing::debug!(
        client_id = %auth_context.client_id(),
        subject = %auth_context.subject(),
        "Basic auth validated successfully"
    );

    req.extensions_mut().insert(auth_context.clone());

    if is_owned_job_request(&req) || is_dicom_gateway_request(&req) {
        return next.run(req).await;
    }

    // --- Inline authorization ---
    let policy_context = match build_policy_context(&req, &auth_context) {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::error!(error = %e, "Failed to build policy context");
            return internal_error_response("Policy evaluation failed");
        }
    };

    let decision = policy_evaluator.evaluate(&policy_context).await;

    match decision {
        AccessDecision::Allow => {
            req.extensions_mut().insert(policy_context);
            next.run(req).await
        }
        AccessDecision::Deny(reason) => {
            tracing::info!(
                reason = %reason.message,
                code = %reason.code,
                path = %req.uri().path(),
                "Access denied"
            );
            forbidden_response(&reason)
        }
        AccessDecision::Abstain => {
            tracing::info!(
                path = %req.uri().path(),
                "Access denied: no matching policy"
            );
            forbidden_response(&DenyReason {
                code: "no-matching-policy".to_string(),
                message: "No policy matched this request".to_string(),
                details: None,
                policy_id: None,
            })
        }
    }
}

/// Check if a request should skip both authentication and authorization.
///
/// Uses the operation registry's public paths cache plus static UI paths.
fn is_dicom_gateway_request(req: &Request<Body>) -> bool {
    req.method() == axum::http::Method::GET && req.uri().path().starts_with("/dicomweb/")
}

fn is_owned_job_request(req: &Request<Body>) -> bool {
    let path = req
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or(req.uri().path(), |uri| uri.0.path());
    let path = path
        .strip_prefix("/fhir/")
        .unwrap_or(path.trim_start_matches('/'));
    let parts: Vec<_> = path.split('/').collect();
    match (req.method().as_str(), parts.as_slice()) {
        ("GET" | "DELETE", ["_async-status", id])
        | ("GET", ["_async-status", id, "result"])
        | ("GET", ["_bulk-files", id, _]) => uuid::Uuid::parse_str(id).is_ok(),
        _ => false,
    }
}

fn should_skip_auth(req: &Request<Body>, registry: &OperationRegistryService) -> bool {
    let path = req.uri().path();

    if registry.is_path_public(path) {
        tracing::debug!(path = %path, "Skipping auth: public operation from registry");
        return true;
    }

    // Each MCP tool call comes back through this middleware as the caller's own request.
    if path == "/mcp" || path == "/.well-known/oauth-protected-resource/mcp" {
        return true;
    }

    if path.starts_with("/ui") {
        tracing::debug!(path = %path, "Skipping auth: static UI path");
        return true;
    }

    false
}

/// Build a PolicyContext from the request and auth context.
fn build_policy_context(
    req: &Request<Body>,
    auth: &AuthContext,
) -> Result<PolicyContext, octofhir_auth::policy::ContextError> {
    let method = req.method().as_str();
    let path = req.uri().path();

    // Parse query parameters, skipping the parser for empty/missing query strings
    let query_params: HashMap<String, String> = match req.uri().query() {
        Some(q) if !q.is_empty() => url::form_urlencoded::parse(q.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        _ => HashMap::new(),
    };

    // Get request ID from headers if available
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("unknown")
        .to_string();

    // Build the policy context
    // Parse interactions relative to the FHIR base, preserving the external
    // path for policy path matchers. POST has a body even before extraction.
    let fhir_path = path.strip_prefix("/fhir/").map(|p| format!("/{p}"));
    let relative_path = if path == "/fhir" {
        "/"
    } else {
        fhir_path.as_deref().unwrap_or(path)
    };
    let mut context = PolicyContextBuilder::new()
        .with_auth_context(auth)
        .with_request(
            method,
            relative_path,
            query_params,
            (method == "POST").then_some(Value::Null),
        )
        .with_environment(request_id, None)
        .with_launch_context(auth.patient.clone(), auth.encounter.clone())
        .build()?;
    context.request.body = None;
    context.request.path = path.to_string();
    // Administrative and application endpoints have policy-defined permissions,
    // rather than being FHIR CRUD interactions.
    if path == "/api"
        || path.starts_with("/api/")
        || path == "/admin"
        || path.starts_with("/admin/")
    {
        context.request.operation = octofhir_auth::smart::scopes::FhirOperation::Operation;
    }
    Ok(context)
}

/// Create an unauthorized (401) response with FHIR OperationOutcome.
fn unauthorized_response(message: &str) -> Response {
    let body = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "login",
            "diagnostics": message
        }]
    });

    (
        StatusCode::UNAUTHORIZED,
        [("WWW-Authenticate", "Bearer")],
        Json(body),
    )
        .into_response()
}

/// Create a forbidden (403) response with FHIR OperationOutcome.
fn forbidden_response(reason: &DenyReason) -> Response {
    let body = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "forbidden",
            "diagnostics": reason.message,
            "details": {
                "coding": [{
                    "system": "http://octofhir.io/CodeSystem/access-denied-reason",
                    "code": reason.code
                }]
            }
        }]
    });

    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

/// Create an internal server error (500) response with FHIR OperationOutcome.
fn internal_error_response(message: &str) -> Response {
    let body = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "exception",
            "diagnostics": message
        }]
    });

    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

// =============================================================================
// Audit Middleware
// =============================================================================

/// Audit middleware that logs FHIR operations to the audit trail.
///
/// This middleware:
/// 1. Captures request information (method, path, auth context)
/// 2. Passes the request to the next handler
/// 3. Logs an audit event based on the response status
///
/// Audit events are logged asynchronously to avoid blocking the response.
pub async fn audit_middleware(
    State(state): State<crate::server::AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    use crate::audit::{
        AuditSource, action_from_request, actor_from_auth_context, outcome_from_status,
        parse_fhir_path,
    };

    // Skip the middleware entirely when audit is globally disabled.
    if !state.audit_service.is_enabled() {
        return next.run(req).await;
    }

    // Check auditability first with borrowed &str to avoid allocations
    // for non-auditable requests (healthz, UI, API, static assets)
    let method = req.method().clone();
    let audit_action = action_from_request(&method, req.uri().path());

    if audit_action.is_none() {
        // Fast exit: no allocations for non-auditable requests
        return next.run(req).await;
    }

    // Only allocate for auditable requests
    let path = req.uri().path().to_string();

    // Extract only needed headers for audit (avoid cloning entire HeaderMap ~500-1000 bytes)
    let ip_address: Option<std::net::IpAddr> = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .or_else(|| req.headers().get("x-real-ip").and_then(|v| v.to_str().ok()))
        .and_then(|s| s.trim().parse().ok());
    let user_agent = req
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // Extract auth context if present
    // Auth context is stored as Arc<AuthContext> for cheap cloning
    let auth_context = req.extensions().get::<Arc<AuthContext>>().cloned();

    // Call the next handler
    let response = next.run(req).await;

    // Log audit event (we already returned early if not auditable)
    if let Some(action) = audit_action {
        let status = response.status();
        let outcome = outcome_from_status(status);
        let (resource_type, resource_id) = parse_fhir_path(&path);

        // Check if this is an auth action
        let is_auth_action = matches!(
            action,
            crate::audit::AuditAction::UserLogin
                | crate::audit::AuditAction::UserLogout
                | crate::audit::AuditAction::UserLoginFailed
                | crate::audit::AuditAction::ClientAuth
        );

        // Check if we should log this action
        let should_log = if is_auth_action {
            state.audit_service.should_log(&action, None)
        } else if let Some(rt) = resource_type.as_deref() {
            state.audit_service.should_log(&action, Some(rt))
        } else {
            false
        };

        if should_log {
            let audit_service = state.audit_service.clone();
            // Build AuditSource from pre-extracted headers (avoids HeaderMap clone)
            let source = AuditSource {
                ip_address,
                user_agent,
                site: None,
            };
            // Deref Arc to get &AuthContext for actor_from_auth_context
            let actor = auth_context
                .as_ref()
                .map(|ctx| actor_from_auth_context(ctx));
            let session_id = auth_context
                .as_ref()
                .and_then(|ctx| ctx.token_claims.sid.clone());

            if is_auth_action {
                // Log auth event
                tokio::spawn(async move {
                    // Determine auth outcome - 4xx = login failure
                    let auth_outcome = if status.is_client_error() {
                        crate::audit::AuditOutcome::MinorFailure
                    } else {
                        outcome
                    };
                    let action_type = if status.is_client_error()
                        && matches!(action, crate::audit::AuditAction::UserLogin)
                    {
                        crate::audit::AuditAction::UserLoginFailed
                    } else {
                        action
                    };

                    if let Err(e) = audit_service
                        .log_auth_event(
                            action_type,
                            auth_outcome,
                            None,
                            actor.as_ref().and_then(|a| match a {
                                crate::audit::ActorType::User { id, .. } => Some(id.as_str()),
                                _ => None,
                            }),
                            actor.as_ref().and_then(|a| match a {
                                crate::audit::ActorType::User { name, .. } => {
                                    name.as_ref().map(|s| s.as_str())
                                }
                                _ => None,
                            }),
                            actor.as_ref().and_then(|a| match a {
                                crate::audit::ActorType::Client { id, .. } => Some(id.as_str()),
                                _ => None,
                            }),
                            &source,
                            request_id.as_deref(),
                            session_id.as_deref(),
                        )
                        .await
                    {
                        tracing::debug!(
                            error = %e,
                            "Failed to log auth audit event"
                        );
                    }
                });
            } else {
                // Log FHIR operation
                let resource_type_owned = resource_type.unwrap_or_default();
                let resource_id_owned = resource_id.clone();
                tokio::spawn(async move {
                    if let Err(e) = audit_service
                        .log_fhir_operation(
                            action,
                            outcome,
                            &resource_type_owned,
                            resource_id_owned.as_deref(),
                            None,
                            actor.as_ref(),
                            &source,
                            request_id.as_deref(),
                            session_id.as_deref(),
                        )
                        .await
                    {
                        tracing::debug!(
                            error = %e,
                            resource_type = %resource_type_owned,
                            "Failed to log FHIR audit event"
                        );
                    }
                });
            }
        }
    }

    response
}

// =============================================================================
// Dynamic CORS Middleware
// =============================================================================

/// Dynamic CORS middleware that validates origins against Client.allowedOrigins
///
/// This middleware checks the Origin header and validates it against the
/// allowedOrigins field in the Client resource. For OAuth endpoints, it extracts
/// the client_id from the request and looks up the Client to check allowed origins.
pub async fn dynamic_cors_middleware(
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    use axum::http::{Method, header};

    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Only a CORS preflight terminates here. Ordinary OPTIONS may carry a
    // protocol capability response, including DICOM Retrieve Capabilities.
    if request.method() == Method::OPTIONS
        && origin.is_some()
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return Ok(build_preflight_response(origin.as_deref()));
    }

    // Process the actual request
    let mut response = next.run(request).await;

    // Add CORS headers to response if origin is present
    if let Some(origin_value) = origin {
        let headers = response.headers_mut();

        // Set Access-Control-Allow-Origin to the request origin
        // The client's allowedOrigins validation happens during token exchange
        // Here we reflect the origin back to support dynamic client origins
        if let Ok(header_value) = HeaderValue::from_str(&origin_value) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header_value);
        }

        // Allow credentials (cookies, authorization headers)
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );

        // Expose headers that the client can access
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("content-type, x-request-id, location, content-range, accept-ranges, warning, link, etag"),
        );
    }

    Ok(response)
}

/// Build a response for preflight OPTIONS requests
fn build_preflight_response(origin: Option<&str>) -> Response {
    use axum::http::{StatusCode, header};

    let mut response = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap();

    let headers = response.headers_mut();

    // Set allowed origin
    if let Some(origin_value) = origin {
        if let Ok(header_value) = HeaderValue::from_str(origin_value) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header_value);
        }
    } else {
        // No origin header - don't set CORS headers
        return response;
    }

    // Allow credentials
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );

    // Allow methods
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );

    // Allow headers
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "content-type, authorization, accept, accept-charset, range, x-request-id, x-skip-validation",
        ),
    );

    // Max age for preflight cache (1 hour)
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("3600"),
    );

    response
}

#[cfg(test)]
mod request_timeout_tests {
    use super::*;
    use axum::{
        Router, middleware,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn processing_deadline_drops_handler_and_keeps_post_search_a_read() {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let app = Router::new()
            .route(
                "/Patient",
                get(move || {
                    let flag = flag.clone();
                    async move {
                        let _guard = Dropped(flag);
                        std::future::pending::<StatusCode>().await
                    }
                })
                .post(|| async { StatusCode::CREATED }),
            )
            .route(
                "/Patient/_search",
                post(|| async {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    StatusCode::OK
                }),
            )
            .layer(middleware::from_fn_with_state(
                RequestTimeouts {
                    read: std::time::Duration::from_millis(5),
                    write: std::time::Duration::from_secs(1),
                    bundle: std::time::Duration::from_secs(1),
                    binary_uploads: false,
                },
                request_timeout_middleware,
            ));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Patient")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(response.headers()["content-type"], "application/fhir+json");
        assert!(dropped.load(Ordering::SeqCst));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Patient")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Patient/_search")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    }
}

#[cfg(test)]
mod fhir_media_type_tests {
    use super::{asks_plain_json, mark_fhir_json};
    use axum::http::{HeaderMap, HeaderValue, header};

    fn marked(path: &str, content_type: &'static str) -> HeaderValue {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        mark_fhir_json(path, &mut headers);
        headers[header::CONTENT_TYPE].clone()
    }

    #[test]
    fn json_of_the_fhir_api_is_fhir_json() {
        assert_eq!(
            marked("/fhir/metadata", "application/json"),
            "application/fhir+json"
        );
        assert_eq!(marked("/fhir", "application/json"), "application/fhir+json");
    }

    #[test]
    fn other_responses_keep_their_type() {
        assert_eq!(marked("/fhir/$sql-run", "text/csv"), "text/csv");
        assert_eq!(
            marked("/api/settings", "application/json"),
            "application/json"
        );
        assert_eq!(
            marked("/fhir/.well-known/smart-configuration", "application/json"),
            "application/json"
        );
        assert_eq!(
            marked("/fhir/_async-status/1", "application/json"),
            "application/json"
        );
    }

    #[test]
    fn only_a_request_for_plain_json_gets_it() {
        let accepts = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT, HeaderValue::from_static(value));
            asks_plain_json(&headers)
        };
        assert!(accepts("application/json"));
        assert!(!accepts("application/fhir+json"));
        assert!(!accepts("application/fhir+json, application/json;q=0.9"));
        assert!(!accepts("*/*"));
        assert!(!asks_plain_json(&HeaderMap::new()));
    }
}

#[cfg(test)]
mod content_negotiation_tests {
    use super::check_content_negotiation;
    use axum::{body::Body, http::Request};

    fn get(path: &str, accept: &str) -> Request<Body> {
        Request::get(path)
            .header("accept", accept)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn bulk_files_accept_ndjson() {
        let file = "/fhir/_bulk-files/job/Patient.ndjson";
        assert!(check_content_negotiation(&get(file, "application/fhir+ndjson"), false).is_none());
        assert!(check_content_negotiation(&get(file, "application/ndjson"), false).is_none());
    }

    #[test]
    fn other_fhir_paths_still_require_json() {
        assert!(
            check_content_negotiation(&get("/fhir/Patient", "application/fhir+ndjson"), false)
                .is_some()
        );
        assert!(
            check_content_negotiation(&get("/fhir/Patient", "application/fhir+json"), false)
                .is_none()
        );
    }

    #[test]
    fn native_binary_upload_requires_configured_storage() {
        let request = Request::post("/fhir/Binary")
            .header("Content-Type", "application/pdf")
            .body(Body::empty())
            .unwrap();
        assert!(check_content_negotiation(&request, false).is_some());
        assert!(check_content_negotiation(&request, true).is_none());
    }
}
