//! Request parsing for STU 3 and STU 4 kick-off.

use crate::{
    BulkSpecVersion, NDJSON_CONTENT_TYPE,
    status::{AssociatedData, BulkExportParams},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeMap;

/// Parameters this server accepts on a kick-off request.
const EXPORT_PARAMETERS: [&str; 12] = [
    "_outputFormat",
    "_since",
    "_until",
    "_type",
    "_elements",
    "_typeFilter",
    "patient",
    "includeAssociatedData",
    "organizeOutputBy",
    "allowPartialManifests",
    "_storageProvider",
    "_storageBucket",
];

/// Parameters with cardinality 0..1.
const SINGLE_VALUED: [&str; 7] = [
    "_outputFormat",
    "_since",
    "_until",
    "organizeOutputBy",
    "allowPartialManifests",
    "_storageProvider",
    "_storageBucket",
];

/// Parameters STU 3 lets a client comma-delimit. A comma inside `_typeFilter` is
/// part of the search value, so it is not one of them.
const COMMA_DELIMITED: [&str; 4] = ["_type", "_elements", "patient", "includeAssociatedData"];

/// The value of one Parameters entry as text, checked against the type the IG gives it.
fn parameter_text(name: &str, parameter: &Value, spec: BulkSpecVersion) -> Result<String, String> {
    let invalid = || format!("Export {name} requires a value of its type");
    let values: Vec<_> = parameter
        .as_object()
        .ok_or_else(|| "Invalid export parameter".to_owned())?
        .iter()
        .filter(|(key, _)| key.starts_with("value"))
        .collect();
    if values.len() != 1 || parameter.get("resource").is_some() || parameter.get("part").is_some() {
        return Err(format!("Export {name} requires one primitive value"));
    }
    let (key, value) = values[0];
    if spec == BulkSpecVersion::Stu4 && name == "includeAssociatedData" && key != "valueCoding" {
        return Err("includeAssociatedData requires a Coding".to_owned());
    }
    match (name, value) {
        ("patient", Value::Object(reference)) => reference
            .get("reference")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(invalid),
        ("includeAssociatedData", Value::Object(coding)) => coding
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(invalid),
        ("allowPartialManifests", Value::Bool(flag)) => Ok(flag.to_string()),
        (_, Value::String(text)) => Ok(text.clone()),
        _ => Err(invalid()),
    }
}

/// `true` for `element` and `Type.element`; the IG permits root elements only.
fn valid_element(element: &str) -> bool {
    let name = match element.split_once('.') {
        Some((resource_type, name)) => {
            if !resource_type.starts_with(|c: char| c.is_ascii_uppercase()) {
                return false;
            }
            name
        }
        None => element,
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn parse_instant(name: &str, value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|instant| instant.with_timezone(&Utc))
        .map_err(|_| format!("Export {name} requires an instant"))
}

/// Parse query parameters or a FHIR Parameters resource for the selected IG.
/// With lenient handling, report unsupported values in the manifest.
/// The host validates the storage provider and bucket before a job can start.
pub fn parse_params<Destination>(
    spec: BulkSpecVersion,
    params: &Value,
    lenient: bool,
    destination: impl FnOnce(String, String) -> Result<Destination, String>,
) -> Result<BulkExportParams<Destination>, String> {
    let mut ignored = Vec::new();
    let mut values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if params["resourceType"] == "Parameters" {
        for parameter in params["parameter"]
            .as_array()
            .ok_or_else(|| "Export requires a Parameters.parameter array".to_owned())?
        {
            let name = parameter["name"]
                .as_str()
                .ok_or_else(|| "Export parameter requires a name".to_owned())?;
            if !EXPORT_PARAMETERS.contains(&name) {
                if lenient {
                    ignored.push(format!("Ignored unsupported parameter {name}"));
                    continue;
                }
                return Err(format!("Unsupported export parameter: {name}"));
            }
            let value = parameter_text(name, parameter, spec)?;
            values.entry(name.into()).or_default().push(value);
        }
    } else {
        for name in EXPORT_PARAMETERS {
            if let Some(value) = params.get(name) {
                let text = value
                    .as_str()
                    .ok_or_else(|| format!("Export {name} requires a string value"))?;
                values.insert(name.into(), vec![text.to_owned()]);
            }
        }
    }
    for name in SINGLE_VALUED {
        if values.get(name).is_some_and(|values| values.len() != 1) {
            return Err(format!("Export {name} permits only one value"));
        }
    }
    for name in COMMA_DELIMITED {
        let Some(entries) = values.get_mut(name) else {
            continue;
        };
        if spec == BulkSpecVersion::Stu4 && entries.iter().any(|value| value.contains(',')) {
            return Err(format!(
                "Export {name} repeats the parameter instead of comma-delimiting its values"
            ));
        }
        *entries = entries
            .iter()
            .flat_map(|value| value.split(','))
            .map(|value| value.trim().to_owned())
            .collect();
    }
    let single = |name: &str| values.get(name).and_then(|values| values.first());

    // Validate output format if specified
    let output_format = single("_outputFormat").cloned();
    if let Some(format) = &output_format
        && !matches!(
            format.as_str(),
            NDJSON_CONTENT_TYPE | "ndjson" | "application/ndjson"
        )
    {
        return Err(format!(
            "Unsupported _outputFormat: {format}. Only {NDJSON_CONTENT_TYPE} is supported."
        ));
    }

    let since = single("_since")
        .map(|value| parse_instant("_since", value))
        .transpose()?;
    let until = single("_until")
        .map(|value| parse_instant("_until", value))
        .transpose()?;
    if let (Some(since), Some(until)) = (since, until)
        && until <= since
    {
        return Err("Export _until must be later than _since".to_owned());
    }

    let mut elements = Vec::new();
    for element in values.get("_elements").into_iter().flatten() {
        if valid_element(element) {
            elements.push(element.clone());
        } else if lenient {
            ignored.push(format!("Ignored _elements value {element}"));
        } else {
            return Err(format!(
                "_elements permits only root elements, not {element}"
            ));
        }
    }

    let mut associated_data = None;
    for code in values.get("includeAssociatedData").into_iter().flatten() {
        match code.as_str() {
            // The least restrictive value wins when several are given.
            "RelevantProvenanceResources" => {
                associated_data = Some(AssociatedData::RelevantProvenanceResources);
            }
            "LatestProvenanceResources" => {
                associated_data.get_or_insert(AssociatedData::LatestProvenanceResources);
            }
            _ if lenient => {
                ignored.push(format!("Ignored includeAssociatedData value {code}"));
            }
            _ => {
                return Err(format!("Unsupported includeAssociatedData value: {code}"));
            }
        }
    }

    let organize_output_by = match single("organizeOutputBy").map(String::as_str) {
        None => None,
        Some("Patient") => Some("Patient".to_owned()),
        Some(other) if lenient => {
            ignored.push(format!("Ignored organizeOutputBy {other}"));
            None
        }
        Some(other) => {
            return Err(format!(
                "organizeOutputBy supports Patient only, not {other}"
            ));
        }
    };

    let allow_partial_manifests = match single("allowPartialManifests").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return Err("allowPartialManifests must be boolean".to_owned());
        }
    };

    let s3_destination = match (single("_storageProvider"), single("_storageBucket")) {
        (None, None) => None,
        (Some(provider), Some(bucket)) => Some(destination(provider.clone(), bucket.clone())?),
        _ => {
            return Err("Provide _storageProvider and _storageBucket together".to_owned());
        }
    };
    let joined = |name: &str| values.get(name).map(|values| values.join(","));
    let params = BulkExportParams {
        output_format,
        since,
        until,
        resource_types: joined("_type"),
        type_filter: joined("_typeFilter"),
        group_id: None,
        elements,
        patients: values.get("patient").cloned().unwrap_or_default(),
        associated_data,
        organize_output_by,
        allow_partial_manifests,
        s3_destination,
        ignored,
    };
    params.get_type_filters()?;
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_stu3(params: &Value, lenient: bool) -> Result<BulkExportParams<()>, String> {
        parse_params(
            BulkSpecVersion::Stu3,
            params,
            lenient,
            |_, _| unreachable!(),
        )
    }

    #[test]
    fn host_validates_the_destination_and_job_parameters_do_not_persist_it() {
        let input = json!({"_storageProvider": "local", "_storageBucket": "private"});
        let spec = BulkSpecVersion::Stu3;
        let denied = parse_params(spec, &input, true, |_, _| Err::<(), _>("denied".into()));
        assert_eq!(denied.unwrap_err(), "denied");

        let selected = parse_params(spec, &input, false, |provider, bucket| {
            Ok(format!("{provider}/{bucket}"))
        })
        .unwrap();
        assert_eq!(selected.s3_destination.as_deref(), Some("local/private"));
        let stored = serde_json::to_value(selected).unwrap();
        let ordinary = parse_stu3(&json!({}), false).unwrap();
        assert_eq!(stored, serde_json::to_value(ordinary).unwrap());
        let restored: BulkExportParams<String> = serde_json::from_value(stored).unwrap();
        assert!(restored.s3_destination.is_none());
    }

    #[test]
    fn test_parse_params_empty() {
        let params = json!({});
        let result = parse_stu3(&params, false).unwrap();
        assert!(result.output_format.is_none());
        assert!(result.since.is_none());
    }

    #[test]
    fn test_parse_params_with_values() {
        let params = json!({
            "_outputFormat": "application/fhir+ndjson",
            "_type": "Patient,Observation",
            "_since": "2024-01-01T00:00:00Z"
        });
        let result = parse_stu3(&params, false).unwrap();
        assert_eq!(
            result.output_format,
            Some("application/fhir+ndjson".to_string())
        );
        assert_eq!(
            result.resource_types,
            Some("Patient,Observation".to_string())
        );
        assert!(result.since.is_some());
    }

    #[test]
    fn test_parse_params_invalid_format() {
        let params = json!({
            "_outputFormat": "application/json"
        });
        let result = parse_stu3(&params, false);
        assert!(result.is_err());
    }

    #[test]
    fn export_parameters_preserve_repeats_and_reject_invalid_since() {
        let params = json!({"resourceType":"Parameters","parameter":[
            {"name":"_type","valueString":"Patient"},
            {"name":"_type","valueString":"Observation"},
            {"name":"_outputFormat","valueCode":"application/ndjson"},
            {"name":"_since","valueInstant":"2025-02-28T12:00:00Z"}
        ]});
        let parsed = parse_stu3(&params, false).unwrap();
        assert_eq!(parsed.get_resource_types(), vec!["Patient", "Observation"]);
        assert!(parsed.since.is_some());
        for parameter in [
            json!({"name":"_since","valueString":"invalid"}),
            json!({"name":"_since","valueString":"2025-02-28"}),
            json!({"name":"_type","valueBoolean":true}),
            json!({"name":"_type","valueString":"Patient","valueCode":"Observation"}),
            json!({"name":"unknown","valueString":"Patient"}),
        ] {
            assert!(
                parse_stu3(
                    &json!({"resourceType":"Parameters","parameter":[parameter]}),
                    false
                )
                .is_err()
            );
        }
    }

    fn parse_stu4(parameters: Value) -> Result<BulkExportParams<()>, String> {
        parse_params(
            BulkSpecVersion::Stu4,
            &json!({"resourceType":"Parameters","parameter":parameters}),
            false,
            |_, _| unreachable!(),
        )
    }

    #[test]
    fn export_parameters_cover_the_ig_list() {
        let parsed = parse_stu3(
            &json!({"resourceType":"Parameters","parameter":[
                {"name":"_since","valueInstant":"2025-01-01T00:00:00Z"},
                {"name":"_until","valueInstant":"2025-02-01T00:00:00Z"},
                {"name":"_elements","valueString":"id,Patient.name"},
                {"name":"patient","valueReference":{"reference":"Patient/1"}},
                {"name":"patient","valueReference":{"reference":"Patient/2"}},
                {"name":"includeAssociatedData","valueCode":"LatestProvenanceResources"},
                {"name":"includeAssociatedData","valueCode":"RelevantProvenanceResources"},
                {"name":"organizeOutputBy","valueString":"Patient"},
                {"name":"allowPartialManifests","valueBoolean":true}
            ]}),
            false,
        )
        .unwrap();
        assert!(parsed.until.is_some());
        assert_eq!(parsed.elements, vec!["id", "Patient.name"]);
        assert_eq!(parsed.patients, vec!["Patient/1", "Patient/2"]);
        assert_eq!(
            parsed.associated_data,
            Some(AssociatedData::RelevantProvenanceResources),
            "the least restrictive value wins"
        );
        assert_eq!(parsed.organize_output_by.as_deref(), Some("Patient"));
        assert!(parsed.allow_partial_manifests);
    }

    #[test]
    fn unsupported_input_is_refused_unless_the_request_is_lenient() {
        for parameter in [
            json!({"name":"organizeOutputBy","valueString":"Encounter"}),
            json!({"name":"includeAssociatedData","valueCode":"_custom"}),
            json!({"name":"_elements","valueString":"Patient.name.family"}),
            json!({"name":"unknown","valueString":"x"}),
        ] {
            let request = json!({"resourceType":"Parameters","parameter":[parameter]});
            assert!(parse_stu3(&request, false).is_err(), "{request}");
            let lenient = parse_stu3(&request, true).unwrap();
            assert_eq!(lenient.ignored.len(), 1, "{request}");
        }
        assert!(
            parse_stu3(
                &json!({"resourceType":"Parameters","parameter":[
                    {"name":"_since","valueInstant":"2025-02-01T00:00:00Z"},
                    {"name":"_until","valueInstant":"2025-01-01T00:00:00Z"}
                ]}),
                true
            )
            .is_err(),
            "an empty window is a client error even when lenient"
        );
    }

    #[test]
    fn stu4_refuses_what_it_removed() {
        assert!(parse_stu4(json!([{"name":"_type","valueString":"Patient,Observation"}])).is_err());
        assert!(
            parse_stu4(
                json!([{"name":"includeAssociatedData","valueCode":"LatestProvenanceResources"}])
            )
            .is_err()
        );
        let parsed = parse_stu4(json!([
            {"name":"_type","valueString":"Patient"},
            {"name":"_type","valueString":"Observation"},
            {"name":"includeAssociatedData","valueCoding":{"code":"LatestProvenanceResources"}}
        ]))
        .unwrap();
        assert_eq!(parsed.get_resource_types(), vec!["Patient", "Observation"]);
        assert_eq!(
            parsed.associated_data,
            Some(AssociatedData::LatestProvenanceResources)
        );
    }
}
