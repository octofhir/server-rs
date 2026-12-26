//! CodeSystem $lookup Operation
//!
//! Implements the FHIR CodeSystem/$lookup operation to look up a code
//! within a code system and return information about it.
//!
//! Specification: <http://hl7.org/fhir/codesystem-operation-lookup.html>
//!
//! Supported invocation levels:
//! - System: `POST /$lookup` with system and code parameters
//! - Type: `GET/POST /CodeSystem/$lookup` with system/url and code parameters
//! - Instance: `GET/POST /CodeSystem/{id}/$lookup` with code parameter

use crate::operations::handler::OperationLevel;

use async_trait::async_trait;
use octofhir_terminology_ops::{find_concept_in_hierarchy, lookup::build_result};
use serde::Deserialize;
use serde_json::Value;

use crate::canonical::get_manager;
use crate::operations::terminology::cache::{CodeSystemKey, get_cache};
use crate::operations::{OperationError, OperationHandler};
use crate::server::AppState;

/// Parameters for the $lookup operation.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupParams {
    /// The code to look up
    pub code: Option<String>,

    /// The code system URL (system parameter)
    pub system: Option<String>,

    /// A Coding to look up (alternative to code+system)
    #[serde(default)]
    pub coding: Option<Value>,

    /// The version of the code system
    pub version: Option<String>,

    /// The date of the code system to use (for temporal lookups)
    pub date: Option<String>,

    /// Properties to return (if not specified, return all available)
    #[serde(default)]
    pub property: Vec<String>,

    /// Language to use for display and designations
    pub display_language: Option<String>,
}

pub use octofhir_terminology_ops::lookup::{
    ConceptProperty, Designation, LookupResult, PropertyValue,
};
/// The $lookup operation handler.
pub struct LookupOperation;

impl LookupOperation {
    pub fn new() -> Self {
        Self
    }

    /// Extract parameters from a FHIR Parameters resource or query params.
    fn extract_params(params: &Value) -> Result<LookupParams, OperationError> {
        let params = super::lenient_parameters(params);
        let params: &Value = &params;
        if params.get("resourceType").and_then(|v| v.as_str()) == Some("Parameters") {
            let mut lookup_params = LookupParams::default();

            if let Some(parameters) = params.get("parameter").and_then(|v| v.as_array()) {
                for param in parameters {
                    let name = param.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    match name {
                        "code" => {
                            lookup_params.code = param
                                .get("valueCode")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "system" => {
                            lookup_params.system = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "coding" => {
                            lookup_params.coding = param.get("valueCoding").cloned();
                        }
                        "version" => {
                            lookup_params.version = param
                                .get("valueString")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "date" => {
                            lookup_params.date = param
                                .get("valueDateTime")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "property" => {
                            if let Some(prop) = param.get("valueCode").and_then(|v| v.as_str()) {
                                lookup_params.property.push(prop.to_string());
                            }
                        }
                        "displayLanguage" => {
                            lookup_params.display_language = param
                                .get("valueCode")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        _ => {}
                    }
                }
            }

            Ok(lookup_params)
        } else {
            // Assume it's a flat object with query parameters
            let lookup_params: LookupParams =
                serde_json::from_value(params.clone()).unwrap_or_default();
            Ok(lookup_params)
        }
    }

    /// Extract code and system from params, with coding fallback.
    fn resolve_code_system(params: &LookupParams) -> Result<(String, String), OperationError> {
        // Try coding first
        if let Some(ref coding) = params.coding {
            let code = coding
                .get("code")
                .and_then(|v| v.as_str())
                .map(String::from);
            let system = coding
                .get("system")
                .and_then(|v| v.as_str())
                .map(String::from);

            if let (Some(code), Some(system)) = (code, system) {
                return Ok((code, system));
            }
        }

        // Fall back to explicit parameters
        let code = params.code.clone().ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'code' parameter (or 'coding' with code)".into(),
            )
        })?;

        let system = params.system.clone().ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'system' parameter (or 'coding' with system)".into(),
            )
        })?;

        Ok((code, system))
    }

    /// Load a CodeSystem by URL from cache or canonical manager.
    async fn load_code_system_by_url(
        &self,
        url: &str,
        version: Option<&str>,
    ) -> Result<Value, OperationError> {
        let cache = get_cache();
        let cache_key = CodeSystemKey::new(url, version.map(String::from));

        // Check cache first
        if let Some(cached) = cache.get_code_system(&cache_key).await {
            tracing::debug!(url = %url, "CodeSystem loaded from cache");
            return Ok(cached.as_ref().clone());
        }

        let manager = get_manager()
            .ok_or_else(|| OperationError::Internal("Canonical manager not available".into()))?;

        let escaped_url = regex::escape(url);
        let search_result = manager
            .search()
            .await
            .resource_type("CodeSystem")
            .canonical_pattern(&format!("^{}$", escaped_url))
            .limit(10)
            .execute()
            .await
            .map_err(|e| {
                OperationError::Internal(format!("Failed to search for CodeSystem: {}", e))
            })?;

        let result = search_result
            .resources
            .into_iter()
            .find(|r| {
                let content = &r.resource.content;
                let url_match = content.get("url").and_then(|v| v.as_str()) == Some(url);
                let version_match = match version {
                    Some(ver) => content.get("version").and_then(|v| v.as_str()) == Some(ver),
                    None => true,
                };
                url_match && version_match
            })
            .map(|r| r.resource.content);

        // Cache the result (even if None to avoid repeated lookups)
        cache.insert_code_system(cache_key, result.clone()).await;

        result.ok_or_else(|| OperationError::NotFound(format!("CodeSystem '{}' not found", url)))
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

    /// Perform the lookup operation.
    async fn lookup(
        &self,
        state: &AppState,
        code_system_url: Option<&str>,
        code_system_id: Option<&str>,
        code: &str,
        version: Option<&str>,
        requested_properties: &[String],
    ) -> Result<LookupResult, OperationError> {
        // Load the CodeSystem
        let code_system = if let Some(id) = code_system_id {
            self.load_code_system_by_id(state, id).await?
        } else if let Some(url) = code_system_url {
            self.load_code_system_by_url(url, version).await?
        } else {
            return Err(OperationError::InvalidParameters(
                "Either 'system' parameter or CodeSystem instance ID is required".into(),
            ));
        };

        // Find the concept in the CodeSystem
        let concepts = code_system
            .get("concept")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let concept = find_concept_in_hierarchy(&concepts, code).ok_or_else(|| {
            let cs_name = code_system
                .get("name")
                .or_else(|| code_system.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            OperationError::NotFound(format!(
                "Code '{}' not found in CodeSystem '{}'",
                code, cs_name
            ))
        })?;

        // Build and return the result
        Ok(build_result(&code_system, concept, requested_properties))
    }
}

impl Default for LookupOperation {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OperationHandler for LookupOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::System || resource_type == Some("CodeSystem")
    }

    fn code(&self) -> &str {
        "lookup"
    }

    /// Handle system-level $lookup (POST /$lookup).
    async fn handle_system(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let lookup_params = Self::extract_params(params)?;
        let (code, system) = Self::resolve_code_system(&lookup_params)?;

        self.lookup(
            state,
            Some(&system),
            None,
            &code,
            lookup_params.version.as_deref(),
            &lookup_params.property,
        )
        .await
        .map(|r| r.to_parameters())
    }

    /// Handle type-level $lookup (GET/POST /CodeSystem/$lookup).
    async fn handle_type(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if resource_type != "CodeSystem" {
            return Err(OperationError::NotSupported(format!(
                "$lookup is only supported on CodeSystem, not {}",
                resource_type
            )));
        }

        let lookup_params = Self::extract_params(params)?;
        let (code, system) = Self::resolve_code_system(&lookup_params)?;

        self.lookup(
            state,
            Some(&system),
            None,
            &code,
            lookup_params.version.as_deref(),
            &lookup_params.property,
        )
        .await
        .map(|r| r.to_parameters())
    }

    /// Handle instance-level $lookup (GET/POST /CodeSystem/{id}/$lookup).
    async fn handle_instance(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        id: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if resource_type != "CodeSystem" {
            return Err(OperationError::NotSupported(format!(
                "$lookup is only supported on CodeSystem, not {}",
                resource_type
            )));
        }

        let lookup_params = Self::extract_params(params)?;

        // For instance-level, code is still required but system comes from the instance
        let code = if let Some(ref coding) = lookup_params.coding {
            coding
                .get("code")
                .and_then(|v| v.as_str())
                .map(String::from)
        } else {
            lookup_params.code.clone()
        };

        let code = code
            .ok_or_else(|| OperationError::InvalidParameters("Missing 'code' parameter".into()))?;

        self.lookup(
            state,
            None,
            Some(id),
            &code,
            lookup_params.version.as_deref(),
            &lookup_params.property,
        )
        .await
        .map(|r| r.to_parameters())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_extract_params_from_query() {
        let params = json!({
            "code": "8480-6",
            "system": "http://loinc.org",
            "version": "2.73"
        });

        let lookup_params = LookupOperation::extract_params(&params).unwrap();
        assert_eq!(lookup_params.code, Some("8480-6".to_string()));
        assert_eq!(lookup_params.system, Some("http://loinc.org".to_string()));
        assert_eq!(lookup_params.version, Some("2.73".to_string()));
    }

    #[test]
    fn test_extract_params_from_parameters() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "73211009"},
                {"name": "system", "valueUri": "http://snomed.info/sct"}
            ]
        });

        let lookup_params = LookupOperation::extract_params(&params).unwrap();
        assert_eq!(lookup_params.code, Some("73211009".to_string()));
        assert_eq!(
            lookup_params.system,
            Some("http://snomed.info/sct".to_string())
        );
    }

    #[test]
    fn test_resolve_code_system_from_params() {
        let params = LookupParams {
            code: Some("test-code".to_string()),
            system: Some("http://example.org".to_string()),
            ..Default::default()
        };

        let (code, system) = LookupOperation::resolve_code_system(&params).unwrap();
        assert_eq!(code, "test-code");
        assert_eq!(system, "http://example.org");
    }

    #[test]
    fn test_resolve_code_system_from_coding() {
        let params = LookupParams {
            coding: Some(json!({
                "system": "http://example.org",
                "code": "test-code"
            })),
            ..Default::default()
        };

        let (code, system) = LookupOperation::resolve_code_system(&params).unwrap();
        assert_eq!(code, "test-code");
        assert_eq!(system, "http://example.org");
    }
}
