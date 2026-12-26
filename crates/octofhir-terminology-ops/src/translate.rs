use serde_json::{Value, json};

/// A translation match from the ConceptMap.
#[derive(Debug, Clone)]
pub struct TranslationMatch {
    /// The equivalence of this mapping
    pub equivalence: String,
    /// The target concept
    pub concept: TranslatedConcept,
    /// The ConceptMap that provided this translation
    pub source: Option<String>,
    /// Additional properties of the mapping
    pub product: Vec<TranslationProduct>,
}

/// A translated concept.
#[derive(Debug, Clone)]
pub struct TranslatedConcept {
    pub system: Option<String>,
    pub code: Option<String>,
    pub display: Option<String>,
}

/// Additional product of a translation.
#[derive(Debug, Clone)]
pub struct TranslationProduct {
    pub property: String,
    pub system: Option<String>,
    pub code: Option<String>,
    pub display: Option<String>,
}

/// Result of a translation operation.
#[derive(Debug)]
pub struct TranslateResult {
    /// Whether translation was successful
    pub result: bool,
    /// Translation matches
    pub matches: Vec<TranslationMatch>,
    /// Optional message
    pub message: Option<String>,
}

impl TranslateResult {
    /// Create a successful result with matches.
    pub fn success(matches: Vec<TranslationMatch>) -> Self {
        Self {
            result: !matches.is_empty(),
            matches,
            message: None,
        }
    }

    /// Create a failed result with message.
    pub fn failure(message: String) -> Self {
        Self {
            result: false,
            matches: Vec::new(),
            message: Some(message),
        }
    }

    /// Convert to FHIR Parameters resource.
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

        for m in &self.matches {
            let mut match_parts = Vec::new();

            // Equivalence
            match_parts.push(json!({
                "name": "equivalence",
                "valueCode": m.equivalence
            }));

            // Concept (as Coding)
            let mut coding = json!({});
            if let Some(ref system) = m.concept.system {
                coding["system"] = json!(system);
            }
            if let Some(ref code) = m.concept.code {
                coding["code"] = json!(code);
            }
            if let Some(ref display) = m.concept.display {
                coding["display"] = json!(display);
            }
            match_parts.push(json!({
                "name": "concept",
                "valueCoding": coding
            }));

            // Source (ConceptMap URL)
            if let Some(ref source) = m.source {
                match_parts.push(json!({
                    "name": "source",
                    "valueUri": source
                }));
            }

            // Products
            for product in &m.product {
                let mut product_parts = vec![json!({
                    "name": "property",
                    "valueUri": product.property
                })];

                let mut prod_coding = json!({});
                if let Some(ref system) = product.system {
                    prod_coding["system"] = json!(system);
                }
                if let Some(ref code) = product.code {
                    prod_coding["code"] = json!(code);
                }
                if let Some(ref display) = product.display {
                    prod_coding["display"] = json!(display);
                }
                product_parts.push(json!({
                    "name": "concept",
                    "valueCoding": prod_coding
                }));

                match_parts.push(json!({
                    "name": "product",
                    "part": product_parts
                }));
            }

            params.push(json!({
                "name": "match",
                "part": match_parts
            }));
        }

        json!({
            "resourceType": "Parameters",
            "parameter": params
        })
    }
}

/// Check if a ConceptMap can translate from the given source system.
pub fn concept_map_matches_source(concept_map: &Value, source_system: &str) -> bool {
    // Check sourceUri/sourceCanonical
    if let Some(source) = concept_map
        .get("sourceUri")
        .or(concept_map.get("sourceCanonical"))
        && source.as_str() == Some(source_system)
    {
        return true;
    }

    // Check group[].source
    if let Some(groups) = concept_map.get("group").and_then(|v| v.as_array()) {
        for group in groups {
            if group.get("source").and_then(|v| v.as_str()) == Some(source_system) {
                return true;
            }
        }
    }

    false
}

/// Check if a ConceptMap can translate to the given target system.
pub fn concept_map_matches_target(concept_map: &Value, target_system: &str) -> bool {
    // Check targetUri/targetCanonical
    if let Some(target) = concept_map
        .get("targetUri")
        .or(concept_map.get("targetCanonical"))
        && target.as_str() == Some(target_system)
    {
        return true;
    }

    // Check group[].target
    if let Some(groups) = concept_map.get("group").and_then(|v| v.as_array()) {
        for group in groups {
            if group.get("target").and_then(|v| v.as_str()) == Some(target_system) {
                return true;
            }
        }
    }

    false
}

/// Find mappings for a code in a ConceptMap.
pub fn find_mappings(
    concept_map: &Value,
    code: &str,
    source_system: &str,
    reverse: bool,
) -> Vec<TranslationMatch> {
    let mut matches = Vec::new();
    let cm_url = concept_map
        .get("url")
        .and_then(|v| v.as_str())
        .map(String::from);

    if let Some(groups) = concept_map.get("group").and_then(|v| v.as_array()) {
        for group in groups {
            let group_source = group.get("source").and_then(|v| v.as_str());
            let group_target = group.get("target").and_then(|v| v.as_str());

            // For normal translation, match on source; for reverse, match on target
            let matches_group = if reverse {
                group_target == Some(source_system)
            } else {
                group_source == Some(source_system)
            };

            if !matches_group {
                continue;
            }

            if let Some(elements) = group.get("element").and_then(|v| v.as_array()) {
                for element in elements {
                    let element_code = element.get("code").and_then(|v| v.as_str());

                    // For normal translation, check element code; for reverse, check target codes
                    if reverse {
                        // In reverse, we look for elements whose target matches our code
                        if let Some(targets) = element.get("target").and_then(|v| v.as_array()) {
                            for target in targets {
                                if target.get("code").and_then(|v| v.as_str()) == Some(code) {
                                    // Found reverse match - the source element is our target
                                    let equivalence = reverse_equivalence(
                                        target
                                            .get("equivalence")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("equivalent"),
                                    );

                                    matches.push(TranslationMatch {
                                        equivalence,
                                        concept: TranslatedConcept {
                                            system: group_source.map(String::from),
                                            code: element_code.map(String::from),
                                            display: element
                                                .get("display")
                                                .and_then(|v| v.as_str())
                                                .map(String::from),
                                        },
                                        source: cm_url.clone(),
                                        product: Vec::new(),
                                    });
                                }
                            }
                        }
                    } else if element_code == Some(code) {
                        // Normal translation - element code matches, extract targets
                        if let Some(targets) = element.get("target").and_then(|v| v.as_array()) {
                            for target in targets {
                                let equivalence = target
                                    .get("equivalence")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("equivalent")
                                    .to_string();

                                let mut products = Vec::new();
                                if let Some(prods) =
                                    target.get("product").and_then(|v| v.as_array())
                                {
                                    for prod in prods {
                                        products.push(TranslationProduct {
                                            property: prod
                                                .get("property")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                            system: prod
                                                .get("system")
                                                .and_then(|v| v.as_str())
                                                .map(String::from),
                                            code: prod
                                                .get("code")
                                                .and_then(|v| v.as_str())
                                                .map(String::from),
                                            display: prod
                                                .get("display")
                                                .and_then(|v| v.as_str())
                                                .map(String::from),
                                        });
                                    }
                                }

                                matches.push(TranslationMatch {
                                    equivalence,
                                    concept: TranslatedConcept {
                                        system: group_target.map(String::from),
                                        code: target
                                            .get("code")
                                            .and_then(|v| v.as_str())
                                            .map(String::from),
                                        display: target
                                            .get("display")
                                            .and_then(|v| v.as_str())
                                            .map(String::from),
                                    },
                                    source: cm_url.clone(),
                                    product: products,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    matches
}

/// Reverse an equivalence relationship.
fn reverse_equivalence(equivalence: &str) -> String {
    match equivalence {
        "wider" => "narrower".to_string(),
        "narrower" => "wider".to_string(),
        "specializes" => "subsumes".to_string(),
        "subsumes" => "specializes".to_string(),
        _ => equivalence.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translate_result_to_parameters_success() {
        let result = TranslateResult::success(vec![TranslationMatch {
            equivalence: "equivalent".to_string(),
            concept: TranslatedConcept {
                system: Some("http://example.org/target".to_string()),
                code: Some("male".to_string()),
                display: Some("Male".to_string()),
            },
            source: Some("http://example.org/ConceptMap/gender".to_string()),
            product: Vec::new(),
        }]);

        let params = result.to_parameters();
        assert_eq!(params["resourceType"], "Parameters");

        let parameters = params["parameter"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| p["name"] == "result" && p["valueBoolean"] == true)
        );
        assert!(parameters.iter().any(|p| p["name"] == "match"));
    }

    #[test]
    fn test_translate_result_to_parameters_failure() {
        let result = TranslateResult::failure("No mapping found".to_string());

        let params = result.to_parameters();
        assert_eq!(params["resourceType"], "Parameters");

        let parameters = params["parameter"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| p["name"] == "result" && p["valueBoolean"] == false)
        );
        assert!(parameters.iter().any(|p| p["name"] == "message"));
    }

    #[test]
    fn test_find_mappings() {
        let concept_map = json!({
            "resourceType": "ConceptMap",
            "url": "http://example.org/ConceptMap/gender",
            "group": [{
                "source": "http://hl7.org/fhir/v3/AdministrativeGender",
                "target": "http://hl7.org/fhir/administrative-gender",
                "element": [
                    {
                        "code": "M",
                        "display": "Male (V3)",
                        "target": [{
                            "code": "male",
                            "display": "Male",
                            "equivalence": "equivalent"
                        }]
                    },
                    {
                        "code": "F",
                        "display": "Female (V3)",
                        "target": [{
                            "code": "female",
                            "display": "Female",
                            "equivalence": "equivalent"
                        }]
                    }
                ]
            }]
        });

        let matches = find_mappings(
            &concept_map,
            "M",
            "http://hl7.org/fhir/v3/AdministrativeGender",
            false,
        );

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].concept.code, Some("male".to_string()));
        assert_eq!(matches[0].equivalence, "equivalent");
    }

    #[test]
    fn test_reverse_equivalence() {
        assert_eq!(reverse_equivalence("wider"), "narrower");
        assert_eq!(reverse_equivalence("narrower"), "wider");
        assert_eq!(reverse_equivalence("equivalent"), "equivalent");
    }
}
