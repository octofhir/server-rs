use serde_json::{Value, json};

/// A designation (translation/synonym) for a concept.
#[derive(Debug, Clone)]
pub struct Designation {
    pub language: Option<String>,
    pub use_coding: Option<Value>,
    pub value: String,
}

impl Designation {
    fn to_parameters_part(&self) -> Value {
        let mut parts = vec![json!({
            "name": "value",
            "valueString": self.value
        })];

        if let Some(ref lang) = self.language {
            parts.push(json!({
                "name": "language",
                "valueCode": lang
            }));
        }

        if let Some(ref use_coding) = self.use_coding {
            parts.push(json!({
                "name": "use",
                "valueCoding": use_coding
            }));
        }

        json!({
            "name": "designation",
            "part": parts
        })
    }
}

/// A property of a concept.
#[derive(Debug, Clone)]
pub struct ConceptProperty {
    pub code: String,
    pub value: PropertyValue,
    pub description: Option<String>,
}

/// Property value types.
#[derive(Debug, Clone)]
pub enum PropertyValue {
    Code(String),
    Coding(Value),
    String(String),
    Integer(i64),
    Boolean(bool),
    DateTime(String),
    Decimal(f64),
}

impl ConceptProperty {
    fn to_parameters_part(&self) -> Value {
        let mut parts = vec![json!({
            "name": "code",
            "valueCode": self.code
        })];

        // Add the value with appropriate type
        match &self.value {
            PropertyValue::Code(v) => parts.push(json!({
                "name": "value",
                "valueCode": v
            })),
            PropertyValue::Coding(v) => parts.push(json!({
                "name": "value",
                "valueCoding": v
            })),
            PropertyValue::String(v) => parts.push(json!({
                "name": "value",
                "valueString": v
            })),
            PropertyValue::Integer(v) => parts.push(json!({
                "name": "value",
                "valueInteger": v
            })),
            PropertyValue::Boolean(v) => parts.push(json!({
                "name": "value",
                "valueBoolean": v
            })),
            PropertyValue::DateTime(v) => parts.push(json!({
                "name": "value",
                "valueDateTime": v
            })),
            PropertyValue::Decimal(v) => parts.push(json!({
                "name": "value",
                "valueDecimal": v
            })),
        }

        if let Some(ref desc) = self.description {
            parts.push(json!({
                "name": "description",
                "valueString": desc
            }));
        }

        json!({
            "name": "property",
            "part": parts
        })
    }
}

/// Result of a code lookup.
#[derive(Debug)]
pub struct LookupResult {
    /// Name of the code system
    pub name: String,
    /// Version of the code system
    pub version: Option<String>,
    /// Display text for the code
    pub display: Option<String>,
    /// Definition of the code
    pub definition: Option<String>,
    /// Designations (translations, synonyms)
    pub designations: Vec<Designation>,
    /// Properties of the concept
    pub properties: Vec<ConceptProperty>,
}

impl LookupResult {
    /// Convert to FHIR Parameters resource.
    pub fn to_parameters(&self) -> Value {
        let mut params = vec![json!({
            "name": "name",
            "valueString": self.name
        })];

        if let Some(ref version) = self.version {
            params.push(json!({
                "name": "version",
                "valueString": version
            }));
        }

        if let Some(ref display) = self.display {
            params.push(json!({
                "name": "display",
                "valueString": display
            }));
        }

        if let Some(ref definition) = self.definition {
            params.push(json!({
                "name": "definition",
                "valueString": definition
            }));
        }

        // Add designations
        for designation in &self.designations {
            params.push(designation.to_parameters_part());
        }

        // Add properties
        for property in &self.properties {
            params.push(property.to_parameters_part());
        }

        json!({
            "resourceType": "Parameters",
            "parameter": params
        })
    }
}

/// Build lookup result from CodeSystem and found concept.
pub fn build_result(
    code_system: &Value,
    concept: &Value,
    requested_properties: &[String],
) -> LookupResult {
    let name = code_system
        .get("name")
        .or_else(|| code_system.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();

    let version = code_system
        .get("version")
        .and_then(|v| v.as_str())
        .map(String::from);

    let display = concept
        .get("display")
        .and_then(|v| v.as_str())
        .map(String::from);

    let definition = concept
        .get("definition")
        .and_then(|v| v.as_str())
        .map(String::from);

    // Extract designations
    let designations = extract_designations(concept);

    // Extract properties
    let properties = extract_properties(concept, code_system, requested_properties);

    LookupResult {
        name,
        version,
        display,
        definition,
        designations,
        properties,
    }
}

/// Extract designations from a concept.
fn extract_designations(concept: &Value) -> Vec<Designation> {
    let mut designations = Vec::new();

    if let Some(desigs) = concept.get("designation").and_then(|v| v.as_array()) {
        for desig in desigs {
            let language = desig
                .get("language")
                .and_then(|v| v.as_str())
                .map(String::from);
            let use_coding = desig.get("use").cloned();
            let value = desig
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if !value.is_empty() {
                designations.push(Designation {
                    language,
                    use_coding,
                    value,
                });
            }
        }
    }

    designations
}

/// Extract properties from a concept.
fn extract_properties(
    concept: &Value,
    code_system: &Value,
    requested_properties: &[String],
) -> Vec<ConceptProperty> {
    let mut properties = Vec::new();

    if let Some(props) = concept.get("property").and_then(|v| v.as_array()) {
        for prop in props {
            let code = prop
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Skip if not in requested properties (unless all are requested)
            if !requested_properties.is_empty() && !requested_properties.contains(&code) {
                continue;
            }

            // Determine value type and extract
            let value = if let Some(v) = prop.get("valueCode").and_then(|v| v.as_str()) {
                PropertyValue::Code(v.to_string())
            } else if let Some(v) = prop.get("valueCoding") {
                PropertyValue::Coding(v.clone())
            } else if let Some(v) = prop.get("valueString").and_then(|v| v.as_str()) {
                PropertyValue::String(v.to_string())
            } else if let Some(v) = prop.get("valueInteger").and_then(|v| v.as_i64()) {
                PropertyValue::Integer(v)
            } else if let Some(v) = prop.get("valueBoolean").and_then(|v| v.as_bool()) {
                PropertyValue::Boolean(v)
            } else if let Some(v) = prop.get("valueDateTime").and_then(|v| v.as_str()) {
                PropertyValue::DateTime(v.to_string())
            } else if let Some(v) = prop.get("valueDecimal").and_then(|v| v.as_f64()) {
                PropertyValue::Decimal(v)
            } else {
                // Try generic value field
                if let Some(v) = prop.get("value").and_then(|v| v.as_str()) {
                    PropertyValue::String(v.to_string())
                } else {
                    continue; // No recognizable value
                }
            };

            // Look up property description from CodeSystem
            let description = get_property_description(code_system, &code);

            properties.push(ConceptProperty {
                code,
                value,
                description,
            });
        }
    }

    properties
}

/// Get property description from CodeSystem definition.
fn get_property_description(code_system: &Value, property_code: &str) -> Option<String> {
    if let Some(props) = code_system.get("property").and_then(|v| v.as_array()) {
        for prop in props {
            if prop.get("code").and_then(|v| v.as_str()) == Some(property_code) {
                return prop
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(String::from);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_filters_requested_properties_and_attaches_their_descriptions() {
        let cs = json!({"title":"Local", "property":[{"code":"level","description":"Tree level"}]});
        let concept = json!({"display":"Beta","property":[
            {"code":"active","valueBoolean":true}, {"code":"level","valueInteger":2}
        ]});
        let lookup = build_result(&cs, &concept, &["level".into()]);
        assert_eq!(lookup.name, "Local");
        assert_eq!(lookup.properties.len(), 1);
        assert_eq!(
            lookup.properties[0].description.as_deref(),
            Some("Tree level")
        );
        assert!(matches!(
            lookup.properties[0].value,
            PropertyValue::Integer(2)
        ));
    }

    #[test]
    fn test_lookup_result_to_parameters() {
        let result = LookupResult {
            name: "Test CodeSystem".to_string(),
            version: Some("1.0".to_string()),
            display: Some("Test Display".to_string()),
            definition: Some("Test Definition".to_string()),
            designations: vec![Designation {
                language: Some("en".to_string()),
                use_coding: None,
                value: "English Display".to_string(),
            }],
            properties: vec![ConceptProperty {
                code: "status".to_string(),
                value: PropertyValue::Code("active".to_string()),
                description: Some("Status of the concept".to_string()),
            }],
        };

        let params = result.to_parameters();
        assert_eq!(params["resourceType"], "Parameters");

        let parameters = params["parameter"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| p["name"] == "name" && p["valueString"] == "Test CodeSystem")
        );
        assert!(
            parameters
                .iter()
                .any(|p| p["name"] == "display" && p["valueString"] == "Test Display")
        );
        assert!(parameters.iter().any(|p| p["name"] == "designation"));
        assert!(parameters.iter().any(|p| p["name"] == "property"));
    }
}
