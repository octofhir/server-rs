use crate::MAX_RECURSION_DEPTH;
use serde_json::{Value, json};

/// The outcome of a subsumption test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsumptionOutcome {
    /// The codes are equivalent (same code)
    Equivalent,
    /// Code A subsumes code B (A is an ancestor of B)
    Subsumes,
    /// Code A is subsumed by code B (B is an ancestor of A)
    SubsumedBy,
    /// Neither code subsumes the other
    NotSubsumed,
}

impl SubsumptionOutcome {
    /// Convert to FHIR outcome code string.
    pub fn as_code(&self) -> &'static str {
        match self {
            SubsumptionOutcome::Equivalent => "equivalent",
            SubsumptionOutcome::Subsumes => "subsumes",
            SubsumptionOutcome::SubsumedBy => "subsumed-by",
            SubsumptionOutcome::NotSubsumed => "not-subsumed",
        }
    }

    /// Convert to FHIR Parameters resource.
    pub fn to_parameters(self) -> Value {
        json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "outcome",
                "valueCode": self.as_code()
            }]
        })
    }
}

/// Check local subsumption by traversing the concept hierarchy.
pub fn check_local_subsumption(
    concepts: &[Value],
    code_a: &str,
    code_b: &str,
) -> SubsumptionOutcome {
    if code_a == code_b {
        return SubsumptionOutcome::Equivalent;
    }

    // Check if A is an ancestor of B (A subsumes B)
    if is_ancestor_of(concepts, code_a, code_b, 0) {
        return SubsumptionOutcome::Subsumes;
    }

    // Check if B is an ancestor of A (A is subsumed by B)
    if is_ancestor_of(concepts, code_b, code_a, 0) {
        return SubsumptionOutcome::SubsumedBy;
    }

    SubsumptionOutcome::NotSubsumed
}

/// Check if ancestor_code is an ancestor of descendant_code in the hierarchy.
fn is_ancestor_of(
    concepts: &[Value],
    ancestor_code: &str,
    descendant_code: &str,
    depth: usize,
) -> bool {
    if depth > MAX_RECURSION_DEPTH {
        tracing::warn!(
            depth = depth,
            ancestor = %ancestor_code,
            descendant = %descendant_code,
            "Maximum recursion depth exceeded in subsumption check"
        );
        return false;
    }

    for concept in concepts {
        let code = concept.get("code").and_then(|v| v.as_str()).unwrap_or("");

        if code == ancestor_code {
            // Found the potential ancestor, check if descendant is in its subtree
            return contains_code_in_subtree(concept, descendant_code, depth + 1);
        }

        // Check children
        if let Some(children) = concept.get("concept").and_then(|v| v.as_array())
            && is_ancestor_of(children, ancestor_code, descendant_code, depth + 1)
        {
            return true;
        }
    }

    false
}

/// Check if a code exists anywhere in the subtree of a concept.
fn contains_code_in_subtree(concept: &Value, target_code: &str, depth: usize) -> bool {
    if depth > MAX_RECURSION_DEPTH {
        return false;
    }

    if let Some(children) = concept.get("concept").and_then(|v| v.as_array()) {
        for child in children {
            let code = child.get("code").and_then(|v| v.as_str()).unwrap_or("");
            if code == target_code {
                return true;
            }
            if contains_code_in_subtree(child, target_code, depth + 1) {
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subsumption_outcome_to_parameters() {
        let outcome = SubsumptionOutcome::Subsumes;
        let params = outcome.to_parameters();

        assert_eq!(params["resourceType"], "Parameters");
        let parameters = params["parameter"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| { p["name"] == "outcome" && p["valueCode"] == "subsumes" })
        );
    }

    #[test]
    fn test_local_subsumption_equivalent() {
        let concepts = vec![
            json!({"code": "A", "display": "Code A"}),
            json!({"code": "B", "display": "Code B"}),
        ];

        let outcome = check_local_subsumption(&concepts, "A", "A");
        assert_eq!(outcome, SubsumptionOutcome::Equivalent);
    }

    #[test]
    fn test_local_subsumption_hierarchy() {
        let concepts = vec![
            json!({
                "code": "A",
                "display": "Code A",
                "concept": [
                    {"code": "A1", "display": "Code A1"},
                    {"code": "A2", "display": "Code A2", "concept": [
                        {"code": "A2a", "display": "Code A2a"}
                    ]}
                ]
            }),
            json!({"code": "B", "display": "Code B"}),
        ];

        // A should subsume A1 (A is parent of A1)
        let outcome = check_local_subsumption(&concepts, "A", "A1");
        assert_eq!(outcome, SubsumptionOutcome::Subsumes);

        // A1 should be subsumed by A
        let outcome = check_local_subsumption(&concepts, "A1", "A");
        assert_eq!(outcome, SubsumptionOutcome::SubsumedBy);

        // A should subsume A2a (A is grandparent of A2a)
        let outcome = check_local_subsumption(&concepts, "A", "A2a");
        assert_eq!(outcome, SubsumptionOutcome::Subsumes);

        // A and B have no relationship
        let outcome = check_local_subsumption(&concepts, "A", "B");
        assert_eq!(outcome, SubsumptionOutcome::NotSubsumed);
    }
}
