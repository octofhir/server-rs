//! Parse GraphDefinition constraints and walk authorized resources breadth first.
//! Resolvers supply only records visible to the caller. No database or HTTP state
//! is required by the traversal itself.
#[cfg(test)]
use octofhir_core::fhir_reference::{FhirReference, parse_reference};
use octofhir_storage::{IncludeLimits, StoredResource};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    #[error("{0}")]
    InvalidParameters(String),
    #[error("{0}")]
    NotImplemented(String),
    #[error("{0}")]
    Internal(String),
}

/// Request-scoped access to authorized references and profile validation.
pub trait Resolver: Send {
    type Error: From<GraphError> + Send;
    fn forward(
        &mut self,
        resource: &StoredResource,
        path: &str,
        target_type: &str,
    ) -> impl Future<Output = Result<Vec<StoredResource>, Self::Error>> + Send;
    fn reverse(
        &mut self,
        resource: &StoredResource,
        target_type: &str,
        params: &str,
    ) -> impl Future<Output = Result<Vec<StoredResource>, Self::Error>> + Send;
    fn matches_profile(
        &mut self,
        resource: &Value,
        profile: Option<&str>,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

/// Parsed representation of a GraphDefinition resource.
pub struct GraphDefinitionModel {
    /// The resource type where the graph starts (e.g. "Patient").
    pub start: String,
    pub profile: Option<String>,
    /// Top-level link definitions.
    links: Vec<LinkModel>,
}

/// A single link in a GraphDefinition.
#[derive(Clone, PartialEq, Eq, Hash)]
struct LinkModel {
    /// Dot-notation path to follow (e.g. "Patient.managingOrganization").
    /// `None` means this is a reverse-reference link resolved via `target.params`.
    path: Option<String>,
    min: Option<usize>,
    max: Option<usize>,
    /// Target specifications.
    targets: Vec<TargetModel>,
}

/// A target resource type for a link.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TargetModel {
    /// Target resource type (e.g. "Organization").
    resource_type: String,
    /// Search parameter name for reverse references (e.g. "patient").
    params: Option<String>,
    profile: Option<String>,
    /// Nested links for recursive traversal.
    links: Vec<LinkModel>,
}

// ---------------------------------------------------------------------------
// GraphDefinition parsing
// ---------------------------------------------------------------------------

pub fn parse_graph_definition(value: &Value) -> Result<GraphDefinitionModel, GraphError> {
    let start = value
        .get("start")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            GraphError::InvalidParameters(
                "GraphDefinition is missing required 'start' field".into(),
            )
        })?
        .to_string();

    let links = array(value, "link")?
        .iter()
        .map(parse_link)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(GraphDefinitionModel {
        start,
        profile: optional_string(value, "profile")?,
        links,
    })
}

fn optional_string(value: &Value, name: &str) -> Result<Option<String>, GraphError> {
    value
        .get(name)
        .map(|value| {
            value
                .as_str()
                .filter(|value| !value.is_empty())
                .map(String::from)
                .ok_or_else(|| {
                    GraphError::InvalidParameters(format!(
                        "GraphDefinition {name} must be a nonempty string"
                    ))
                })
        })
        .transpose()
}

fn array<'a>(value: &'a Value, name: &str) -> Result<&'a [Value], GraphError> {
    match value.get(name) {
        None => Ok(&[]),
        Some(Value::Array(values)) => Ok(values),
        Some(_) => Err(GraphError::InvalidParameters(format!(
            "GraphDefinition {name} must be an array"
        ))),
    }
}

fn parse_link(value: &Value) -> Result<LinkModel, GraphError> {
    let path = optional_string(value, "path")?;
    if let Some(path) = &path
        && path != "*"
    {
        let ast = octofhir_fhirpath::parse_expression(path).map_err(|error| {
            GraphError::InvalidParameters(format!("Invalid GraphDefinition path: {error}"))
        })?;
        if contains_resolve(&ast) {
            return Err(GraphError::InvalidParameters(
                "GraphDefinition path must not invoke resolve()".into(),
            ));
        }
    }
    // These constraints require slice and compartment rule evaluation; never
    // return a successful graph after silently ignoring them.
    if value.get("sliceName").is_some() {
        return Err(GraphError::NotImplemented(
            "GraphDefinition sliceName constraints are unsupported".into(),
        ));
    }
    let min = value
        .get("min")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    GraphError::InvalidParameters(
                        "GraphDefinition min requires a nonnegative integer".into(),
                    )
                })
        })
        .transpose()?;
    let max = optional_string(value, "max")?
        .map(|value| {
            if value == "*" {
                Ok(None)
            } else {
                value.parse::<usize>().map(Some).map_err(|_| {
                    GraphError::InvalidParameters(
                        "GraphDefinition max requires a nonnegative integer or *".into(),
                    )
                })
            }
        })
        .transpose()?
        .flatten();
    if min.zip(max).is_some_and(|(min, max)| min > max) {
        return Err(GraphError::InvalidParameters(
            "GraphDefinition min exceeds max".into(),
        ));
    }

    let targets = array(value, "target")?
        .iter()
        .map(parse_target)
        .collect::<Result<Vec<_>, _>>()?;

    if path.is_none()
        && targets.iter().any(|target| {
            target
                .params
                .as_deref()
                .is_none_or(|params| !params.contains("{ref}"))
        })
    {
        return Err(GraphError::InvalidParameters(
            "GraphDefinition reverse link requires target.params containing {ref}".into(),
        ));
    }

    Ok(LinkModel {
        path,
        min,
        max,
        targets,
    })
}

fn parse_target(value: &Value) -> Result<TargetModel, GraphError> {
    let resource_type = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            GraphError::InvalidParameters("GraphDefinition link target missing 'type'".into())
        })?
        .to_string();

    let params = optional_string(value, "params")?;
    if value
        .get("compartment")
        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
    {
        return Err(GraphError::NotImplemented(
            "GraphDefinition compartment constraints are unsupported".into(),
        ));
    }

    let links = array(value, "link")?
        .iter()
        .map(parse_link)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(TargetModel {
        resource_type,
        params,
        profile: optional_string(value, "profile")?,
        links,
    })
}

fn contains_resolve(node: &octofhir_fhirpath::ast::ExpressionNode) -> bool {
    use octofhir_fhirpath::ast::ExpressionNode as E;
    match node {
        E::FunctionCall(node) => {
            node.name == "resolve" || node.arguments.iter().any(contains_resolve)
        }
        E::MethodCall(node) => {
            node.method == "resolve"
                || contains_resolve(&node.object)
                || node.arguments.iter().any(contains_resolve)
        }
        E::PropertyAccess(node) => contains_resolve(&node.object),
        E::IndexAccess(node) => contains_resolve(&node.object) || contains_resolve(&node.index),
        E::BinaryOperation(node) => contains_resolve(&node.left) || contains_resolve(&node.right),
        E::UnaryOperation(node) => contains_resolve(&node.operand),
        E::Lambda(node) => contains_resolve(&node.body),
        E::Collection(node) => node.elements.iter().any(contains_resolve),
        E::Parenthesized(node) => contains_resolve(node),
        E::TypeCast(node) => contains_resolve(&node.expression),
        E::Filter(node) => contains_resolve(&node.base) || contains_resolve(&node.condition),
        E::Union(node) => contains_resolve(&node.left) || contains_resolve(&node.right),
        E::TypeCheck(node) => contains_resolve(&node.expression),
        E::Path(node) => contains_resolve(&node.base),
        E::InstanceSelector(node) => node
            .elements
            .iter()
            .any(|(_, value)| contains_resolve(value)),
        E::Literal(_) | E::Identifier(_) | E::Variable(_) | E::TypeInfo(_) => false,
    }
}

// ---------------------------------------------------------------------------
// JSON path resolution
// ---------------------------------------------------------------------------

/// Navigate a dot-separated path in a JSON value, flattening arrays at each level.
///
/// Returns all terminal values reached by following the path.
#[cfg(test)]
fn resolve_json_path<'a>(value: &'a Value, path: &str) -> Vec<&'a Value> {
    let mut current = vec![value];

    for segment in path.split('.') {
        let mut next = Vec::new();
        for val in current {
            match val {
                Value::Object(map) => {
                    if let Some(child) = map.get(segment) {
                        match child {
                            Value::Array(arr) => next.extend(arr.iter()),
                            other => next.push(other),
                        }
                    }
                }
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(child) = item.get(segment) {
                            match child {
                                Value::Array(inner) => next.extend(inner.iter()),
                                other => next.push(other),
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        current = next;
    }

    current
}

/// Extract FHIR references from a resource at a dot-notation path.
///
/// The path may start with a `ResourceType.` prefix (e.g. `"Patient.managingOrganization"`)
/// which is stripped before navigating the JSON.
#[cfg(test)]
fn collect_references_at_path(resource: &Value, path: &str, base_url: &str) -> Vec<FhirReference> {
    // Strip leading ResourceType. prefix if present
    let field_path = if let Some(dot_pos) = path.find('.') {
        let first_segment = &path[..dot_pos];
        if first_segment
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
        {
            &path[dot_pos + 1..]
        } else {
            path
        }
    } else {
        path
    };

    let values = resolve_json_path(resource, field_path);

    let mut refs = Vec::new();
    for val in values {
        // Reference object: { "reference": "Patient/123" }
        if let Some(ref_str) = val.get("reference").and_then(|r| r.as_str())
            && let Ok(parsed) = parse_reference(ref_str, Some(base_url))
        {
            refs.push(parsed);
        }
    }
    refs
}

/// Extract a named parameter value from a FHIR Parameters resource.
pub fn extract_param_value(params: &Value, name: &str) -> Option<Value> {
    params
        .get("parameter")
        .and_then(|arr| arr.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|p| p.get("name").and_then(|n| n.as_str()) == Some(name))
        })
        .and_then(|p| {
            // Try valueString, valueUri, valueCanonical (all string types)
            p.get("valueString")
                .or_else(|| p.get("valueUri"))
                .or_else(|| p.get("valueCanonical"))
                .cloned()
                // Or an inline resource
                .or_else(|| p.get("resource").cloned())
        })
}

// ---------------------------------------------------------------------------
/// A work item for BFS traversal.
struct WorkItem {
    resource: StoredResource,
    links: Vec<LinkModel>,
    depth: usize,
}

/// Traverse the resource graph starting from the focal resource.
pub async fn traverse<R: Resolver>(
    resolver: &mut R,
    limits: IncludeLimits,
    focal: StoredResource,
    graph_def: &GraphDefinitionModel,
) -> Result<Vec<StoredResource>, R::Error> {
    let mut visited: HashSet<(String, String, String)> = HashSet::new();
    let mut visited_links = HashSet::new();
    let mut results: Vec<StoredResource> = Vec::new();
    let mut queue: VecDeque<WorkItem> = VecDeque::new();

    let mut bytes = serde_json::to_vec(&focal.resource)
        .map_err(|error| GraphError::Internal(error.to_string()))?
        .len();
    if limits.max_resources == 0 || bytes > limits.max_bytes {
        return Err(GraphError::InvalidParameters(
            "$graph exceeds the configured resource or byte budget".into(),
        )
        .into());
    }

    // Seed with focal resource
    visited.insert((
        focal.resource_type.clone(),
        focal.id.clone(),
        focal.version_id.clone(),
    ));
    results.push(focal.clone());
    queue.push_back(WorkItem {
        resource: focal,
        links: graph_def.links.clone(),
        depth: 0,
    });

    while let Some(work) = queue.pop_front() {
        for link in &work.links {
            if !visited_links.insert((
                work.resource.resource_type.clone(),
                work.resource.id.clone(),
                work.resource.version_id.clone(),
                link.clone(),
            )) {
                continue;
            }
            if work.depth >= limits.max_depth {
                return Err(GraphError::InvalidParameters(
                    "$graph traversal exceeds the depth budget".into(),
                )
                .into());
            }
            let mut linked = HashSet::new();
            for target in &link.targets {
                let resolved = if let Some(ref path) = link.path {
                    resolver
                        .forward(&work.resource, path, &target.resource_type)
                        .await?
                } else if let Some(ref params) = target.params {
                    resolver
                        .reverse(&work.resource, &target.resource_type, params)
                        .await?
                } else {
                    continue;
                };

                for res in resolved {
                    if !resolver
                        .matches_profile(&res.resource, target.profile.as_deref())
                        .await?
                    {
                        continue;
                    }
                    let key = (
                        res.resource_type.clone(),
                        res.id.clone(),
                        res.version_id.clone(),
                    );
                    linked.insert(key.clone());
                    if visited.insert(key) {
                        bytes = bytes.saturating_add(
                            serde_json::to_vec(&res.resource)
                                .map_err(|error| GraphError::Internal(error.to_string()))?
                                .len(),
                        );
                        if results.len() >= limits.max_resources || bytes > limits.max_bytes {
                            return Err(GraphError::InvalidParameters(
                                "$graph traversal exceeds the resource budget".into(),
                            )
                            .into());
                        }
                        results.push(res.clone());
                    }
                    if !target.links.is_empty() {
                        queue.push_back(WorkItem {
                            resource: res,
                            links: target.links.clone(),
                            depth: work.depth + 1,
                        });
                    }
                }
            }
            if link.min.is_some_and(|min| linked.len() < min)
                || link.max.is_some_and(|max| linked.len() > max)
            {
                return Err(GraphError::InvalidParameters(
                    "Authorized graph does not satisfy link cardinality".into(),
                )
                .into());
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Edges;

    impl Resolver for Edges {
        type Error = GraphError;

        async fn forward(
            &mut self,
            resource: &StoredResource,
            path: &str,
            target_type: &str,
        ) -> Result<Vec<StoredResource>, GraphError> {
            assert_eq!(
                (resource.id.as_str(), path, target_type),
                ("p", "managingOrganization", "Organization")
            );
            let org =
                StoredResource::new("org", "1", target_type, json!({"resourceType":target_type}));
            Ok(vec![org.clone(), org])
        }

        async fn reverse(
            &mut self,
            resource: &StoredResource,
            target_type: &str,
            params: &str,
        ) -> Result<Vec<StoredResource>, GraphError> {
            assert_eq!(
                (resource.id.as_str(), target_type, params),
                ("org", "Patient", "organization={ref}")
            );
            Ok(vec![patient()])
        }

        async fn matches_profile(
            &mut self,
            _: &Value,
            profile: Option<&str>,
        ) -> Result<bool, GraphError> {
            Ok(profile != Some("urn:excluded"))
        }
    }

    fn patient() -> StoredResource {
        StoredResource::new("p", "1", "Patient", json!({"resourceType":"Patient"}))
    }

    #[tokio::test]
    async fn traversal_deduplicates_versions_and_enforces_limits_and_profiles() {
        let mut definition = json!({"start":"Patient","link":[{
            "path":"managingOrganization","min":1,"max":"1",
            "target":[{"type":"Organization","link":[{"target":[
                {"type":"Patient","params":"organization={ref}"}
            ]}]}]
        }]});
        let graph = parse_graph_definition(&definition).unwrap();
        let limits = IncludeLimits::default();
        let found = traverse(&mut Edges, limits, patient(), &graph)
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["p", "org"]
        );
        for restricted in [
            IncludeLimits {
                max_depth: 1,
                ..limits
            },
            IncludeLimits {
                max_resources: 1,
                ..limits
            },
            IncludeLimits {
                max_bytes: 1,
                ..limits
            },
        ] {
            assert!(matches!(
                traverse(&mut Edges, restricted, patient(), &graph).await,
                Err(GraphError::InvalidParameters(_))
            ));
        }
        definition["link"][0]["target"][0]["profile"] = json!("urn:excluded");
        let graph = parse_graph_definition(&definition).unwrap();
        assert!(
            matches!(traverse(&mut Edges, limits, patient(), &graph).await, Err(GraphError::InvalidParameters(msg)) if msg.contains("cardinality"))
        );
    }

    // -- resolve_json_path tests --

    #[test]
    fn test_resolve_simple_field() {
        let resource = json!({"name": "test"});
        let values = resolve_json_path(&resource, "name");
        assert_eq!(values.len(), 1);
        assert_eq!(values[0], "test");
    }

    #[test]
    fn test_resolve_nested_field() {
        let resource = json!({"managingOrganization": {"reference": "Organization/1"}});
        let values = resolve_json_path(&resource, "managingOrganization.reference");
        assert_eq!(values.len(), 1);
        assert_eq!(values[0], "Organization/1");
    }

    #[test]
    fn test_resolve_through_array() {
        let resource = json!({
            "name": [
                {"given": ["John", "James"]},
                {"given": ["Bob"]}
            ]
        });
        let values = resolve_json_path(&resource, "name.given");
        assert_eq!(values.len(), 3);
    }

    #[test]
    fn test_resolve_missing_path() {
        let resource = json!({"name": "test"});
        let values = resolve_json_path(&resource, "nonexistent.field");
        assert!(values.is_empty());
    }

    #[test]
    fn test_resolve_reference_array() {
        let resource = json!({
            "result": [
                {"reference": "Observation/1"},
                {"reference": "Observation/2"}
            ]
        });
        let values = resolve_json_path(&resource, "result");
        assert_eq!(values.len(), 2);
    }

    // -- collect_references_at_path tests --

    #[test]
    fn test_extract_single_reference() {
        let resource = json!({
            "resourceType": "Patient",
            "managingOrganization": {"reference": "Organization/1"}
        });
        let refs = collect_references_at_path(
            &resource,
            "Patient.managingOrganization",
            "http://localhost",
        );
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].resource_type, "Organization");
        assert_eq!(refs[0].id, "1");
    }

    #[test]
    fn test_extract_array_references() {
        let resource = json!({
            "resourceType": "DiagnosticReport",
            "result": [
                {"reference": "Observation/1"},
                {"reference": "Observation/2"}
            ]
        });
        let refs =
            collect_references_at_path(&resource, "DiagnosticReport.result", "http://localhost");
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].resource_type, "Observation");
        assert_eq!(refs[1].id, "2");
    }

    #[test]
    fn test_extract_strips_resource_type_prefix() {
        let resource = json!({
            "subject": {"reference": "Patient/123"}
        });
        let refs = collect_references_at_path(&resource, "Observation.subject", "http://localhost");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].resource_type, "Patient");
    }

    #[test]
    fn test_extract_skips_unresolvable_references() {
        let resource = json!({
            "subject": {"reference": "#contained-ref"}
        });
        let refs = collect_references_at_path(&resource, "Observation.subject", "http://localhost");
        assert!(refs.is_empty());
    }

    // -- parse_graph_definition tests --

    #[test]
    fn test_parse_simple_graph_definition() {
        let gd = json!({
            "resourceType": "GraphDefinition",
            "start": "Patient",
            "link": [{
                "path": "Patient.managingOrganization",
                "target": [{
                    "type": "Organization"
                }]
            }]
        });
        let model = parse_graph_definition(&gd).unwrap();
        assert_eq!(model.start, "Patient");
        assert_eq!(model.links.len(), 1);
        assert_eq!(
            model.links[0].path.as_deref(),
            Some("Patient.managingOrganization")
        );
        assert_eq!(model.links[0].targets.len(), 1);
        assert_eq!(model.links[0].targets[0].resource_type, "Organization");
    }

    #[test]
    fn test_parse_nested_links() {
        let gd = json!({
            "resourceType": "GraphDefinition",
            "start": "DiagnosticReport",
            "link": [{
                "path": "DiagnosticReport.result",
                "target": [{
                    "type": "Observation",
                    "link": [{
                        "path": "Observation.specimen",
                        "target": [{
                            "type": "Specimen"
                        }]
                    }]
                }]
            }]
        });
        let model = parse_graph_definition(&gd).unwrap();
        assert_eq!(model.start, "DiagnosticReport");
        let nested = &model.links[0].targets[0].links;
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].targets[0].resource_type, "Specimen");
    }

    #[test]
    fn test_parse_reverse_link() {
        let gd = json!({
            "resourceType": "GraphDefinition",
            "start": "Patient",
            "link": [{
                "target": [{
                    "type": "Observation",
                    "params": "patient={ref}"
                }]
            }]
        });
        let model = parse_graph_definition(&gd).unwrap();
        assert!(model.links[0].path.is_none());
        assert_eq!(
            model.links[0].targets[0].params.as_deref(),
            Some("patient={ref}")
        );
    }

    #[test]
    fn test_parse_missing_start() {
        let gd = json!({"resourceType": "GraphDefinition"});
        assert!(parse_graph_definition(&gd).is_err());
    }

    #[test]
    fn malformed_graph_rules_are_never_dropped() {
        for link in [
            json!({"target":[{}]}),
            json!({"target":[{"type":"Observation","params":"status=final"}]}),
            json!({"path":"Patient.link.other.resolve()","target":[{"type":"Patient"}]}),
            json!({"path":"Patient.link.where(other.resolve().active).other","target":[{"type":"Patient"}]}),
            json!({"path":"Patient.link.other","min":2,"max":"1"}),
            json!({"path":"Patient.link.other","min":-1}),
            json!({"path":"Patient.link.other","max":"invalid"}),
            json!({"path":"Patient.link.other","target":"Patient"}),
            json!({"path":"Patient.link.other","target":[{"type":"Patient","link":[{"target":[{}]}]}]}),
        ] {
            assert!(parse_graph_definition(&json!({"start":"Patient","link":[link]})).is_err());
        }
        assert!(parse_graph_definition(&json!({"start":"Patient","link":{}})).is_err());
        assert!(parse_graph_definition(&json!({"start":"Patient","link":[{"path":"Patient.link.where(other.display = 'resolve()').other","min":0,"max":"*","target":[{"type":"Patient"}]}]})).is_ok());
        for link in [
            json!({"path":"Patient.link.other","sliceName":"linked"}),
            json!({"path":"Patient.link.other","target":[{"type":"Patient","compartment":[{"use":"requirement","code":"Patient","rule":"identical"}]}]}),
        ] {
            assert!(matches!(
                parse_graph_definition(&json!({"start":"Patient","link":[link]})),
                Err(GraphError::NotImplemented(_))
            ));
        }
    }

    // -- extract_param_value tests --

    #[test]
    fn test_extract_param_string() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "graph", "valueString": "my-graph-def"}]
        });
        let val = extract_param_value(&params, "graph");
        assert_eq!(val.unwrap().as_str().unwrap(), "my-graph-def");
    }

    #[test]
    fn test_extract_param_uri() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "graph", "valueUri": "http://example.org/GraphDefinition/1"}]
        });
        let val = extract_param_value(&params, "graph");
        assert!(val.unwrap().as_str().unwrap().starts_with("http"));
    }

    #[test]
    fn test_extract_param_missing() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": []
        });
        assert!(extract_param_value(&params, "graph").is_none());
    }

    #[test]
    fn test_extract_param_inline_resource() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "graph",
                "resource": {
                    "resourceType": "GraphDefinition",
                    "start": "Patient"
                }
            }]
        });
        let val = extract_param_value(&params, "graph");
        assert!(val.unwrap().is_object());
    }
}
