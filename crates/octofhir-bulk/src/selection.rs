//! Selection of patient block members and associated Provenance records.

use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// `Type/id` of a reference, without a base URL or version.
fn reference_target(reference: &str) -> Option<&str> {
    let unversioned = reference
        .rsplit_once("/_history/")
        .map_or(reference, |(target, _)| target);
    let mut parts = unversioned.rsplitn(3, '/');
    let id = parts.next()?;
    let resource_type = parts.next()?;
    Some(&unversioned[unversioned.len() - id.len() - resource_type.len() - 1..])
}

/// Every Patient id `value` refers to, at any depth.
fn collect_patient_references<'v>(value: &'v Value, found: &mut Vec<&'v str>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                if name == "reference"
                    && let Some(id) = field
                        .as_str()
                        .and_then(reference_target)
                        .and_then(|target| target.strip_prefix("Patient/"))
                {
                    found.push(id);
                } else {
                    collect_patient_references(field, found);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_patient_references(item, found);
            }
        }
        _ => {}
    }
}

/// The Patients of `members` whose block holds this resource.
pub fn block_owners(
    resource_type: &str,
    id: &str,
    resource: &Value,
    members: &HashSet<&str>,
) -> Vec<String> {
    if resource_type == "Patient" && members.contains(id) {
        return vec![id.to_owned()];
    }
    let mut referenced = Vec::new();
    collect_patient_references(resource, &mut referenced);
    referenced.sort_unstable();
    referenced.dedup();
    referenced
        .into_iter()
        .filter(|patient| members.contains(patient))
        .map(str::to_owned)
        .collect()
}

/// The ids of the newest Provenance of each target.
pub fn latest_provenance<'a>(
    found: &'a HashMap<String, Value>,
    targets: &[String],
) -> Vec<&'a String> {
    let wanted: HashSet<&str> = targets.iter().map(String::as_str).collect();
    let mut newest: HashMap<&str, (DateTime<Utc>, &String)> = HashMap::new();
    for (id, provenance) in found {
        let recorded = provenance["recorded"]
            .as_str()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map_or(DateTime::<Utc>::MIN_UTC, |value| value.with_timezone(&Utc));
        for target in provenance["target"].as_array().into_iter().flatten() {
            let Some(target) = target["reference"].as_str().and_then(reference_target) else {
                continue;
            };
            if !wanted.contains(target) {
                continue;
            }
            let entry = newest.entry(target).or_insert((recorded, id));
            if (recorded, id) > (entry.0, entry.1) {
                *entry = (recorded, id);
            }
        }
    }
    let mut ids: Vec<&String> = newest.into_values().map(|(_, id)| id).collect();
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn references_reduce_to_their_target() {
        for (reference, target) in [
            ("Patient/1", Some("Patient/1")),
            ("https://example.org/fhir/Patient/1", Some("Patient/1")),
            ("Patient/1/_history/2", Some("Patient/1")),
            ("urn:uuid:1", None),
            ("#contained", None),
        ] {
            assert_eq!(reference_target(reference), target, "{reference}");
        }
    }

    #[test]
    fn blocks_hold_what_references_their_patient() {
        let members = HashSet::from(["a", "b"]);
        let observation = json!({"subject":{"reference":"Patient/a"},
            "performer":[{"reference":"https://example.org/fhir/Patient/b"}],
            "hasMember":[{"reference":"Observation/1"}]});
        assert_eq!(
            block_owners("Observation", "1", &observation, &members),
            vec!["a", "b"]
        );
        assert!(
            block_owners(
                "Observation",
                "1",
                &json!({"subject":{"reference":"Patient/z"}}),
                &members
            )
            .is_empty()
        );
        assert_eq!(
            block_owners("Patient", "a", &json!({}), &members),
            vec!["a"]
        );
    }

    #[test]
    fn latest_provenance_is_chosen_per_target() {
        let found = HashMap::from([
            (
                "old".to_owned(),
                json!({"recorded":"2024-01-01T00:00:00Z","target":[{"reference":"Patient/1"}]}),
            ),
            (
                "new".to_owned(),
                json!({"recorded":"2025-01-01T00:00:00+00:00","target":[{"reference":"Patient/1"}]}),
            ),
            (
                "other".to_owned(),
                json!({"recorded":"2020-01-01T00:00:00Z","target":[{"reference":"Patient/2"}]}),
            ),
        ]);
        let targets = ["Patient/1".to_owned(), "Patient/2".to_owned()];
        let mut chosen: Vec<_> = latest_provenance(&found, &targets)
            .into_iter()
            .map(String::as_str)
            .collect();
        chosen.sort_unstable();
        assert_eq!(chosen, vec!["new", "other"]);
    }
}
