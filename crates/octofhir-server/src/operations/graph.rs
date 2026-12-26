//! $graph Operation Handler
//!
//! Implements the FHIR $graph operation for retrieving a graph of interconnected
//! resources defined by a GraphDefinition resource.
//!
//! The operation is invoked at instance level: `GET/POST [base]/[Resource]/[id]/$graph`
//! with a `graph` parameter referencing a GraphDefinition that defines which related
//! resources to include.
//!
//! # Algorithm
//!
//! 1. Resolve the GraphDefinition (by ID, canonical URL, or inline)
//! 2. Read the focal resource
//! 3. Traverse links defined in GraphDefinition using BFS:
//!    - **Forward links** (path set): extract references at the path, resolve them
//!    - **Reverse links** (params set): search for resources referencing the current one
//! 4. Return a Bundle of type "collection" with all discovered resources

use crate::operations::handler::OperationLevel;

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashSet;

use super::handler::{OperationError, OperationHandler};
use crate::server::AppState;
use octofhir_api::{Bundle, BundleEntry, RawJson};
use octofhir_core::fhir_reference::{FhirReference, parse_reference};
use octofhir_storage::{SearchParams, StoredResource};

use octofhir_graph::{
    GraphDefinitionModel, GraphError, Resolver, extract_param_value, parse_graph_definition,
    traverse,
};

impl From<GraphError> for OperationError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::InvalidParameters(message) => Self::InvalidParameters(message),
            GraphError::NotImplemented(message) => Self::NotImplemented(message),
            GraphError::Internal(message) => Self::Internal(message),
        }
    }
}

struct AuthorizedGraph<'a> {
    state: &'a AppState,
    context: &'a crate::operations::OperationContext,
    remapper: crate::bundle_references::BundleReferenceRemapper,
}

impl Resolver for AuthorizedGraph<'_> {
    type Error = OperationError;

    async fn forward(
        &mut self,
        resource: &StoredResource,
        path: &str,
        target_type: &str,
    ) -> Result<Vec<StoredResource>, OperationError> {
        resolve_forward(
            self.state,
            self.context,
            resource,
            path,
            target_type,
            &mut self.remapper,
        )
        .await
    }
    async fn reverse(
        &mut self,
        resource: &StoredResource,
        target_type: &str,
        params: &str,
    ) -> Result<Vec<StoredResource>, OperationError> {
        resolve_reverse(self.state, self.context, resource, target_type, params).await
    }
    async fn matches_profile(
        &mut self,
        resource: &Value,
        profile: Option<&str>,
    ) -> Result<bool, OperationError> {
        matches_profile(self.state, resource, profile).await
    }
}

async fn link_references(
    state: &AppState,
    resource: &Value,
    path: &str,
    remapper: &mut crate::bundle_references::BundleReferenceRemapper,
) -> Result<Vec<FhirReference>, OperationError> {
    let references = if path == "*" {
        remapper
            .references(state.model_provider.as_ref(), resource)
            .await?
    } else {
        let collection = octofhir_fhirpath::Collection::from_json_resource(
            resource.clone(),
            Some(state.model_provider.clone()),
        )
        .await
        .map_err(|error| {
            OperationError::InvalidParameters(format!("Cannot evaluate graph path: {error}"))
        })?;
        let evaluation = octofhir_fhirpath::EvaluationContext::new(
            collection,
            state.model_provider.clone(),
            None,
            None,
            None,
        );
        let result = state
            .fhirpath_engine
            .evaluate(path, &evaluation)
            .await
            .map_err(|error| {
                OperationError::InvalidParameters(format!("Cannot evaluate graph path: {error}"))
            })?;
        let mut references = Vec::new();
        for value in result.value {
            let octofhir_fhirpath::FhirPathValue::Resource(resource, info, _) = value else {
                return Err(OperationError::InvalidParameters(
                    "GraphDefinition path must select References".into(),
                ));
            };
            if info.name.as_deref().unwrap_or(&info.type_name) != "Reference" {
                return Err(OperationError::InvalidParameters(
                    "GraphDefinition path must select References".into(),
                ));
            }
            if let Some(reference) = resource.to_json()["reference"].as_str() {
                references.push(reference.to_owned());
            }
        }
        references
    };
    Ok(references
        .into_iter()
        .filter_map(|reference| parse_reference(&reference, Some(&state.fhir_base_url())).ok())
        .collect())
}

async fn matches_profile(
    state: &AppState,
    resource: &Value,
    profile: Option<&str>,
) -> Result<bool, OperationError> {
    let Some(profile) = profile else {
        return Ok(true);
    };
    if state
        .model_provider
        .get_schema_by_url(profile)
        .await
        .is_none()
    {
        return Err(OperationError::NotImplemented(format!(
            "GraphDefinition profile is unavailable: {profile}"
        )));
    }
    Ok(state
        .validation_service
        .validate_against_profiles(resource, &[profile.to_owned()])
        .await
        .valid)
}

// ---------------------------------------------------------------------------
// GraphDefinition lookup
// ---------------------------------------------------------------------------

/// Resolve the GraphDefinition from the operation parameters.
///
/// Supports:
/// - String value: looked up by ID, then by canonical URL
/// - Object value (inline POST): parsed directly
async fn resolve_graph_definition(
    state: &AppState,
    context: &crate::operations::OperationContext,
    params: &Value,
) -> Result<GraphDefinitionModel, OperationError> {
    // Extract the "graph" parameter from the Parameters resource
    let graph_value = extract_param_value(params, "graph");

    match graph_value {
        Some(Value::String(ref s)) => resolve_graph_by_string(state, context, s).await,
        Some(Value::Object(_)) => {
            // Inline GraphDefinition (POST body)
            parse_graph_definition(graph_value.as_ref().unwrap()).map_err(Into::into)
        }
        _ => Err(OperationError::InvalidParameters(
            "Missing required 'graph' parameter. Provide a GraphDefinition ID or canonical URL."
                .into(),
        )),
    }
}

/// Look up a GraphDefinition by ID or canonical URL string.
async fn resolve_graph_by_string(
    state: &AppState,
    context: &crate::operations::OperationContext,
    value: &str,
) -> Result<GraphDefinitionModel, OperationError> {
    if let Some(id) = value
        .strip_prefix("GraphDefinition/")
        .or_else(|| (!value.contains(['/', ':', '|'])).then_some(value))
    {
        return context
            .read(state, "GraphDefinition", id)
            .await?
            .map(|stored| parse_graph_definition(&stored.resource))
            .transpose()?
            .ok_or_else(|| OperationError::NotFound("GraphDefinition not found".into()));
    }

    let (canonical, version) = value
        .split_once('|')
        .map_or((value, None), |(url, version)| (url, Some(version)));
    url::Url::parse(canonical).map_err(|_| {
        OperationError::InvalidParameters(
            "graph requires a GraphDefinition ID or absolute canonical URI".into(),
        )
    })?;
    let mut search_params = SearchParams::new()
        .with_count(2)
        .with_param("url", canonical);
    if let Some(version) = version {
        if version.is_empty() || version.contains('|') {
            return Err(OperationError::InvalidParameters(
                "Invalid graph canonical version".into(),
            ));
        }
        search_params = search_params.with_param("version", version);
    }
    let result = context
        .search(state, "GraphDefinition", &search_params)
        .await?;
    if result.entries.len() > 1 || result.has_more {
        return Err(OperationError::InvalidParameters(
            "GraphDefinition canonical matches multiple resources; supply an unambiguous version"
                .into(),
        ));
    }
    if let Some(entry) = result.entries.first() {
        return parse_graph_definition(&entry.resource).map_err(Into::into);
    }

    Err(OperationError::NotFound(format!(
        "GraphDefinition '{}' not found",
        value
    )))
}

/// Forward reference resolution: extract refs from the resource at the path.
async fn resolve_forward(
    state: &AppState,
    context: &crate::operations::OperationContext,
    resource: &StoredResource,
    path: &str,
    target_type: &str,
    remapper: &mut crate::bundle_references::BundleReferenceRemapper,
) -> Result<Vec<StoredResource>, OperationError> {
    let refs = link_references(state, &resource.resource, path, remapper).await?;

    let mut results = Vec::new();
    let mut current_ids = Vec::new();
    let mut seen = HashSet::new();
    for fhir_ref in refs {
        if fhir_ref.resource_type != target_type
            || !seen.insert((fhir_ref.id.clone(), fhir_ref.version.clone()))
        {
            continue;
        }
        let Some(version) = &fhir_ref.version else {
            current_ids.push(fhir_ref.id);
            continue;
        };
        let stored = context
            .vread_reference(state, &fhir_ref.resource_type, &fhir_ref.id, version)
            .await;
        match stored {
            Ok(Some(stored)) => results.push(stored),
            Ok(None) => {
                tracing::debug!(
                    reference = %fhir_ref,
                    "Referenced resource not found during $graph traversal"
                );
            }
            Err(e) => {
                if !e.is_forbidden() {
                    return Err(e);
                }
                tracing::debug!(
                    reference = %fhir_ref,
                    error = %e,
                    "Error reading resource during $graph traversal"
                );
            }
        }
    }
    for ids in current_ids.chunks(1000) {
        match context.read_many(state, target_type, ids).await {
            Ok(resources) => results.extend(resources),
            Err(error) if error.is_forbidden() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(results)
}

/// Reverse reference resolution: search for resources that reference the current one.
async fn resolve_reverse(
    state: &AppState,
    context: &crate::operations::OperationContext,
    resource: &StoredResource,
    target_type: &str,
    params: &str,
) -> Result<Vec<StoredResource>, OperationError> {
    let reference_value = format!("{}/{}", resource.resource_type, resource.id);

    let mut search_params = if params.contains('=') {
        let encoded: String =
            url::form_urlencoded::byte_serialize(reference_value.as_bytes()).collect();
        let query = params.replace("{ref}", &encoded);
        octofhir_search::parse_query_string(&query, 1000, 1000)
    } else {
        SearchParams::new()
            .with_count(1000)
            .with_param(params, &reference_value)
    };

    let mut resources = Vec::new();
    loop {
        match context.search(state, target_type, &search_params).await {
            Ok(result) => {
                let count = result.entries.len();
                resources.extend(result.entries);
                if resources.len() > state.config.search.include_limits.max_resources {
                    return Err(OperationError::InvalidParameters(
                        "$graph reverse traversal exceeds the resource budget".into(),
                    ));
                }
                if !result.has_more {
                    return Ok(resources);
                }
                if count == 0 {
                    return Err(OperationError::Internal(
                        "$graph reverse search made no progress".into(),
                    ));
                }
                search_params.offset = Some(
                    search_params
                        .offset
                        .unwrap_or(0)
                        .checked_add(u32::try_from(count).map_err(|_| {
                            OperationError::InvalidParameters(
                                "$graph search offset overflow".into(),
                            )
                        })?)
                        .ok_or_else(|| {
                            OperationError::InvalidParameters(
                                "$graph search offset overflow".into(),
                            )
                        })?,
                );
            }
            Err(e) => {
                if !e.is_forbidden() {
                    return Err(e);
                }
                tracing::debug!(
                    target_type,
                    params,
                    error = %e,
                    "Error searching reverse references during $graph traversal"
                );
                return Ok(Vec::new());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bundle construction
// ---------------------------------------------------------------------------

fn build_collection_bundle(
    resources: Vec<StoredResource>,
    base_url: &str,
) -> Result<Value, OperationError> {
    let entries = resources
        .into_iter()
        .map(|stored| BundleEntry {
            full_url: Some(format!(
                "{}/fhir/{}/{}",
                base_url.trim_end_matches('/'),
                stored.resource_type,
                stored.id
            )),
            resource: Some(RawJson::from(stored.resource)),
            search: None,
            request: None,
            response: None,
        })
        .collect();

    let bundle = Bundle::collection(entries);

    serde_json::to_value(bundle)
        .map_err(|e| OperationError::Internal(format!("Failed to serialize bundle: {}", e)))
}

// ---------------------------------------------------------------------------
// OperationHandler
// ---------------------------------------------------------------------------

pub struct GraphOperation;

impl Default for GraphOperation {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphOperation {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl OperationHandler for GraphOperation {
    fn supports_level(&self, level: OperationLevel, _resource_type: Option<&str>) -> bool {
        level == OperationLevel::Instance
    }

    fn code(&self) -> &str {
        "graph"
    }

    async fn handle_instance(
        &self,
        state: &AppState,
        context: &crate::operations::OperationContext,
        resource_type: &str,
        id: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        // 1. Resolve GraphDefinition
        let graph_def = resolve_graph_definition(state, context, params).await?;

        // 2. Validate resource type matches GraphDefinition.start
        if graph_def.start != resource_type {
            return Err(OperationError::InvalidParameters(format!(
                "Resource type '{}' does not match GraphDefinition start type '{}'",
                resource_type, graph_def.start
            )));
        }

        // 3. Read the focal resource
        let focal = context
            .read(state, resource_type, id)
            .await?
            .ok_or_else(|| {
                OperationError::NotFound(format!("{}/{} not found", resource_type, id))
            })?;
        if !matches_profile(state, &focal.resource, graph_def.profile.as_deref()).await? {
            return Err(OperationError::InvalidParameters(
                "Focal resource does not satisfy GraphDefinition.profile".into(),
            ));
        }

        // 4. Traverse the graph
        let mut resolver = AuthorizedGraph {
            state,
            context,
            remapper: Default::default(),
        };
        let resources = traverse(
            &mut resolver,
            state.config.search.include_limits,
            focal,
            &graph_def,
        )
        .await?;

        // 5. Build collection Bundle
        build_collection_bundle(resources, &state.base_url)
    }
}
