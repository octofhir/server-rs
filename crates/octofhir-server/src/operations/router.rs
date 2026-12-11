//! HTTP handlers for FHIR operations.
//!
//! This module provides axum handlers for routing FHIR operations at
//! system, type, and instance levels.
//!
//! # Routing Strategy
//!
//! FHIR operations are identified by the `$` prefix in the URL path:
//! - System level: `/$operation`
//! - Type level: `/{type}/$operation`
//! - Instance level: `/{type}/{id}/$operation`
//!
//! Since axum cannot distinguish between dynamic segments based on content,
//! we provide merged handlers that dispatch based on the `$` prefix.

use axum::{
    Extension, Json,
    extract::{FromRequest, Path, Query, RawQuery, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

use super::OperationContext;
use super::params::OperationParams;
use crate::handlers;
use crate::server::AppState;
use octofhir_api::ApiError;
use octofhir_db_postgres::queries::crud::HistoryRemoval;

/// Checks if a path segment represents an operation (starts with `$`).
#[inline]
pub fn is_operation(segment: &str) -> bool {
    segment.starts_with('$')
}

/// Render an operation's result as its HTTP response.
fn operation_response(code: &str, mut result: serde_json::Value) -> Result<Response, ApiError> {
    // `$sql-run` hands the terminology provenance of its job over beside the
    // result; it goes out as a header, never in the body.
    let terminology = match (code, result.as_object_mut()) {
        ("sql-run", Some(object)) => object.remove(super::sof::PROVENANCE_KEY),
        _ => None,
    };
    let mut response = operation_body(code, result)?;
    if let Some(serde_json::Value::String(record)) = terminology {
        response.headers_mut().insert(
            super::sof::PROVENANCE_HEADER,
            axum::http::HeaderValue::from_str(&record)
                .map_err(|_| ApiError::internal("Invalid terminology provenance header"))?,
        );
    }
    Ok(response)
}

/// Render asynchronous operation kickoff with the polling location required by
/// FHIR; the internal job envelope is not a clinical response resource.
fn operation_body(code: &str, result: serde_json::Value) -> Result<Response, ApiError> {
    if matches!(
        code,
        "export" | "import" | "sql-export" | "bulk-submit-status"
    ) && result["status"] == "accepted"
    {
        let location = result["status_url"]
            .as_str()
            .ok_or_else(|| ApiError::internal("Async operation has no status location"))?;
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/fhir+json"),
        );
        headers.insert(
            axum::http::header::CONTENT_LOCATION,
            axum::http::HeaderValue::from_str(location)
                .map_err(|_| ApiError::internal("Invalid async status location"))?,
        );
        headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        if result["separate_status"] == true {
            headers.insert(
                "Preference-Applied",
                axum::http::HeaderValue::from_static("respond-async, separate-export-status"),
            );
        }
        // An operation may describe the accepted job itself ($sql-export's
        // Parameters); otherwise an informational outcome.
        let body = match result.get("body") {
            Some(body) if body.is_object() => body.clone(),
            _ => serde_json::json!({"resourceType":"OperationOutcome","issue":[{
                "severity":"information","code":"informational","diagnostics":"Asynchronous request accepted"
            }]}),
        };
        Ok((StatusCode::ACCEPTED, headers, Json(body)).into_response())
    } else if let Some(binary) = raw_binary_return(code, &result)? {
        Ok(binary)
    } else {
        Ok((StatusCode::OK, Json(result)).into_response())
    }
}

/// An operation whose only output is `return: Binary` answers with the
/// Binary's content in its media type (FHIR operations, "return" parameter;
/// SQL on FHIR returns view rows this way).
fn raw_binary_return(code: &str, result: &serde_json::Value) -> Result<Option<Response>, ApiError> {
    if !matches!(code, "viewdefinition-run" | "sql-run" | "convert")
        || result["resourceType"] != "Binary"
    {
        return Ok(None);
    }
    // The client asked for a FHIR representation: the Binary resource itself.
    if result[super::sof::ENVELOPE_KEY] == true {
        let mut binary = result.clone();
        if let Some(object) = binary.as_object_mut() {
            object.remove(super::sof::ENVELOPE_KEY);
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/fhir+json"),
        );
        return Ok(Some(
            (StatusCode::OK, headers, Json(binary)).into_response(),
        ));
    }
    use base64::Engine as _;
    let content_type = result["contentType"]
        .as_str()
        .ok_or_else(|| ApiError::internal("Binary result has no contentType"))?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(result["data"].as_str().unwrap_or_default())
        .map_err(|_| ApiError::internal("Binary result data is not base64"))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_str(content_type)
            .map_err(|_| ApiError::internal("Invalid Binary contentType"))?,
    );
    // $convert: values the maps could not carry over.
    if let Some(outcome) = super::fml::outcome_header(result)
        && let Ok(value) = axum::http::HeaderValue::from_str(&outcome)
    {
        headers.insert("x-conversion-outcome", value);
    }
    Ok(Some((StatusCode::OK, headers, data).into_response()))
}

/// Handler for system-level operations (e.g., `GET /$operation` or `POST /$operation`).
///
/// Routes operations like `/$meta`, `/$convert`, etc.
pub async fn system_operation_handler(
    State(state): State<AppState>,
    context: OperationContext,
    Path(operation): Path<String>,
    params: OperationParams,
) -> Result<impl IntoResponse, ApiError> {
    // Strip the $ prefix if present
    let code = operation.trim_start_matches('$');

    // Check if the operation is defined at system level
    let op_def = state.fhir_operations.get_system_operation(code);

    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${} not found at system level",
            code
        )));
    }

    // Look for a handler implementation
    let handler = state.operation_handlers.get(code);

    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_system(&state, &context, &params_value)
                .await
                .map_err(ApiError::from)?;

            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${} is not implemented",
            code
        ))),
    }
}

/// Handler for type-level operations (e.g., `GET /Patient/$operation`).
///
/// Routes operations like `/Patient/$validate`, `/ValueSet/$expand`, etc.
pub async fn type_operation_handler(
    State(state): State<AppState>,
    context: OperationContext,
    Path((resource_type, operation)): Path<(String, String)>,
    params: OperationParams,
) -> Result<impl IntoResponse, ApiError> {
    let code = operation.trim_start_matches('$');

    // Check if the operation is defined at type level for this resource type
    let op_def = state
        .fhir_operations
        .get_type_operation(&resource_type, code);

    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${} not found for type {}",
            code, resource_type
        )));
    }

    // Look for a handler implementation
    let handler = state.operation_handlers.get(code);

    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_type(&state, &context, &resource_type, &params_value)
                .await
                .map_err(ApiError::from)?;

            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${} is not implemented",
            code
        ))),
    }
}

/// Handler for instance-level operations (e.g., `GET /Patient/123/$operation`).
///
/// Routes operations like `/Patient/123/$validate`, `/Patient/123/$everything`, etc.
///
/// # Note
/// This handler validates that the operation parameter starts with `$`.
/// If it doesn't, a 404 is returned indicating the path is not a valid operation.
/// Combined GET handler for instance-level operations and history.
///
/// Dispatches `_history` requests to the history handler and `$operation` requests
/// to the operation handler. These must share a route because matchit cannot have
/// both `/{a}/{b}/_history` and `/{a}/{b}/{c}` as separate routes.
/// `DELETE [base]/[type]/[id]/_history`: everything but the current version.
pub async fn delete_instance_history_handler(
    State(state): State<AppState>,
    context: OperationContext,
    Path((resource_type, id, segment)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    if segment != "_history" {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    delete_history(&state, &context, &resource_type, &id, None).await
}

/// The same on the types with a compartment, whose routes take only `id` and the segment.
pub async fn delete_compartment_history_handler(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    State(state): State<AppState>,
    context: OperationContext,
    Path((id, segment)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if segment != "_history" {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let resource_type = uri
        .path()
        .strip_prefix("/fhir/")
        .unwrap_or(uri.path())
        .split('/')
        .next()
        .unwrap_or_default();
    delete_history(&state, &context, resource_type, &id, None).await
}

/// `DELETE [base]/[type]/[id]/_history/[vid]`: one version, never the current one.
pub async fn delete_version_handler(
    State(state): State<AppState>,
    context: OperationContext,
    Path((resource_type, id, version)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let Ok(parsed) = version.parse::<i64>() else {
        return Err(ApiError::not_found(format!(
            "{resource_type}/{id}/_history/{version} not found"
        )));
    };
    delete_history(&state, &context, &resource_type, &id, Some(parsed)).await
}

async fn delete_history(
    state: &AppState,
    context: &OperationContext,
    resource_type: &str,
    id: &str,
    version: Option<i64>,
) -> Result<Response, ApiError> {
    super::expunge::require_administrator(state, context)?;
    if !state.resource_type_set.load().contains(resource_type) {
        return Err(ApiError::not_found(format!(
            "Unknown resource type {resource_type}"
        )));
    }
    let removal = octofhir_db_postgres::queries::crud::delete_history(
        &state.db_pool,
        resource_type,
        id,
        version,
    )
    .await
    .map_err(crate::handlers::map_storage_error)?;
    match removal {
        HistoryRemoval::Removed(versions) => {
            if let Some(cache) = &state.resource_cache {
                cache.invalidate(resource_type, id).await;
            }
            tracing::warn!(resource_type, id, versions, "History deleted");
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        HistoryRemoval::Current => Err(ApiError::conflict(
            "The current version stays; delete the resource instead",
        )),
        HistoryRemoval::NotFound => Err(ApiError::not_found(format!(
            "{resource_type}/{id} has no such version"
        ))),
    }
}

pub async fn instance_operation_or_history_handler(
    state: State<AppState>,
    context: OperationContext,
    authorization: Option<Extension<crate::authorization::AuthorizedHistory>>,
    Path((resource_type, id, operation)): Path<(String, String, String)>,
    Query(query_params): Query<Vec<(String, String)>>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
) -> Response {
    if operation == "_history" {
        let query = match Query::<crate::handlers::HistoryQueryParams>::try_from_uri(&uri) {
            Ok(query) => query,
            Err(error) => return ApiError::bad_request(error.to_string()).into_response(),
        };
        let path = Path((resource_type, id));
        match crate::handlers::instance_history(state, authorization, path, query).await {
            Ok(resp) => resp.into_response(),
            Err(e) => e.into_response(),
        }
    } else if is_operation(&operation) {
        let app_state = state.0;
        let code = operation.trim_start_matches('$');
        let op_def = app_state
            .fhir_operations
            .get_instance_operation(&resource_type, code);
        if op_def.is_none() {
            return ApiError::not_found(format!(
                "Operation ${code} not found for {resource_type}/{id}"
            ))
            .into_response();
        }
        let handler = app_state.operation_handlers.get(code);
        match handler {
            Some(h) => {
                let params = OperationParams::Get(query_params);
                let params_value = params.to_value();
                match h
                    .handle_instance(&app_state, &context, &resource_type, &id, &params_value)
                    .await
                {
                    Ok(result) => {
                        operation_response(code, result).unwrap_or_else(IntoResponse::into_response)
                    }
                    Err(e) => ApiError::from(e).into_response(),
                }
            }
            None => ApiError::not_implemented(format!("Operation ${code} is not implemented"))
                .into_response(),
        }
    } else {
        ApiError::not_found(format!(
            "Invalid path: /{resource_type}/{id}/{operation}. Operations must start with '$'"
        ))
        .into_response()
    }
}

pub async fn instance_operation_handler(
    State(state): State<AppState>,
    context: OperationContext,
    Path((resource_type, id, operation)): Path<(String, String, String)>,
    params: OperationParams,
) -> Result<impl IntoResponse, ApiError> {
    // Validate that this is actually an operation (starts with $)
    if !is_operation(&operation) {
        return Err(ApiError::not_found(format!(
            "Invalid operation path: /{}/{}/{}. Operations must start with '$'",
            resource_type, id, operation
        )));
    }

    let code = operation.trim_start_matches('$');

    // Check if the operation is defined at instance level for this resource type
    let op_def = state
        .fhir_operations
        .get_instance_operation(&resource_type, code);

    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${} not found for {}/{}",
            code, resource_type, id
        )));
    }

    // Look for a handler implementation
    let handler = state.operation_handlers.get(code);

    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_instance(&state, &context, &resource_type, &id, &params_value)
                .await
                .map_err(ApiError::from)?;

            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${} is not implemented",
            code
        ))),
    }
}

// =============================================================================
// Merged Handlers
// =============================================================================

/// Merged handler for GET `/{param}` route that dispatches to either:
/// - System-level operation handler if `param` starts with `$`
/// - Resource search handler otherwise
///
/// This allows a single route to handle both `/$meta` and `/Patient`.
pub async fn merged_root_get_handler(
    uri: axum::extract::OriginalUri,
    state: State<AppState>,
    authorization: (
        OperationContext,
        Option<Extension<crate::authorization::AuthorizedSearch>>,
    ),
    headers: HeaderMap,
    Path(param): Path<String>,
    Query(query_params): Query<Vec<(String, String)>>,
    RawQuery(raw): RawQuery,
) -> Result<Response, ApiError> {
    let (context, visibility) = authorization;
    if is_operation(&param) {
        // Dispatch to system operation handler
        let params = OperationParams::Get(query_params);
        let result = system_operation_handler_internal(state, context, param, params).await?;
        Ok(result.into_response())
    } else {
        // Dispatch to resource search handler
        let result = handlers::search_resource(
            uri,
            state,
            visibility,
            headers,
            Path(param),
            Query(query_params.into_iter().collect()),
            RawQuery(raw),
        )
        .await?;
        Ok(result.into_response())
    }
}

/// Merged handler for POST `/{param}` route that dispatches to either:
/// - System-level operation handler if `param` starts with `$`
/// - Resource create handler otherwise
pub async fn merged_root_post_handler(
    state: State<AppState>,
    context: OperationContext,
    authorization: Option<Extension<crate::write::AuthorizedWrite>>,
    Path(param): Path<String>,
    headers: HeaderMap,
    Query(query_params): Query<Vec<(String, String)>>,
    request: Request,
) -> Result<Response, ApiError> {
    if param == "Binary"
        && let Some(config) = state.config.files.s3.clone()
        && crate::binary_s3::upload_content_type(&headers).is_some()
    {
        return crate::binary_s3::upload(
            state.0,
            context,
            authorization,
            &config,
            headers,
            request.into_body(),
        )
        .await;
    }
    let body = match axum::body::Bytes::from_request(request, &state.0).await {
        Ok(body) => body,
        Err(error) => return Ok(error.into_response()),
    };
    if is_operation(&param) {
        // Parse body as JSON for operation (empty body → null)
        let value: serde_json::Value = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body)
                .map_err(|e| ApiError::bad_request(format!("Invalid JSON: {}", e)))?
        };
        let params = OperationParams::post_with_query(value, query_params);
        let result = system_operation_handler_internal(state, context, param, params).await?;
        Ok(result.into_response())
    } else {
        // Dispatch to resource create handler - need to reconstruct JSON
        let json_value: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("Invalid JSON: {}", e)))?;
        let result =
            handlers::create_resource(state, Path(param), authorization, headers, Json(json_value))
                .await?;
        Ok(result.into_response())
    }
}

/// Merged handler for GET `/{resource_type}/{param}` route that dispatches to either:
/// - Type-level operation handler if `param` starts with `$`
/// - Resource read handler otherwise
pub async fn merged_type_get_handler(
    state: State<AppState>,
    context: OperationContext,
    authorization: Option<Extension<crate::authorization::AuthorizedRead>>,
    Path((resource_type, param)): Path<(String, String)>,
    Query(query_params): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if is_operation(&param) {
        // Dispatch to type operation handler
        let params = OperationParams::Get(query_params);
        let result =
            type_operation_handler_internal(state, context, resource_type, param, params).await?;
        Ok(result.into_response())
    } else {
        // Dispatch to resource read handler (param is the resource id)
        let result = handlers::read_resource(
            state,
            authorization,
            Path((resource_type, param)),
            headers,
            Query(query_params.into_iter().collect()),
            Some(context),
        )
        .await?;
        Ok(result.into_response())
    }
}

/// Merged handler for POST `/{resource_type}/{param}` route that dispatches to:
/// - Type-level operation handler if `param` starts with `$`
/// - Returns 405 Method Not Allowed otherwise (POST to /{type}/{id} is not valid)
pub async fn merged_type_post_handler(
    state: State<AppState>,
    context: OperationContext,
    Path((resource_type, param)): Path<(String, String)>,
    Query(query_params): Query<Vec<(String, String)>>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    if is_operation(&param) {
        // Parse body as JSON for operation (empty body → null)
        let value: serde_json::Value = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body)
                .map_err(|e| ApiError::bad_request(format!("Invalid JSON: {}", e)))?
        };
        let params = OperationParams::post_with_query(value, query_params);
        let result =
            type_operation_handler_internal(state, context, resource_type, param, params).await?;
        Ok(result.into_response())
    } else {
        // POST to /{type}/{id} is not a valid FHIR operation
        Err(ApiError::bad_request(format!(
            "POST to /{}/{} is not supported. Use PUT to update a resource.",
            resource_type, param
        )))
    }
}

/// POST handler for compartment routes like `/Patient/{id}/{param}`.
///
/// Compartment routes (e.g. `/Patient/{id}/{resource_type}`) match before the
/// generic `/{resource_type}/{id}/{operation}` route. This POST handler dispatches
/// `$operation` requests to the instance-level operation handler.
pub async fn compartment_post_handler(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    State(state): State<AppState>,
    context: OperationContext,
    Path((id, param)): Path<(String, String)>,
    Query(query_params): Query<Vec<(String, String)>>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    if is_operation(&param) {
        // Extract compartment type from URI: /fhir/Patient/123/$validate → "Patient"
        let compartment_type = uri
            .path()
            .strip_prefix("/fhir/")
            .unwrap_or(uri.path())
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();

        let value: serde_json::Value = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body)
                .map_err(|e| ApiError::bad_request(format!("Invalid JSON: {}", e)))?
        };
        let params = OperationParams::post_with_query(value, query_params);
        instance_operation_handler_internal(
            &state,
            &context,
            &compartment_type,
            &id,
            &param,
            params,
        )
        .await
    } else {
        Err(ApiError::bad_request(
            "POST to this compartment path is not supported.".to_string(),
        ))
    }
}

// =============================================================================
// Internal Helper Functions
// =============================================================================

/// Internal system operation handler that takes pre-parsed parameters.
async fn system_operation_handler_internal(
    State(state): State<AppState>,
    context: OperationContext,
    operation: String,
    params: OperationParams,
) -> Result<impl IntoResponse, ApiError> {
    let code = operation.trim_start_matches('$');

    let op_def = state.fhir_operations.get_system_operation(code);
    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${} not found at system level",
            code
        )));
    }

    let handler = state.operation_handlers.get(code);
    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_system(&state, &context, &params_value)
                .await
                .map_err(ApiError::from)?;
            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${} is not implemented",
            code
        ))),
    }
}

/// Internal instance operation handler that takes pre-parsed parameters.
pub(crate) async fn instance_operation_handler_internal(
    state: &AppState,
    context: &OperationContext,
    resource_type: &str,
    id: &str,
    operation: &str,
    params: OperationParams,
) -> Result<Response, ApiError> {
    let code = operation.trim_start_matches('$');

    let op_def = state
        .fhir_operations
        .get_instance_operation(resource_type, code);
    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${code} not found for {resource_type}/{id}"
        )));
    }

    let handler = state.operation_handlers.get(code);
    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_instance(state, context, resource_type, id, &params_value)
                .await
                .map_err(ApiError::from)?;
            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${code} is not implemented"
        ))),
    }
}

/// Internal type operation handler that takes pre-parsed parameters.
async fn type_operation_handler_internal(
    State(state): State<AppState>,
    context: OperationContext,
    resource_type: String,
    operation: String,
    params: OperationParams,
) -> Result<impl IntoResponse, ApiError> {
    let code = operation.trim_start_matches('$');

    let op_def = state
        .fhir_operations
        .get_type_operation(&resource_type, code);
    if op_def.is_none() {
        return Err(ApiError::not_found(format!(
            "Operation ${} not found for type {}",
            code, resource_type
        )));
    }

    let handler = state.operation_handlers.get(code);
    match handler {
        Some(h) => {
            let params_value = params.to_value();
            let result = h
                .handle_type(&state, &context, &resource_type, &params_value)
                .await
                .map_err(ApiError::from)?;
            operation_response(code, result)
        }
        None => Err(ApiError::not_implemented(format!(
            "Operation ${} is not implemented",
            code
        ))),
    }
}
