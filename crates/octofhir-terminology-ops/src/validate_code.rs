use crate::find_concept_in_hierarchy;
use serde::Serialize;
use serde_json::{Value, json};

/// Result of code validation.
#[derive(Debug, Clone, Serialize)]
pub struct ValidateCodeResult {
    /// Whether the code is valid
    pub result: bool,
    /// Optional message explaining the result
    pub message: Option<String>,
    /// Display text for the code (if found)
    pub display: Option<String>,
}

impl ValidateCodeResult {
    /// Create a valid result
    pub fn valid(display: Option<String>) -> Self {
        Self {
            result: true,
            message: None,
            display,
        }
    }

    /// Create an invalid result with a message
    pub fn invalid(message: String) -> Self {
        Self {
            result: false,
            message: Some(message),
            display: None,
        }
    }

    /// Convert to FHIR Parameters resource
    pub fn to_parameters(&self) -> Value {
        let mut params = vec![json!({
            "name": "result",
            "valueBoolean": self.result
        })];

        if let Some(ref msg) = self.message {
            params.push(json!({
                "name": "message",
                "valueString": msg
            }));
        }

        if let Some(ref display) = self.display {
            params.push(json!({
                "name": "display",
                "valueString": display
            }));
        }

        json!({
            "resourceType": "Parameters",
            "parameter": params
        })
    }
}

/// Validate against the concepts in an already resolved CodeSystem.
pub fn validate_code_system(
    code_system: &Value,
    code: &str,
    display: Option<&str>,
    abstract_allowed: bool,
) -> ValidateCodeResult {
    // Search for the code in the CodeSystem's concepts
    let concepts = code_system
        .get("concept")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // Recursively search for the code
    if let Some(found) = find_concept_in_hierarchy(&concepts, code) {
        let concept_display = found.get("display").and_then(|v| v.as_str());

        // Check if the code is abstract
        if !abstract_allowed && is_abstract_concept(found) {
            return ValidateCodeResult {
                result: false,
                message: Some(format!(
                    "Code '{}' is abstract and cannot be used for data entry. Set 'abstractAllowed=true' to allow abstract codes.",
                    code
                )),
                display: concept_display.map(String::from),
            };
        }

        // If display was provided, validate it matches
        if let Some(expected_display) = display
            && let Some(actual_display) = concept_display
            && actual_display != expected_display
        {
            return ValidateCodeResult {
                result: true, // Code is valid, but display doesn't match
                message: Some(format!(
                    "Code '{}' is valid, but display '{}' does not match expected '{}'",
                    code, actual_display, expected_display
                )),
                display: Some(actual_display.to_string()),
            };
        }

        ValidateCodeResult::valid(concept_display.map(String::from))
    } else {
        let cs_name = code_system
            .get("name")
            .or_else(|| code_system.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        ValidateCodeResult::invalid(format!(
            "Code '{}' not found in CodeSystem '{}'",
            code, cs_name
        ))
    }
}

/// Validate code against an existing expansion.
pub fn validate_in_expansion(
    expansion: &Value,
    code: &str,
    system: Option<&str>,
    display: Option<&str>,
    abstract_allowed: bool,
) -> ValidateCodeResult {
    let contains = expansion
        .get("contains")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for entry in &contains {
        let entry_code = entry.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let entry_system = entry.get("system").and_then(|v| v.as_str());
        let entry_display = entry.get("display").and_then(|v| v.as_str());

        if entry_code == code {
            // Check system if provided
            if let Some(expected_system) = system
                && entry_system != Some(expected_system)
            {
                continue; // System doesn't match, keep looking
            }

            // Check if abstract (in expansion, abstract is a boolean property)
            let is_abstract = entry
                .get("abstract")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !abstract_allowed && is_abstract {
                return ValidateCodeResult {
                    result: false,
                    message: Some(format!(
                        "Code '{}' is abstract and cannot be used for data entry. Set 'abstractAllowed=true' to allow abstract codes.",
                        code
                    )),
                    display: entry_display.map(String::from),
                };
            }

            // Found matching code (and system if provided)
            if let Some(expected_display) = display
                && let Some(actual_display) = entry_display
                && actual_display != expected_display
            {
                return ValidateCodeResult {
                    result: true,
                    message: Some(format!(
                        "Code is valid, but display '{}' does not match expected '{}'",
                        actual_display, expected_display
                    )),
                    display: Some(actual_display.to_string()),
                };
            }

            return ValidateCodeResult::valid(entry_display.map(String::from));
        }
    }

    ValidateCodeResult::invalid(format!("Code '{}' not found in ValueSet expansion", code))
}

/// Infer the system from a ValueSet when only one system is included.
pub fn infer_system_from_valueset(value_set: &Value) -> Option<String> {
    let mut systems: Vec<String> = Vec::new();

    // Check expansion first
    if let Some(expansion) = value_set.get("expansion")
        && let Some(contains) = expansion.get("contains").and_then(|v| v.as_array())
    {
        for entry in contains {
            if let Some(system) = entry.get("system").and_then(|v| v.as_str())
                && !systems.contains(&system.to_string())
            {
                systems.push(system.to_string());
            }
        }
    }

    // Check compose if no expansion
    if systems.is_empty()
        && let Some(compose) = value_set.get("compose")
        && let Some(includes) = compose.get("include").and_then(|v| v.as_array())
    {
        for include in includes {
            if let Some(system) = include.get("system").and_then(|v| v.as_str())
                && !systems.contains(&system.to_string())
            {
                systems.push(system.to_string());
            }
        }
    }

    // Only return if there's exactly one system
    if systems.len() == 1 {
        tracing::debug!(system = %systems[0], "Inferred system from ValueSet");
        Some(systems.remove(0))
    } else {
        tracing::debug!(
            system_count = systems.len(),
            "Cannot infer system: ValueSet contains {} systems",
            systems.len()
        );
        None
    }
}

/// Check if a concept is abstract (cannot be selected for data entry).
pub fn is_abstract_concept(concept: &Value) -> bool {
    // Check 'abstract' property on the concept
    if let Some(is_abstract) = concept.get("abstract").and_then(|v| v.as_bool()) {
        return is_abstract;
    }

    // Check 'property' array for 'abstract' or 'notSelectable'
    if let Some(properties) = concept.get("property").and_then(|v| v.as_array()) {
        for prop in properties {
            let code = prop.get("code").and_then(|v| v.as_str()).unwrap_or("");
            let value = prop
                .get("valueBoolean")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if (code == "notSelectable" || code == "abstract") && value {
                return true;
            }
        }
    }

    false
}

/// Extract code/system/display from a Coding value.
pub fn extract_from_coding(coding: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let code = coding
        .get("code")
        .and_then(|v| v.as_str())
        .map(String::from);
    let system = coding
        .get("system")
        .and_then(|v| v.as_str())
        .map(String::from);
    let display = coding
        .get("display")
        .and_then(|v| v.as_str())
        .map(String::from);
    (code, system, display)
}

/// Extract code/system/display from a CodeableConcept value.
/// Returns the first coding that has a code.
pub fn extract_from_codeable_concept(
    cc: &Value,
) -> (Option<String>, Option<String>, Option<String>) {
    if let Some(codings) = cc.get("coding").and_then(|v| v.as_array()) {
        for coding in codings {
            let (code, system, display) = extract_from_coding(coding);
            if code.is_some() {
                return (code, system, display);
            }
        }
    }
    (None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_concept_preserves_display_warning_and_abstract_rules() {
        let cs = json!({"name": "Local", "concept": [
            {"code": "A", "abstract": true, "concept": [{"code": "B", "display": "Beta"}]}
        ]});
        assert!(!validate_code_system(&cs, "A", None, false).result);
        assert!(validate_code_system(&cs, "A", None, true).result);
        let found = validate_code_system(&cs, "B", Some("Other"), false);
        assert!(found.result);
        assert_eq!(found.display.as_deref(), Some("Beta"));
        assert!(found.message.as_deref().unwrap().contains("does not match"));
        let missing = validate_code_system(&cs, "C", None, false);
        assert!(!missing.result);
        assert_eq!(
            missing.message.as_deref(),
            Some("Code 'C' not found in CodeSystem 'Local'")
        );
    }

    #[test]
    fn expansion_selects_requested_system_before_checking_abstract_flag() {
        let expansion = json!({"contains": [
            {"system":"urn:first", "code":"A"},
            {"system":"urn:second", "code":"A", "abstract":true, "display":"Second"}
        ]});
        let check =
            |system: &str, allow| validate_in_expansion(&expansion, "A", Some(system), None, allow);
        assert!(check("urn:first", false).result);
        assert!(!check("urn:second", false).result);
        assert_eq!(check("urn:second", true).display.as_deref(), Some("Second"));
        assert!(!check("urn:unknown", true).result);
    }

    #[test]
    fn test_validate_code_result_to_parameters() {
        let result = ValidateCodeResult {
            result: true,
            message: None,
            display: Some("Test Display".to_string()),
        };

        let params = result.to_parameters();
        assert_eq!(params["resourceType"], "Parameters");

        let parameters = params["parameter"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| { p["name"] == "result" && p["valueBoolean"] == true })
        );
        assert!(
            parameters
                .iter()
                .any(|p| { p["name"] == "display" && p["valueString"] == "Test Display" })
        );
    }

    #[test]
    fn test_extract_from_coding() {
        let coding = json!({
            "system": "http://example.org",
            "code": "ABC",
            "display": "ABC Display"
        });

        let (code, system, display) = extract_from_coding(&coding);
        assert_eq!(code, Some("ABC".to_string()));
        assert_eq!(system, Some("http://example.org".to_string()));
        assert_eq!(display, Some("ABC Display".to_string()));
    }

    #[test]
    fn test_extract_from_codeable_concept() {
        let cc = json!({
            "coding": [
                {
                    "system": "http://example.org",
                    "code": "XYZ",
                    "display": "XYZ Display"
                }
            ],
            "text": "XYZ Text"
        });

        let (code, system, display) = extract_from_codeable_concept(&cc);
        assert_eq!(code, Some("XYZ".to_string()));
        assert_eq!(system, Some("http://example.org".to_string()));
        assert_eq!(display, Some("XYZ Display".to_string()));
    }

    #[test]
    fn test_find_concept_in_hierarchy() {
        let concepts: Vec<Value> = vec![
            json!({
                "code": "A",
                "display": "Code A",
                "concept": [
                    {
                        "code": "A1",
                        "display": "Code A1"
                    },
                    {
                        "code": "A2",
                        "display": "Code A2"
                    }
                ]
            }),
            json!({
                "code": "B",
                "display": "Code B"
            }),
        ];

        // Find top-level code
        let found = find_concept_in_hierarchy(&concepts, "A");
        assert!(found.is_some());
        assert_eq!(found.unwrap()["display"], "Code A");

        // Find nested code
        let found = find_concept_in_hierarchy(&concepts, "A1");
        assert!(found.is_some());
        assert_eq!(found.unwrap()["display"], "Code A1");

        // Not found
        let found = find_concept_in_hierarchy(&concepts, "Z");
        assert!(found.is_none());
    }

    #[test]
    fn test_infer_system_from_valueset_single_system() {
        // ValueSet with single system in compose
        let valueset = json!({
            "resourceType": "ValueSet",
            "compose": {
                "include": [{
                    "system": "http://example.org/codes"
                }]
            }
        });

        let system = infer_system_from_valueset(&valueset);
        assert_eq!(system, Some("http://example.org/codes".to_string()));
    }

    #[test]
    fn test_infer_system_from_valueset_multiple_systems() {
        // ValueSet with multiple systems - cannot infer
        let valueset = json!({
            "resourceType": "ValueSet",
            "compose": {
                "include": [
                    {"system": "http://example.org/codes1"},
                    {"system": "http://example.org/codes2"}
                ]
            }
        });

        let system = infer_system_from_valueset(&valueset);
        assert!(system.is_none());
    }

    #[test]
    fn test_infer_system_from_valueset_expansion() {
        // ValueSet with expansion
        let valueset = json!({
            "resourceType": "ValueSet",
            "expansion": {
                "contains": [
                    {"system": "http://example.org/codes", "code": "A"},
                    {"system": "http://example.org/codes", "code": "B"}
                ]
            }
        });

        let system = infer_system_from_valueset(&valueset);
        assert_eq!(system, Some("http://example.org/codes".to_string()));
    }

    #[test]
    fn test_is_abstract_concept_boolean_property() {
        // Abstract concept with boolean property
        let concept = json!({
            "code": "A",
            "display": "Abstract Code A",
            "abstract": true
        });

        assert!(is_abstract_concept(&concept));

        // Non-abstract concept
        let concept = json!({
            "code": "B",
            "display": "Concrete Code B",
            "abstract": false
        });

        assert!(!is_abstract_concept(&concept));
    }

    #[test]
    fn test_is_abstract_concept_property_array() {
        // Abstract concept with property array
        let concept = json!({
            "code": "A",
            "display": "Abstract Code A",
            "property": [{
                "code": "notSelectable",
                "valueBoolean": true
            }]
        });

        assert!(is_abstract_concept(&concept));

        // Non-abstract with property array
        let concept = json!({
            "code": "B",
            "display": "Concrete Code B",
            "property": [{
                "code": "notSelectable",
                "valueBoolean": false
            }]
        });

        assert!(!is_abstract_concept(&concept));
    }
}
