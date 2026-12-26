//! CodeSystem/$validate-code and ValueSet/$validate-code Operations
//!
//! Implements the FHIR $validate-code operation for both CodeSystem and ValueSet.
//!
//! Specifications:
//! - CodeSystem: <http://hl7.org/fhir/codesystem-operation-validate-code.html>
//! - ValueSet: <http://hl7.org/fhir/valueset-operation-validate-code.html>
//!
//! Supported invocation levels:
//! - System: `POST /$validate-code` with url or coding
//! - Type: `GET/POST /CodeSystem/$validate-code` or `/ValueSet/$validate-code`
//! - Instance: `GET/POST /CodeSystem/{id}/$validate-code` or `/ValueSet/{id}/$validate-code`

use crate::operations::handler::OperationLevel;

use async_trait::async_trait;
use octofhir_terminology_ops::{
    find_concept_in_hierarchy,
    validate_code::{
        extract_from_codeable_concept, extract_from_coding, infer_system_from_valueset,
        is_abstract_concept, validate_code_system, validate_in_expansion,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::canonical::get_manager;
use crate::operations::{OperationError, OperationHandler};
use crate::server::AppState;

/// Parameters for the $validate-code operation.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidateCodeParams {
    /// Canonical URL of the CodeSystem or ValueSet
    pub url: Option<String>,

    /// The code to validate
    pub code: Option<String>,

    /// The code system for the code (required for ValueSet validation)
    pub system: Option<String>,

    /// The version of the code system
    pub system_version: Option<String>,

    /// The display text to validate
    pub display: Option<String>,

    /// A Coding to validate (alternative to code+system)
    #[serde(default)]
    pub coding: Option<Value>,

    /// A CodeableConcept to validate (alternative to code+system)
    #[serde(default)]
    pub codeable_concept: Option<Value>,

    /// If true, infer the system from the ValueSet definition
    /// (when only one system is included in the ValueSet)
    #[serde(default)]
    pub infer_system: Option<bool>,

    /// If true, abstract codes are allowed (default: false)
    /// Abstract codes are used for grouping and normally cannot be selected
    #[serde(default)]
    pub abstract_allowed: Option<bool>,

    /// If true, the response says which definitions decided the answer
    #[serde(default, rename = "_explain")]
    pub explain: Option<bool>,
}

/// A definition's identity in an `_explain` output.
fn definition_parts(resource_type: &str, definition: &Value, source: &str) -> Vec<Value> {
    let mut parts = vec![json!({"name": "type", "valueCode": resource_type})];
    if let Some(url) = definition.get("url").and_then(Value::as_str) {
        parts.push(json!({"name": "url", "valueUri": url}));
    }
    if let Some(version) = definition.get("version").and_then(Value::as_str) {
        parts.push(json!({"name": "version", "valueString": version}));
    }
    parts.push(json!({"name": "source", "valueString": source}));
    parts
}

pub use octofhir_terminology_ops::validate_code::ValidateCodeResult;
/// The $validate-code operation handler.
pub struct ValidateCodeOperation;

impl ValidateCodeOperation {
    pub fn new() -> Self {
        Self
    }

    /// Extract parameters from a FHIR Parameters resource or query params.
    fn extract_params(params: &Value) -> Result<ValidateCodeParams, OperationError> {
        let params = super::lenient_parameters(params);
        let params: &Value = &params;
        // Check if this is a Parameters resource
        if params.get("resourceType").and_then(|v| v.as_str()) == Some("Parameters") {
            let mut validate_params = ValidateCodeParams::default();

            if let Some(parameters) = params.get("parameter").and_then(|v| v.as_array()) {
                for param in parameters {
                    let name = param.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    match name {
                        "url" => {
                            validate_params.url = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "code" => {
                            validate_params.code = param
                                .get("valueCode")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "system" => {
                            validate_params.system = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "systemVersion" => {
                            validate_params.system_version = param
                                .get("valueString")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "display" => {
                            validate_params.display = param
                                .get("valueString")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "coding" => {
                            validate_params.coding = param.get("valueCoding").cloned();
                        }
                        "codeableConcept" => {
                            validate_params.codeable_concept =
                                param.get("valueCodeableConcept").cloned();
                        }
                        "inferSystem" => {
                            validate_params.infer_system =
                                param.get("valueBoolean").and_then(|v| v.as_bool());
                        }
                        "abstractAllowed" | "abstract" => {
                            validate_params.abstract_allowed =
                                param.get("valueBoolean").and_then(|v| v.as_bool());
                        }
                        "_explain" => {
                            validate_params.explain = param
                                .get("valueBoolean")
                                .and_then(|v| v.as_bool())
                                .or_else(|| param.get("valueString").map(|v| v == "true"));
                        }
                        _ => {}
                    }
                }
            }

            Ok(validate_params)
        } else {
            // Assume it's a flat object with query parameters
            let validate_params: ValidateCodeParams =
                serde_json::from_value(params.clone()).unwrap_or_default();
            Ok(validate_params)
        }
    }

    /// Validate a code against a CodeSystem.
    async fn validate_code_system(
        &self,
        state: &AppState,
        code_system_url: Option<&str>,
        code_system_id: Option<&str>,
        code: &str,
        display: Option<&str>,
        abstract_allowed: bool,
    ) -> Result<ValidateCodeResult, OperationError> {
        // Load the CodeSystem
        let code_system = if let Some(id) = code_system_id {
            self.load_code_system_by_id(state, id).await?
        } else if let Some(url) = code_system_url {
            self.load_code_system_by_url(url).await?
        } else {
            return Err(OperationError::InvalidParameters(
                "Either 'url' parameter or CodeSystem instance ID is required".into(),
            ));
        };

        Ok(validate_code_system(
            &code_system,
            code,
            display,
            abstract_allowed,
        ))
    }

    /// Validate a code against a ValueSet.
    async fn validate_value_set(
        &self,
        state: &AppState,
        value_set_url: Option<&str>,
        value_set_id: Option<&str>,
        code: &str,
        system: Option<&str>,
        display: Option<&str>,
        infer_system: bool,
        abstract_allowed: bool,
    ) -> Result<ValidateCodeResult, OperationError> {
        // Load the ValueSet
        let value_set = if let Some(id) = value_set_id {
            self.load_value_set_by_id(state, id).await?
        } else if let Some(url) = value_set_url {
            self.load_value_set_by_url(url).await?
        } else {
            return Err(OperationError::InvalidParameters(
                "Either 'url' parameter or ValueSet instance ID is required".into(),
            ));
        };

        // Try to infer system if not provided and inferSystem is true
        let effective_system = if system.is_none() && infer_system {
            infer_system_from_valueset(&value_set)
        } else {
            system.map(String::from)
        };

        // First check if ValueSet has an existing expansion
        if let Some(expansion) = value_set.get("expansion") {
            return Ok(validate_in_expansion(
                expansion,
                code,
                effective_system.as_deref(),
                display,
                abstract_allowed,
            ));
        }

        // No expansion, need to process compose
        if let Some(compose) = value_set.get("compose") {
            return self
                .validate_in_compose(
                    compose,
                    code,
                    effective_system.as_deref(),
                    display,
                    abstract_allowed,
                )
                .await;
        }

        // No compose or expansion
        Ok(ValidateCodeResult::invalid(
            "ValueSet has no expansion or compose definition".into(),
        ))
    }

    /// Validate code against ValueSet compose definition.
    async fn validate_in_compose(
        &self,
        compose: &Value,
        code: &str,
        system: Option<&str>,
        display: Option<&str>,
        abstract_allowed: bool,
    ) -> Result<ValidateCodeResult, OperationError> {
        // First check excludes
        if let Some(excludes) = compose.get("exclude").and_then(|v| v.as_array()) {
            for exclude in excludes {
                let exclude_system = exclude.get("system").and_then(|v| v.as_str());
                if let Some(concepts) = exclude.get("concept").and_then(|v| v.as_array()) {
                    for concept in concepts {
                        let concept_code = concept.get("code").and_then(|v| v.as_str());
                        if concept_code == Some(code) {
                            // If system specified, check it matches
                            if let Some(expected_system) = system {
                                if exclude_system == Some(expected_system) {
                                    return Ok(ValidateCodeResult::invalid(format!(
                                        "Code '{}' is explicitly excluded from this ValueSet",
                                        code
                                    )));
                                }
                            } else if exclude_system.is_some() {
                                // No system provided, but code is excluded from some system
                                return Ok(ValidateCodeResult::invalid(format!(
                                    "Code '{}' is explicitly excluded from this ValueSet",
                                    code
                                )));
                            }
                        }
                    }
                }
            }
        }

        // Check includes
        if let Some(includes) = compose.get("include").and_then(|v| v.as_array()) {
            for include in includes {
                let include_system = include.get("system").and_then(|v| v.as_str());

                // If system is specified in params, it must match include's system
                if let Some(expected_system) = system
                    && include_system != Some(expected_system)
                {
                    continue;
                }

                // Check explicit concept list
                if let Some(concepts) = include.get("concept").and_then(|v| v.as_array()) {
                    for concept in concepts {
                        let concept_code = concept.get("code").and_then(|v| v.as_str());
                        let concept_display = concept.get("display").and_then(|v| v.as_str());

                        if concept_code == Some(code) {
                            // Check if abstract
                            if !abstract_allowed && is_abstract_concept(concept) {
                                return Ok(ValidateCodeResult {
                                    result: false,
                                    message: Some(format!(
                                        "Code '{}' is abstract and cannot be used for data entry. Set 'abstractAllowed=true' to allow abstract codes.",
                                        code
                                    )),
                                    display: concept_display.map(String::from),
                                });
                            }

                            // Found the code
                            if let Some(expected_display) = display
                                && let Some(actual_display) = concept_display
                                && actual_display != expected_display
                            {
                                return Ok(ValidateCodeResult {
                                    result: true,
                                    message: Some(format!(
                                        "Code is valid, but display '{}' does not match expected '{}'",
                                        actual_display, expected_display
                                    )),
                                    display: Some(actual_display.to_string()),
                                });
                            }
                            return Ok(ValidateCodeResult::valid(
                                concept_display.map(String::from),
                            ));
                        }
                    }
                } else if include_system.is_some() {
                    // No concept list means all codes from system are included
                    // We need to validate against the CodeSystem
                    if let Some(sys) = include_system {
                        match self.load_code_system_by_url(sys).await {
                            Ok(cs) => {
                                let concepts = cs
                                    .get("concept")
                                    .and_then(|v| v.as_array())
                                    .cloned()
                                    .unwrap_or_default();

                                if let Some(found) = find_concept_in_hierarchy(&concepts, code) {
                                    let concept_display =
                                        found.get("display").and_then(|v| v.as_str());

                                    // Check if abstract
                                    if !abstract_allowed && is_abstract_concept(found) {
                                        return Ok(ValidateCodeResult {
                                            result: false,
                                            message: Some(format!(
                                                "Code '{}' is abstract and cannot be used for data entry. Set 'abstractAllowed=true' to allow abstract codes.",
                                                code
                                            )),
                                            display: concept_display.map(String::from),
                                        });
                                    }

                                    if let Some(expected_display) = display
                                        && let Some(actual_display) = concept_display
                                        && actual_display != expected_display
                                    {
                                        return Ok(ValidateCodeResult {
                                            result: true,
                                            message: Some(format!(
                                                "Code is valid, but display '{}' does not match expected '{}'",
                                                actual_display, expected_display
                                            )),
                                            display: Some(actual_display.to_string()),
                                        });
                                    }
                                    return Ok(ValidateCodeResult::valid(
                                        concept_display.map(String::from),
                                    ));
                                }
                            }
                            Err(e) => {
                                tracing::warn!(system = %sys, error = %e, "Failed to load CodeSystem for validation");
                            }
                        }
                    }
                }
            }
        }

        Ok(ValidateCodeResult::invalid(format!(
            "Code '{}' not found in ValueSet",
            code
        )))
    }

    /// Load a CodeSystem by URL from canonical manager.
    async fn load_code_system_by_url(&self, url: &str) -> Result<Value, OperationError> {
        Ok(self.find_canonical("CodeSystem", url).await?.0)
    }

    /// The definition at a canonical URL in the loaded packages, with its package.
    async fn find_canonical(
        &self,
        resource_type: &str,
        url: &str,
    ) -> Result<(Value, String), OperationError> {
        let manager = get_manager()
            .ok_or_else(|| OperationError::Internal("Canonical manager not available".into()))?;

        let escaped_url = regex::escape(url);
        let search_result = manager
            .search()
            .await
            .resource_type(resource_type)
            .canonical_pattern(&format!("^{}$", escaped_url))
            .limit(10)
            .execute()
            .await
            .map_err(|e| {
                OperationError::Internal(format!("Failed to search for {resource_type}: {e}"))
            })?;

        search_result
            .resources
            .into_iter()
            .find(|r| r.resource.content.get("url").and_then(|v| v.as_str()) == Some(url))
            .map(|r| {
                let package = format!("{}#{}", r.index.package_name, r.index.package_version);
                (r.resource.content, package)
            })
            .ok_or_else(|| {
                OperationError::NotFound(format!("{resource_type} with url '{url}' not found"))
            })
    }

    /// Load a CodeSystem by ID from storage.
    async fn load_code_system_by_id(
        &self,
        state: &AppState,
        id: &str,
    ) -> Result<Value, OperationError> {
        let result =
            state.storage.read("CodeSystem", id).await.map_err(|e| {
                OperationError::Internal(format!("Failed to read CodeSystem: {}", e))
            })?;

        match result {
            Some(stored) => Ok(stored.resource),
            None => {
                // Try canonical manager as fallback
                let manager = get_manager();
                if let Some(mgr) = manager {
                    let search_result = mgr
                        .search()
                        .await
                        .resource_type("CodeSystem")
                        .text(id)
                        .limit(20)
                        .execute()
                        .await
                        .map_err(|e| {
                            OperationError::Internal(format!("Failed to search canonical: {}", e))
                        })?;

                    search_result
                        .resources
                        .into_iter()
                        .find(|r| r.resource.content.get("id").and_then(|v| v.as_str()) == Some(id))
                        .map(|r| r.resource.content)
                        .ok_or_else(|| {
                            OperationError::NotFound(format!("CodeSystem '{}' not found", id))
                        })
                } else {
                    Err(OperationError::NotFound(format!(
                        "CodeSystem '{}' not found",
                        id
                    )))
                }
            }
        }
    }

    /// Load a ValueSet by URL from canonical manager.
    async fn load_value_set_by_url(&self, url: &str) -> Result<Value, OperationError> {
        Ok(self.find_canonical("ValueSet", url).await?.0)
    }

    /// `_explain`: which definitions decided a result and where they came from. Answers
    /// "why does this code pass here and fail there" when packages carry several versions.
    async fn explanation(
        &self,
        state: &AppState,
        resource_type: &str,
        url: Option<&str>,
        id: Option<&str>,
        system: Option<&str>,
    ) -> Result<Value, OperationError> {
        let (definition, source) = match (id, url) {
            (Some(id), _) if resource_type == "ValueSet" => (
                self.load_value_set_by_id(state, id).await?,
                "stored".to_owned(),
            ),
            (Some(id), _) => (
                self.load_code_system_by_id(state, id).await?,
                "stored".to_owned(),
            ),
            (None, Some(url)) => self.find_canonical(resource_type, url).await?,
            (None, None) => {
                return Err(OperationError::InvalidParameters(
                    "_explain requires a definition".into(),
                ));
            }
        };
        let mut parts = definition_parts(resource_type, &definition, &source);
        if resource_type == "ValueSet" {
            let method = if definition.get("expansion").is_some() {
                "expansion"
            } else {
                "compose"
            };
            parts.push(json!({"name": "method", "valueCode": method}));
            let system = system
                .map(str::to_owned)
                .or_else(|| infer_system_from_valueset(&definition));
            if let Some(system) = system {
                let part = match self.find_canonical("CodeSystem", &system).await {
                    Ok((code_system, package)) => json!({
                        "name": "codeSystem",
                        "part": definition_parts("CodeSystem", &code_system, &package),
                    }),
                    // A system with no loaded definition is checked by its listing alone.
                    Err(_) => json!({"name": "codeSystem", "part": [
                        {"name": "url", "valueUri": system},
                        {"name": "source", "valueString": "not loaded"},
                    ]}),
                };
                parts.push(part);
            }
        }
        Ok(json!({"name": "explain", "part": parts}))
    }

    /// Adds the `_explain` output when the request asked for it.
    async fn explained(
        &self,
        state: &AppState,
        result: Value,
        request: &ValidateCodeParams,
        resource_type: &str,
        id: Option<&str>,
        system: Option<&str>,
    ) -> Result<Value, OperationError> {
        if request.explain != Some(true) {
            return Ok(result);
        }
        let explanation = self
            .explanation(state, resource_type, request.url.as_deref(), id, system)
            .await?;
        let mut result = result;
        if let Some(parameters) = result["parameter"].as_array_mut() {
            parameters.push(explanation);
        }
        Ok(result)
    }

    /// Load a ValueSet by ID from storage.
    async fn load_value_set_by_id(
        &self,
        state: &AppState,
        id: &str,
    ) -> Result<Value, OperationError> {
        let result = state
            .storage
            .read("ValueSet", id)
            .await
            .map_err(|e| OperationError::Internal(format!("Failed to read ValueSet: {}", e)))?;

        match result {
            Some(stored) => Ok(stored.resource),
            None => {
                // Try canonical manager as fallback
                let manager = get_manager();
                if let Some(mgr) = manager {
                    let search_result = mgr
                        .search()
                        .await
                        .resource_type("ValueSet")
                        .text(id)
                        .limit(20)
                        .execute()
                        .await
                        .map_err(|e| {
                            OperationError::Internal(format!("Failed to search canonical: {}", e))
                        })?;

                    search_result
                        .resources
                        .into_iter()
                        .find(|r| r.resource.content.get("id").and_then(|v| v.as_str()) == Some(id))
                        .map(|r| r.resource.content)
                        .ok_or_else(|| {
                            OperationError::NotFound(format!("ValueSet '{}' not found", id))
                        })
                } else {
                    Err(OperationError::NotFound(format!(
                        "ValueSet '{}' not found",
                        id
                    )))
                }
            }
        }
    }
}

impl Default for ValidateCodeOperation {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OperationHandler for ValidateCodeOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::System || matches!(resource_type, Some("CodeSystem" | "ValueSet"))
    }

    fn code(&self) -> &str {
        "validate-code"
    }

    /// Handle system-level $validate-code (POST /$validate-code).
    async fn handle_system(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let validate_params = Self::extract_params(params)?;

        // Extract code/system/display from params (with fallback to coding/codeableConcept)
        let (code, system, display) = if let Some(ref coding) = validate_params.coding {
            extract_from_coding(coding)
        } else if let Some(ref cc) = validate_params.codeable_concept {
            extract_from_codeable_concept(cc)
        } else {
            (
                validate_params.code.clone(),
                validate_params.system.clone(),
                validate_params.display.clone(),
            )
        };

        let code = code.ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'code' parameter (or 'coding' or 'codeableConcept')".into(),
            )
        })?;

        // Determine if this is CodeSystem or ValueSet validation based on URL
        let url = validate_params.url.as_deref();

        if url.is_none() {
            return Err(OperationError::InvalidParameters(
                "The 'url' parameter is required for system-level $validate-code".into(),
            ));
        }

        let infer_system = validate_params.infer_system.unwrap_or(false);
        let abstract_allowed = validate_params.abstract_allowed.unwrap_or(false);

        // Try to determine if it's a CodeSystem or ValueSet URL
        // For now, if system is provided or inferSystem is true, assume ValueSet validation
        // Otherwise try CodeSystem first
        if system.is_some() || infer_system {
            // ValueSet validation
            let result = self
                .validate_value_set(
                    state,
                    url,
                    None,
                    &code,
                    system.as_deref(),
                    display.as_deref(),
                    infer_system,
                    abstract_allowed,
                )
                .await?
                .to_parameters();
            self.explained(
                state,
                result,
                &validate_params,
                "ValueSet",
                None,
                system.as_deref(),
            )
            .await
        } else {
            // Try CodeSystem validation
            let result = self
                .validate_code_system(
                    state,
                    url,
                    None,
                    &code,
                    display.as_deref(),
                    abstract_allowed,
                )
                .await?
                .to_parameters();
            self.explained(state, result, &validate_params, "CodeSystem", None, None)
                .await
        }
    }

    /// Handle type-level $validate-code (GET/POST /CodeSystem/$validate-code or /ValueSet/$validate-code).
    async fn handle_type(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let validate_params = Self::extract_params(params)?;

        // Extract code/system/display
        let (code, system, display) = if let Some(ref coding) = validate_params.coding {
            extract_from_coding(coding)
        } else if let Some(ref cc) = validate_params.codeable_concept {
            extract_from_codeable_concept(cc)
        } else {
            (
                validate_params.code.clone(),
                validate_params.system.clone(),
                validate_params.display.clone(),
            )
        };

        let code = code.ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'code' parameter (or 'coding' or 'codeableConcept')".into(),
            )
        })?;

        let url = validate_params.url.as_deref();
        let infer_system = validate_params.infer_system.unwrap_or(false);
        let abstract_allowed = validate_params.abstract_allowed.unwrap_or(false);

        match resource_type {
            "CodeSystem" => {
                if url.is_none() {
                    return Err(OperationError::InvalidParameters(
                        "The 'url' parameter is required for type-level CodeSystem/$validate-code"
                            .into(),
                    ));
                }
                let result = self
                    .validate_code_system(
                        state,
                        url,
                        None,
                        &code,
                        display.as_deref(),
                        abstract_allowed,
                    )
                    .await?
                    .to_parameters();
                self.explained(state, result, &validate_params, "CodeSystem", None, None)
                    .await
            }
            "ValueSet" => {
                if url.is_none() {
                    return Err(OperationError::InvalidParameters(
                        "The 'url' parameter is required for type-level ValueSet/$validate-code"
                            .into(),
                    ));
                }
                let result = self
                    .validate_value_set(
                        state,
                        url,
                        None,
                        &code,
                        system.as_deref(),
                        display.as_deref(),
                        infer_system,
                        abstract_allowed,
                    )
                    .await?
                    .to_parameters();
                self.explained(
                    state,
                    result,
                    &validate_params,
                    "ValueSet",
                    None,
                    system.as_deref(),
                )
                .await
            }
            _ => Err(OperationError::NotSupported(format!(
                "$validate-code is only supported on CodeSystem and ValueSet, not {}",
                resource_type
            ))),
        }
    }

    /// Handle instance-level $validate-code (GET/POST /CodeSystem/{id}/$validate-code or /ValueSet/{id}/$validate-code).
    async fn handle_instance(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        id: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let validate_params = Self::extract_params(params)?;

        // Extract code/system/display
        let (code, system, display) = if let Some(ref coding) = validate_params.coding {
            extract_from_coding(coding)
        } else if let Some(ref cc) = validate_params.codeable_concept {
            extract_from_codeable_concept(cc)
        } else {
            (
                validate_params.code.clone(),
                validate_params.system.clone(),
                validate_params.display.clone(),
            )
        };

        let code = code.ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'code' parameter (or 'coding' or 'codeableConcept')".into(),
            )
        })?;

        let infer_system = validate_params.infer_system.unwrap_or(false);
        let abstract_allowed = validate_params.abstract_allowed.unwrap_or(false);

        match resource_type {
            "CodeSystem" => {
                let result = self
                    .validate_code_system(
                        state,
                        None,
                        Some(id),
                        &code,
                        display.as_deref(),
                        abstract_allowed,
                    )
                    .await?
                    .to_parameters();
                self.explained(
                    state,
                    result,
                    &validate_params,
                    "CodeSystem",
                    Some(id),
                    None,
                )
                .await
            }
            "ValueSet" => {
                let result = self
                    .validate_value_set(
                        state,
                        None,
                        Some(id),
                        &code,
                        system.as_deref(),
                        display.as_deref(),
                        infer_system,
                        abstract_allowed,
                    )
                    .await?
                    .to_parameters();
                self.explained(
                    state,
                    result,
                    &validate_params,
                    "ValueSet",
                    Some(id),
                    system.as_deref(),
                )
                .await
            }
            _ => Err(OperationError::NotSupported(format!(
                "$validate-code is only supported on CodeSystem and ValueSet, not {}",
                resource_type
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_is_requested_and_described() {
        let parameters = json!({"resourceType":"Parameters","parameter":[
            {"name":"_explain","valueBoolean":true}]});
        let parsed = ValidateCodeOperation::extract_params(&parameters).unwrap();
        assert_eq!(parsed.explain, Some(true));
        let parts = definition_parts(
            "ValueSet",
            &json!({"url":"urn:vs","version":"1.2"}),
            "hl7.fhir.r4.core#4.0.1",
        );
        assert_eq!(parts[1]["valueUri"], "urn:vs");
        assert_eq!(parts[2]["valueString"], "1.2");
        assert_eq!(parts[3]["valueString"], "hl7.fhir.r4.core#4.0.1");
    }

    #[test]
    fn test_extract_params_from_query() {
        let params = json!({
            "url": "http://example.org/fhir/CodeSystem/test",
            "code": "ABC",
            "system": "http://example.org/codes",
            "display": "ABC Code"
        });

        let validate_params = ValidateCodeOperation::extract_params(&params).unwrap();
        assert_eq!(
            validate_params.url,
            Some("http://example.org/fhir/CodeSystem/test".to_string())
        );
        assert_eq!(validate_params.code, Some("ABC".to_string()));
        assert_eq!(
            validate_params.system,
            Some("http://example.org/codes".to_string())
        );
        assert_eq!(validate_params.display, Some("ABC Code".to_string()));
    }

    #[test]
    fn test_extract_params_from_parameters() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/fhir/ValueSet/test"},
                {"name": "code", "valueCode": "XYZ"},
                {"name": "system", "valueUri": "http://example.org/codes"}
            ]
        });

        let validate_params = ValidateCodeOperation::extract_params(&params).unwrap();
        assert_eq!(
            validate_params.url,
            Some("http://example.org/fhir/ValueSet/test".to_string())
        );
        assert_eq!(validate_params.code, Some("XYZ".to_string()));
        assert_eq!(
            validate_params.system,
            Some("http://example.org/codes".to_string())
        );
    }

    #[test]
    fn test_extract_params_with_infer_system() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/fhir/ValueSet/test"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "inferSystem", "valueBoolean": true},
                {"name": "abstractAllowed", "valueBoolean": true}
            ]
        });

        let validate_params = ValidateCodeOperation::extract_params(&params).unwrap();
        assert_eq!(validate_params.infer_system, Some(true));
        assert_eq!(validate_params.abstract_allowed, Some(true));
    }
}
