use serde::Deserialize;
use serde_json::{Value, json};

/// Maximum number of codes to return in a single page
pub const MAX_EXPANSION_COUNT: usize = 10_000;
/// Maximum offset value for pagination
pub const MAX_OFFSET: usize = 1_000_000;

/// Parameters for the $expand operation.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandParams {
    /// Canonical URL of the ValueSet to expand
    pub url: Option<String>,

    /// ValueSet version
    pub value_set_version: Option<String>,

    /// Text filter to apply to code displays
    pub filter: Option<String>,

    /// Paging offset (0-based)
    #[serde(default)]
    pub offset: usize,

    /// Number of codes to return (default: unlimited)
    pub count: Option<usize>,

    /// Include designations in the expansion
    #[serde(default)]
    pub include_designations: bool,

    /// Include definition in the expansion
    #[serde(default)]
    pub include_definition: bool,

    /// Leave inactive codes out
    #[serde(default)]
    pub active_only: bool,

    /// Exclude nested codes
    #[serde(default)]
    pub exclude_nested: bool,
}

/// The response: `value_set` with the page of `expansion` the parameters
/// ask for (flattened; inactive codes dropped under `activeOnly`; text
/// `filter` on code and display).
pub fn shape(value_set: &Value, expansion: &Value, params: &ExpandParams) -> Value {
    let mut entries: Vec<Value> = Vec::new();
    let mut pending: Vec<&Value> = vec![&expansion["contains"]];
    while let Some(list) = pending.pop() {
        for entry in list.as_array().into_iter().flatten().rev() {
            pending.push(&entry["contains"]);
        }
        // Children were pushed after; keep document order for this level.
        let level: Vec<Value> = list
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let mut flat = entry.clone();
                if let Some(object) = flat.as_object_mut() {
                    object.remove("contains");
                    if !params.include_designations {
                        object.remove("designation");
                    }
                }
                flat
            })
            .collect();
        entries.extend(level);
    }
    if params.active_only {
        entries.retain(|entry| entry["inactive"] != true);
    }
    if let Some(filter) = &params.filter {
        let filter = filter.to_lowercase();
        entries.retain(|entry| {
            ["code", "display"].iter().any(|field| {
                entry[*field]
                    .as_str()
                    .is_some_and(|text| text.to_lowercase().contains(&filter))
            })
        });
    }
    let total = entries.len();
    let offset = params.offset.min(MAX_OFFSET);
    let count = params
        .count
        .unwrap_or(MAX_EXPANSION_COUNT)
        .min(MAX_EXPANSION_COUNT);
    let page: Vec<Value> = entries.into_iter().skip(offset).take(count).collect();

    let mut parameters: Vec<Value> = expansion["parameter"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(filter) = &params.filter {
        parameters.push(json!({"name": "filter", "valueString": filter}));
    }
    if params.offset > 0 {
        parameters.push(json!({"name": "offset", "valueInteger": params.offset}));
    }
    if let Some(count) = params.count {
        parameters.push(json!({"name": "count", "valueInteger": count}));
    }
    if params.include_designations {
        parameters.push(json!({"name": "includeDesignations", "valueBoolean": true}));
    }
    if params.active_only {
        parameters.push(json!({"name": "activeOnly", "valueBoolean": true}));
    }
    let mut shaped = json!({
        "identifier": expansion["identifier"],
        "timestamp": expansion["timestamp"],
        "total": total,
        "offset": offset,
        "contains": page,
    });
    if !parameters.is_empty() {
        shaped["parameter"] = Value::Array(parameters);
    }
    let mut response = value_set.clone();
    response["expansion"] = shaped;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansions_are_flattened_filtered_and_paged() {
        let value_set = json!({"resourceType": "ValueSet", "url": "http://x/vs"});
        let expansion = json!({"identifier": "urn:uuid:1", "timestamp": "2026-11-02T00:00:00Z",
        "parameter": [{"name": "version", "valueUri": "http://x/cs|1"}],
        "contains": [
            {"system": "http://x/cs", "code": "a", "display": "Alpha", "contains": [
                {"system": "http://x/cs", "code": "b", "display": "Beta", "inactive": true}]},
            {"system": "http://x/cs", "code": "c", "display": "Gamma",
             "designation": [{"value": "g"}]}
        ]});
        let all = shape(&value_set, &expansion, &ExpandParams::default());
        let codes: Vec<&str> = all["expansion"]["contains"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["code"].as_str().unwrap())
            .collect();
        assert_eq!(codes, ["a", "c", "b"]);
        assert_eq!(all["expansion"]["total"], 3);
        assert!(all["expansion"]["contains"][1].get("designation").is_none());

        let params = ExpandParams {
            active_only: true,
            filter: Some("A".into()),
            count: Some(1),
            offset: 1,
            ..Default::default()
        };
        let page = shape(&value_set, &expansion, &params);
        assert_eq!(page["expansion"]["total"], 2);
        assert_eq!(page["expansion"]["offset"], 1);
        assert_eq!(page["expansion"]["contains"][0]["code"], "c");
        assert_eq!(page["expansion"]["parameter"][0]["name"], "version");
    }
}
