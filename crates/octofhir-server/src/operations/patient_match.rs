//! Patient identity matching over the caller's authorized search.

use std::collections::BTreeSet;

use async_trait::async_trait;
use octofhir_search::parser::escape_search_value;
use octofhir_storage::{SearchParams, SearchResult, TotalMode};
use serde_json::{Value, json};

use super::definition::{OperationParameter, ParameterUse};
use super::handler::OperationLevel;
use super::params::single_parameter;
use super::{
    OperationContext, OperationDefinition, OperationError, OperationHandler, OperationKind,
};
use crate::server::AppState;

const MAX_IDENTIFIERS: usize = 32;
const MATCH_GRADE: &str = "http://hl7.org/fhir/StructureDefinition/match-grade";

pub(crate) struct PatientMatch;

pub(crate) fn definition() -> OperationDefinition {
    let parameters = [
        ("resource", ParameterUse::In, 1, "Resource"),
        ("onlyCertainMatches", ParameterUse::In, 0, "boolean"),
        ("count", ParameterUse::In, 0, "integer"),
        ("return", ParameterUse::Out, 1, "Bundle"),
    ];
    OperationDefinition {
        code: "match".into(),
        url: "http://hl7.org/fhir/OperationDefinition/Patient-match".into(),
        kind: OperationKind::Operation,
        system: false,
        type_level: true,
        instance: false,
        resource: vec!["Patient".into()],
        parameters: parameters
            .into_iter()
            .map(|(name, use_, min, kind)| OperationParameter {
                name: name.into(),
                use_,
                min,
                max: "1".into(),
                param_type: Some(kind.into()),
                search_type: None,
                target_profile: Vec::new(),
                parts: Vec::new(),
            })
            .collect(),
        affects_state: false,
    }
}

fn search_tokens(patient: &Value) -> Result<BTreeSet<String>, OperationError> {
    let identifiers = patient["identifier"]
        .as_array()
        .filter(|entries| !entries.is_empty() && entries.len() <= MAX_IDENTIFIERS)
        .ok_or_else(|| invalid("Provide between 1 and 32 Patient identifiers"))?;
    identifiers
        .iter()
        .map(|identifier| {
            let system = identifier["system"]
                .as_str()
                .filter(|system| {
                    !system.chars().any(char::is_whitespace) && url::Url::parse(system).is_ok()
                })
                .ok_or_else(|| {
                    invalid("Each Patient identifier requires an absolute system URI")
                })?;
            let value = identifier["value"]
                .as_str()
                .filter(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
                .ok_or_else(|| invalid("Each Patient identifier requires a nonempty value"))?;
            Ok(format!(
                "{}|{}",
                escape_search_value(system),
                escape_search_value(value)
            ))
        })
        .collect()
}

fn invalid(message: &str) -> OperationError {
    OperationError::InvalidParameters(message.into())
}

fn name_part(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty() && !text.chars().any(char::is_control))
}

fn demographics(patient: &Value) -> Result<(&str, &str, &str), OperationError> {
    let date = patient["birthDate"].as_str().filter(|date| {
        time::Date::parse(
            date,
            time::macros::format_description!("[year]-[month]-[day]"),
        )
        .is_ok()
    });
    let names = patient["name"].as_array().filter(|names| names.len() == 1);
    let name = names.and_then(|names| names.first());
    let family = name.and_then(|name| name_part(&name["family"]));
    let given = name.and_then(|name| name_part(&name["given"][0]));
    match (family, given, date) {
        (Some(family), Some(given), Some(date)) => Ok((family, given, date)),
        _ => Err(invalid(
            "Provide a family name, given name and full birth date for demographic matching",
        )),
    }
}

fn result_bundle(
    result: SearchResult,
    only_certain: bool,
    demographic: bool,
    limit: usize,
    base_url: &str,
    request_url: &str,
) -> Value {
    // The authorization search's total and continuation flag are independent of
    // the requested output limit, so count=1 cannot hide an ambiguous match.
    let ambiguous = result.has_more || result.entries.len() > 1 || result.total.unwrap_or(0) > 1;
    let filtered = only_certain && (ambiguous || (demographic && !result.entries.is_empty()));
    let mut entries = Vec::new();
    if !filtered {
        let (grade, score) = if ambiguous || demographic {
            ("possible", 0.5)
        } else {
            ("certain", 1.0)
        };
        entries.extend(result.entries.into_iter().take(limit).map(|patient| {
            json!({
                "fullUrl": format!("{base_url}/Patient/{}", patient.id),
                "resource": patient.resource,
                "search": {
                    "mode": "match",
                    "score": score,
                    "extension": [{"url": MATCH_GRADE, "valueCode": grade}]
                }
            })
        }));
    }
    let mut bundle = json!({
        "resourceType": "Bundle",
        "type": "searchset",
        "link": [{"relation": "self", "url": request_url}]
    });
    if filtered {
        bundle["total"] = json!(0);
        entries.push(json!({
            "resource": {
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "warning",
                    "code": "multiple-matches",
                    "diagnostics": if demographic {
                        "Demographic matches require confirmation"
                    } else {
                        "More than one visible Patient has the supplied identifiers"
                    }
                }]
            },
            "search": {"mode": "outcome"}
        }));
    } else if let Some(total) = result.total {
        bundle["total"] = json!(total);
    } else if !result.has_more {
        bundle["total"] = json!(entries.len());
    }
    if !entries.is_empty() {
        bundle["entry"] = json!(entries);
    }
    bundle
}

#[async_trait]
impl OperationHandler for PatientMatch {
    fn code(&self) -> &str {
        "match"
    }

    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::Type && resource_type == Some("Patient")
    }

    async fn handle_type(
        &self,
        state: &AppState,
        context: &OperationContext,
        resource_type: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if resource_type != "Patient" || context.is_get() {
            return Err(invalid("Use POST /Patient/$match with a Patient fragment"));
        }
        if params["parameter"].as_array().is_some_and(|parameters| {
            parameters.iter().any(|parameter| {
                !matches!(
                    parameter["name"].as_str(),
                    Some("resource" | "onlyCertainMatches" | "count")
                )
            })
        }) {
            return Err(invalid(
                "$match supports only 'resource', 'onlyCertainMatches' and 'count'",
            ));
        }
        let patient = single_parameter(params, "resource")?
            .map(|parameter| &parameter["resource"])
            .filter(|resource| resource["resourceType"] == "Patient")
            .ok_or_else(|| invalid("Provide a Patient resource in the 'resource' parameter"))?;
        let only_certain = single_parameter(params, "onlyCertainMatches")?
            .map(|parameter| {
                parameter["valueBoolean"]
                    .as_bool()
                    .ok_or_else(|| invalid("'onlyCertainMatches' must be a boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        let config = state.search_config.config();
        let max_count = u32::try_from(config.max_count).unwrap_or(u32::MAX).max(1);
        let default_count = u32::try_from(config.default_count).unwrap_or(max_count);
        let count = single_parameter(params, "count")?
            .map(|parameter| {
                parameter["valueInteger"]
                    .as_u64()
                    .filter(|value| (1..=i32::MAX as u64).contains(value))
                    .map(|value| value as u32)
                    .ok_or_else(|| invalid("'count' must be a positive integer"))
            })
            .transpose()?
            .unwrap_or(default_count)
            .clamp(1, max_count);
        let mut search = SearchParams::new().with_count(count);
        search.total = Some(TotalMode::Accurate);
        let demographic = patient.get("identifier").is_none()
            || patient["identifier"].as_array().is_some_and(Vec::is_empty);
        if demographic {
            let (family, given, birth_date) = demographics(patient)?;
            search = search
                .with_param("family:exact", escape_search_value(family))
                .with_param("given:exact", escape_search_value(given))
                .with_param("birthdate", birth_date);
        } else {
            for token in search_tokens(patient)? {
                search = search.with_param("identifier", token);
            }
        }
        let result = context.search(state, "Patient", &search).await?;
        Ok(result_bundle(
            result,
            only_certain,
            demographic,
            count as usize,
            &state.fhir_base_url(),
            context.request_url(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octofhir_storage::StoredResource;

    #[test]
    fn requires_an_identifier_namespace_and_escapes_search_syntax() {
        let tokens = search_tokens(&json!({
            "identifier": [
                {"system": "urn:oid:1.2.3", "value": "sample|a,b"},
                {"system": "urn:oid:1.2.3", "value": "sample|a,b"}
            ]
        }))
        .unwrap();
        assert_eq!(
            tokens,
            BTreeSet::from([r"urn:oid:1.2.3|sample\|a\,b".into()])
        );
        assert!(search_tokens(&json!({"identifier": [{"value": "sample"}]})).is_err());
    }

    #[test]
    fn a_result_limit_cannot_turn_a_duplicate_into_a_certain_match() {
        let entry = StoredResource {
            id: "sample".into(),
            version_id: "1".into(),
            resource_type: "Patient".into(),
            resource: json!({"resourceType": "Patient", "id": "sample"}),
            last_updated: time::OffsetDateTime::UNIX_EPOCH,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
        };
        let result = SearchResult {
            entries: vec![entry],
            total: Some(2),
            has_more: true,
        };
        let url = "https://example.test/fhir";
        let link = "https://example.test/fhir/Patient/$match";
        let possible = result_bundle(result.clone(), false, false, 1, url, link);
        assert_eq!(
            possible["entry"][0]["search"]["extension"][0]["valueCode"],
            "possible"
        );
        assert_eq!(possible["total"], 2);
        let certain_only = result_bundle(result, true, false, 1, url, link);
        assert_eq!(certain_only["total"], 0);
        assert_eq!(certain_only["entry"][0]["search"]["mode"], "outcome");
    }
}
