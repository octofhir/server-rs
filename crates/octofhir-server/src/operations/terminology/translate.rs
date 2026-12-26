//! ConceptMap $translate Operation
//!
//! Implements the FHIR ConceptMap/$translate operation to translate a code
//! from one code system to another using ConceptMap resources.
//!
//! Specification: <http://hl7.org/fhir/conceptmap-operation-translate.html>
//!
//! Supported invocation levels:
//! - System: `POST /$translate` with code and source/target parameters
//! - Type: `GET/POST /ConceptMap/$translate`
//! - Instance: `GET/POST /ConceptMap/{id}/$translate`

use crate::operations::handler::OperationLevel;

use async_trait::async_trait;
use octofhir_terminology_ops::translate::{
    concept_map_matches_source, concept_map_matches_target, find_mappings,
};
use serde::Deserialize;
use serde_json::Value;

use crate::canonical::get_manager;
use crate::operations::terminology::cache::{ConceptMapKey, get_cache};
use crate::operations::{OperationError, OperationHandler};
use crate::server::AppState;

/// Parameters for the $translate operation.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslateParams {
    /// The code to translate
    pub code: Option<String>,

    /// The code system of the source code
    pub system: Option<String>,

    /// The version of the source code system
    pub version: Option<String>,

    /// A Coding to translate (alternative to code+system)
    #[serde(default)]
    pub coding: Option<Value>,

    /// A CodeableConcept to translate
    #[serde(default)]
    pub codeable_concept: Option<Value>,

    /// The source ValueSet URL (scope of source codes)
    pub source: Option<String>,

    /// The target ValueSet or CodeSystem URL
    pub target: Option<String>,

    /// Specific ConceptMap URL to use
    #[serde(rename = "conceptMap", alias = "url")]
    pub concept_map_url: Option<String>,

    /// Target code system URL (when target is not a ValueSet)
    pub target_system: Option<String>,

    /// Reverse translation (target -> source)
    #[serde(default)]
    pub reverse: bool,
}

pub use octofhir_terminology_ops::translate::{
    TranslateResult, TranslatedConcept, TranslationMatch, TranslationProduct,
};
/// The $translate operation handler.
pub struct TranslateOperation;

impl TranslateOperation {
    pub fn new() -> Self {
        Self
    }

    /// Extract parameters from a FHIR Parameters resource or query params.
    fn extract_params(params: &Value) -> Result<TranslateParams, OperationError> {
        let params = super::lenient_parameters(params);
        let params: &Value = &params;
        if params.get("resourceType").and_then(|v| v.as_str()) == Some("Parameters") {
            let mut translate_params = TranslateParams::default();

            if let Some(parameters) = params.get("parameter").and_then(|v| v.as_array()) {
                for param in parameters {
                    let name = param.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    match name {
                        "code" => {
                            translate_params.code = param
                                .get("valueCode")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "system" => {
                            translate_params.system = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "version" => {
                            translate_params.version = param
                                .get("valueString")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "coding" => {
                            translate_params.coding = param.get("valueCoding").cloned();
                        }
                        "codeableConcept" => {
                            translate_params.codeable_concept =
                                param.get("valueCodeableConcept").cloned();
                        }
                        "source" => {
                            translate_params.source = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "target" => {
                            translate_params.target = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "url" | "conceptMap" => {
                            translate_params.concept_map_url = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "targetSystem" => {
                            translate_params.target_system = param
                                .get("valueUri")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        "reverse" => {
                            translate_params.reverse = param
                                .get("valueBoolean")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                        }
                        _ => {}
                    }
                }
            }

            Ok(translate_params)
        } else {
            // Assume it's a flat object with query parameters
            let translate_params: TranslateParams =
                serde_json::from_value(params.clone()).unwrap_or_default();
            Ok(translate_params)
        }
    }

    /// Extract code and system from params, with coding/codeableConcept fallback.
    fn resolve_code_system(params: &TranslateParams) -> Result<(String, String), OperationError> {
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

        // Try codeableConcept
        if let Some(ref cc) = params.codeable_concept
            && let Some(codings) = cc.get("coding").and_then(|v| v.as_array())
        {
            for coding in codings {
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
        }

        // Fall back to explicit parameters
        let code = params.code.clone().ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'code' parameter (or 'coding' or 'codeableConcept')".into(),
            )
        })?;

        let system = params.system.clone().ok_or_else(|| {
            OperationError::InvalidParameters(
                "Missing 'system' parameter (or 'coding' with system)".into(),
            )
        })?;

        Ok((code, system))
    }

    /// Load a ConceptMap by URL from cache or canonical manager.
    async fn load_concept_map_by_url(&self, url: &str) -> Result<Value, OperationError> {
        let cache = get_cache();
        let cache_key = ConceptMapKey::new(url, None);

        // Check cache first
        if let Some(cached) = cache.get_concept_map(&cache_key).await {
            tracing::debug!(url = %url, "ConceptMap loaded from cache");
            return Ok(cached.as_ref().clone());
        }

        let manager = get_manager()
            .ok_or_else(|| OperationError::Internal("Canonical manager not available".into()))?;

        let escaped_url = regex::escape(url);
        let search_result = manager
            .search()
            .await
            .resource_type("ConceptMap")
            .canonical_pattern(&format!("^{}$", escaped_url))
            .limit(10)
            .execute()
            .await
            .map_err(|e| {
                OperationError::Internal(format!("Failed to search for ConceptMap: {}", e))
            })?;

        let result = search_result
            .resources
            .into_iter()
            .find(|r| r.resource.content.get("url").and_then(|v| v.as_str()) == Some(url))
            .map(|r| r.resource.content);

        // Cache the result
        cache.insert_concept_map(cache_key, result.clone()).await;

        result.ok_or_else(|| {
            OperationError::NotFound(format!("ConceptMap with url '{}' not found", url))
        })
    }

    /// Load a ConceptMap by ID from storage.
    async fn load_concept_map_by_id(
        &self,
        state: &AppState,
        id: &str,
    ) -> Result<Value, OperationError> {
        let result =
            state.storage.read("ConceptMap", id).await.map_err(|e| {
                OperationError::Internal(format!("Failed to read ConceptMap: {}", e))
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
                        .resource_type("ConceptMap")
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
                            OperationError::NotFound(format!("ConceptMap '{}' not found", id))
                        })
                } else {
                    Err(OperationError::NotFound(format!(
                        "ConceptMap '{}' not found",
                        id
                    )))
                }
            }
        }
    }

    /// Find ConceptMaps that can translate from source to target.
    async fn find_concept_maps(
        &self,
        source_system: &str,
        target_system: Option<&str>,
        concept_map_url: Option<&str>,
    ) -> Result<Vec<Value>, OperationError> {
        // If specific ConceptMap URL is provided, use only that
        if let Some(url) = concept_map_url {
            let cm = self.load_concept_map_by_url(url).await?;
            return Ok(vec![cm]);
        }

        // Otherwise, search for applicable ConceptMaps
        let manager = get_manager()
            .ok_or_else(|| OperationError::Internal("Canonical manager not available".into()))?;

        let search_result = manager
            .search()
            .await
            .resource_type("ConceptMap")
            .limit(50)
            .execute()
            .await
            .map_err(|e| {
                OperationError::Internal(format!("Failed to search ConceptMaps: {}", e))
            })?;

        // Filter ConceptMaps by source and target
        let concept_maps: Vec<Value> = search_result
            .resources
            .into_iter()
            .filter(|r| {
                let content = &r.resource.content;

                // Check if ConceptMap applies to source system
                let source_matches = concept_map_matches_source(content, source_system);

                // Check if ConceptMap applies to target system (if specified)
                let target_matches = match target_system {
                    Some(target) => concept_map_matches_target(content, target),
                    None => true,
                };

                source_matches && target_matches
            })
            .map(|r| r.resource.content)
            .collect();

        Ok(concept_maps)
    }

    /// Perform the translation operation.
    async fn translate(
        &self,
        state: &AppState,
        code: &str,
        source_system: &str,
        target_system: Option<&str>,
        concept_map_url: Option<&str>,
        concept_map_id: Option<&str>,
        reverse: bool,
    ) -> Result<TranslateResult, OperationError> {
        // Load ConceptMap(s)
        let concept_maps = if let Some(id) = concept_map_id {
            vec![self.load_concept_map_by_id(state, id).await?]
        } else {
            self.find_concept_maps(source_system, target_system, concept_map_url)
                .await?
        };

        if concept_maps.is_empty() {
            return Ok(TranslateResult::failure(format!(
                "No ConceptMap found for source system '{}'",
                source_system
            )));
        }

        // Search for mappings in each ConceptMap
        let mut all_matches = Vec::new();
        for cm in concept_maps {
            let matches = find_mappings(&cm, code, source_system, reverse);
            all_matches.extend(matches);
        }

        Ok(TranslateResult::success(all_matches))
    }
}

impl Default for TranslateOperation {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OperationHandler for TranslateOperation {
    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::System || resource_type == Some("ConceptMap")
    }

    fn code(&self) -> &str {
        "translate"
    }

    /// Handle system-level $translate (POST /$translate).
    async fn handle_system(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        let translate_params = Self::extract_params(params)?;
        let (code, source_system) = Self::resolve_code_system(&translate_params)?;

        self.translate(
            state,
            &code,
            &source_system,
            translate_params
                .target_system
                .as_deref()
                .or(translate_params.target.as_deref()),
            translate_params.concept_map_url.as_deref(),
            None,
            translate_params.reverse,
        )
        .await
        .map(|r| r.to_parameters())
    }

    /// Handle type-level $translate (GET/POST /ConceptMap/$translate).
    async fn handle_type(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if resource_type != "ConceptMap" {
            return Err(OperationError::NotSupported(format!(
                "$translate is only supported on ConceptMap, not {}",
                resource_type
            )));
        }

        let translate_params = Self::extract_params(params)?;
        let (code, source_system) = Self::resolve_code_system(&translate_params)?;

        self.translate(
            state,
            &code,
            &source_system,
            translate_params
                .target_system
                .as_deref()
                .or(translate_params.target.as_deref()),
            translate_params.concept_map_url.as_deref(),
            None,
            translate_params.reverse,
        )
        .await
        .map(|r| r.to_parameters())
    }

    /// Handle instance-level $translate (GET/POST /ConceptMap/{id}/$translate).
    async fn handle_instance(
        &self,
        state: &AppState,
        _context: &crate::operations::OperationContext,
        resource_type: &str,
        id: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if resource_type != "ConceptMap" {
            return Err(OperationError::NotSupported(format!(
                "$translate is only supported on ConceptMap, not {}",
                resource_type
            )));
        }

        let translate_params = Self::extract_params(params)?;
        let (code, source_system) = Self::resolve_code_system(&translate_params)?;

        self.translate(
            state,
            &code,
            &source_system,
            translate_params
                .target_system
                .as_deref()
                .or(translate_params.target.as_deref()),
            None,
            Some(id),
            translate_params.reverse,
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
            "code": "M",
            "system": "http://hl7.org/fhir/v3/AdministrativeGender",
            "target": "http://hl7.org/fhir/administrative-gender"
        });

        let translate_params = TranslateOperation::extract_params(&params).unwrap();
        assert_eq!(translate_params.code, Some("M".to_string()));
        assert_eq!(
            translate_params.system,
            Some("http://hl7.org/fhir/v3/AdministrativeGender".to_string())
        );
        assert_eq!(
            translate_params.target,
            Some("http://hl7.org/fhir/administrative-gender".to_string())
        );
    }

    #[test]
    fn test_extract_params_from_parameters() {
        let params = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "F"},
                {"name": "system", "valueUri": "http://example.org/gender"},
                {"name": "target", "valueUri": "http://example.org/gender2"}
            ]
        });

        let translate_params = TranslateOperation::extract_params(&params).unwrap();
        assert_eq!(translate_params.code, Some("F".to_string()));
        assert_eq!(
            translate_params.system,
            Some("http://example.org/gender".to_string())
        );
        assert_eq!(
            translate_params.target,
            Some("http://example.org/gender2".to_string())
        );
    }

    #[test]
    fn test_resolve_code_system() {
        let params = TranslateParams {
            code: Some("M".to_string()),
            system: Some("http://example.org".to_string()),
            ..Default::default()
        };

        let (code, system) = TranslateOperation::resolve_code_system(&params).unwrap();
        assert_eq!(code, "M");
        assert_eq!(system, "http://example.org");
    }

    #[test]
    fn test_resolve_code_system_from_coding() {
        let params = TranslateParams {
            coding: Some(json!({
                "system": "http://example.org",
                "code": "F"
            })),
            ..Default::default()
        };

        let (code, system) = TranslateOperation::resolve_code_system(&params).unwrap();
        assert_eq!(code, "F");
        assert_eq!(system, "http://example.org");
    }
}
