//! Local terminology operations over resolved FHIR resources.
//! The caller owns package resolution, authorization and remote delegation.

pub mod closure;
pub mod expand;
pub mod lookup;
pub mod parameters;
pub mod subsumes;
pub mod translate;
pub mod validate_code;

use serde_json::Value;

const MAX_RECURSION_DEPTH: usize = 100;

/// Find a concept in a hierarchical concept list with depth limiting.
pub fn find_concept_in_hierarchy<'a>(concepts: &'a [Value], code: &str) -> Option<&'a Value> {
    find_concept_in_hierarchy_with_depth(concepts, code, 0)
}

/// Internal recursive search with depth tracking.
fn find_concept_in_hierarchy_with_depth<'a>(
    concepts: &'a [Value],
    code: &str,
    depth: usize,
) -> Option<&'a Value> {
    // Guard against excessive recursion depth
    if depth > MAX_RECURSION_DEPTH {
        tracing::warn!(
            depth = depth,
            code = %code,
            "Maximum recursion depth exceeded in concept hierarchy search"
        );
        return None;
    }

    for concept in concepts {
        let concept_code = concept.get("code").and_then(|v| v.as_str()).unwrap_or("");

        if concept_code == code {
            return Some(concept);
        }

        // Check nested concepts
        if let Some(children) = concept.get("concept").and_then(|v| v.as_array())
            && let Some(found) = find_concept_in_hierarchy_with_depth(children, code, depth + 1)
        {
            return Some(found);
        }
    }
    None
}
