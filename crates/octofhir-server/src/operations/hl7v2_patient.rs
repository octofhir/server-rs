//! Project patient identity fields from a single HL7 v2.5.1 ADT message.

use async_trait::async_trait;
use octofhir_hl7v2::wire::{Message, ParseOptions, Presence, Value as WireValue};
use serde_json::{Map, Value, json};

use super::definition::{OperationParameter, ParameterUse};
use super::handler::OperationLevel;
use super::params::single_parameter;
use super::{
    OperationContext, OperationDefinition, OperationError, OperationHandler, OperationKind,
};
use crate::server::AppState;

pub(crate) struct Hl7v2ToPatient;

const CODE: &str = "hl7v2-to-patient";

pub(crate) fn definition() -> OperationDefinition {
    let parameters = [
        ("message", ParameterUse::In, 1, "string"),
        ("namespace", ParameterUse::In, 0, "string"),
        ("identifierSystem", ParameterUse::In, 0, "uri"),
        ("return", ParameterUse::Out, 1, "Patient"),
        ("outcome", ParameterUse::Out, 1, "OperationOutcome"),
    ];
    OperationDefinition {
        code: CODE.into(),
        url: format!("http://octofhir.org/OperationDefinition/{CODE}"),
        kind: OperationKind::Operation,
        system: true,
        type_level: false,
        instance: false,
        resource: Vec::new(),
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

pub(super) fn invalid(message: impl Into<String>) -> OperationError {
    OperationError::InvalidParameters(message.into())
}

pub(super) fn scalar(value: WireValue<'_>, field: &str) -> Result<Option<String>, OperationError> {
    if value.presence() != Presence::Value {
        return Ok(None);
    }
    let bytes = value
        .decode()
        .map_err(|_| invalid(format!("{field} must be a decodable HL7 v2 scalar")))?;
    let value = String::from_utf8(bytes.into_owned())
        .map_err(|_| invalid(format!("{field} must decode to UTF-8")))?;
    if value.chars().any(char::is_control) {
        return Err(invalid(format!("{field} contains a control character")));
    }
    Ok(Some(value))
}

pub(super) fn component(
    field: WireValue<'_>,
    repetition: usize,
    component: usize,
) -> WireValue<'_> {
    field.child(repetition).child(component)
}

pub(super) fn issuer_system(
    cx: WireValue<'_>,
    local_authority: Option<(&str, &str)>,
) -> Result<String, OperationError> {
    let hd = cx.child(4);
    let namespace = scalar(hd.child(1), "PID-3.4.1")?;
    let universal_id = scalar(hd.child(2), "PID-3.4.2")?;
    let universal_type = scalar(hd.child(3), "PID-3.4.3")?;
    match (universal_id.as_deref(), universal_type.as_deref()) {
        (Some(oid), Some("ISO")) if is_oid(oid) => Ok(format!("urn:oid:{oid}")),
        (Some(id), Some("UUID")) => uuid::Uuid::parse_str(id)
            .map(|id| format!("urn:uuid:{id}"))
            .map_err(|_| invalid("PID-3 assigning authority contains an invalid UUID")),
        (None, None) => local_authority
            .filter(|(local, _)| namespace.as_deref() == Some(*local))
            .map(|(_, system)| system.to_owned())
            .ok_or_else(|| {
                invalid("PID-3 requires a universal assigning authority or a matching namespace mapping")
            }),
        _ => Err(invalid("PID-3 assigning authority requires an ISO OID or UUID")),
    }
}

fn is_oid(oid: &str) -> bool {
    let mut arcs = oid.split('.');
    let (Some(first), Some(second)) = (arcs.next(), arcs.next()) else {
        return false;
    };
    let valid_arc = |arc: &str| {
        !arc.is_empty()
            && (arc.len() == 1 || !arc.starts_with('0'))
            && arc.bytes().all(|byte| byte.is_ascii_digit())
    };
    valid_arc(second)
        && match first {
            "0" | "1" => second.parse::<u8>().is_ok_and(|value| value < 40),
            "2" => true,
            _ => false,
        }
        && arcs.all(valid_arc)
}

fn patient_name(xpn: WireValue<'_>) -> Result<Map<String, Value>, OperationError> {
    let mut name = Map::new();
    if let Some(family) = scalar(xpn.child(1).child(1), "PID-5.1.1")? {
        name.insert("family".into(), json!(family));
    }
    let given = [
        scalar(xpn.child(2), "PID-5.2")?,
        scalar(xpn.child(3), "PID-5.3")?,
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if !given.is_empty() {
        name.insert("given".into(), json!(given));
    }
    Ok(name)
}

fn birth_date(value: WireValue<'_>) -> Result<Option<String>, OperationError> {
    if value.presence() != Presence::Value {
        return Ok(None);
    }
    let date = value
        .date_time()
        .map_err(|_| invalid("PID-7 must be a valid HL7 v2 date/time"))?;
    let year = date.year();
    Ok(Some(match (date.month(), date.day()) {
        (Some(month), Some(day)) => format!("{year:04}-{month:02}-{day:02}"),
        (Some(month), None) => format!("{year:04}-{month:02}"),
        _ => format!("{year:04}"),
    }))
}

fn project_patient(
    wire: &str,
    local_authority: Option<(&str, &str)>,
) -> Result<Value, OperationError> {
    let message = Message::parse_with_options(
        wire.as_bytes(),
        ParseOptions {
            compatible_line_endings: true,
            ..ParseOptions::default()
        },
    )
    .map_err(|_| invalid("'message' must contain one valid HL7 v2 ER7 message"))?;
    let msh = message
        .segment_named(b"MSH", 1)
        .ok_or_else(|| invalid("Missing MSH segment"))?;
    let family = scalar(component(msh.field(9), 1, 1), "MSH-9.1")?;
    let event = scalar(component(msh.field(9), 1, 2), "MSH-9.2")?;
    let version = scalar(component(msh.field(12), 1, 1), "MSH-12.1")?;
    if family.as_deref() != Some("ADT")
        || !matches!(event.as_deref(), Some("A04" | "A08"))
        || version.as_deref() != Some("2.5.1")
    {
        return Err(invalid("Expected an ADT A04 or A08 message in HL7 v2.5.1"));
    }
    let pid = message
        .segment_named(b"PID", 1)
        .filter(|_| message.segment_named(b"PID", 2).is_none())
        .ok_or_else(|| invalid("Expected exactly one PID segment"))?;

    let field = pid.field(3);
    let mut identifiers = Vec::new();
    for repetition in 1..=field.child_count() {
        let cx = field.child(repetition);
        let value = scalar(cx.child(1), "PID-3.1")?
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| invalid("Every PID-3 repetition requires an identifier value"))?;
        let system = issuer_system(cx, local_authority)?;
        let mut identifier = json!({"system": system, "value": value});
        if let Some(code) = scalar(cx.child(5), "PID-3.5")? {
            identifier["type"] = json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v2-0203", "code": code}]});
        }
        identifiers.push(identifier);
    }
    if identifiers.is_empty() {
        return Err(invalid("PID-3 requires at least one identifier"));
    }
    let mut patient = json!({"resourceType": "Patient", "identifier": identifiers});
    let name_field = pid.field(5);
    let names = (1..=name_field.child_count())
        .map(|index| patient_name(name_field.child(index)))
        .collect::<Result<Vec<_>, _>>()?;
    let names: Vec<_> = names.into_iter().filter(|name| !name.is_empty()).collect();
    if !names.is_empty() {
        patient["name"] = json!(names);
    }
    if let Some(date) = birth_date(component(pid.field(7), 1, 1))? {
        patient["birthDate"] = json!(date);
    }
    if let Some(sex) = scalar(component(pid.field(8), 1, 1), "PID-8")? {
        let gender = match sex.as_str() {
            "F" => "female",
            "M" => "male",
            "O" => "other",
            "U" => "unknown",
            _ => return Err(invalid("PID-8 supports F, M, O and U")),
        };
        patient["gender"] = json!(gender);
    }
    crate::handlers::add_subsetted_tag(&mut patient);
    Ok(patient)
}

pub(super) fn input_string<'a>(
    params: &'a Value,
    name: &str,
    field: &str,
) -> Result<Option<&'a str>, OperationError> {
    single_parameter(params, name)?
        .map(|parameter| {
            parameter[field]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| invalid(format!("Parameter '{name}' requires a nonempty {field}")))
        })
        .transpose()
}

pub(super) fn local_authority(params: &Value) -> Result<Option<(&str, &str)>, OperationError> {
    let namespace = input_string(params, "namespace", "valueString")?;
    let system = input_string(params, "identifierSystem", "valueUri")?;
    match (namespace, system) {
        (Some(namespace), Some(system))
            if !system.chars().any(char::is_whitespace) && url::Url::parse(system).is_ok() =>
        {
            Ok(Some((namespace, system)))
        }
        (None, None) => Ok(None),
        _ => Err(invalid(
            "Provide both namespace and an absolute identifierSystem URI",
        )),
    }
}

#[async_trait]
impl OperationHandler for Hl7v2ToPatient {
    fn code(&self) -> &str {
        CODE
    }

    fn supports_level(&self, level: OperationLevel, _resource_type: Option<&str>) -> bool {
        level == OperationLevel::System
    }

    async fn handle_system(
        &self,
        _state: &AppState,
        context: &OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if context.is_get() {
            return Err(invalid("Send the ER7 message in a POST Parameters body"));
        }
        let message = input_string(params, "message", "valueString")?
            .ok_or_else(|| invalid("Provide a 'message' parameter containing HL7 v2 ER7"))?;
        let patient = project_patient(message, local_authority(params)?)?;
        Ok(json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "return", "resource": patient},
                {"name": "outcome", "resource": {
                    "resourceType": "OperationOutcome",
                    "issue": [{
                        "severity": "information",
                        "code": "informational",
                        "diagnostics": "Patient projection supports selected fields from PID-3, PID-5, PID-7 and PID-8."
                    }]
                }}
            ]
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str =
        "MSH|^~\\&|REG|CLINIC|FHIR|LOCAL|202612110900||ADT^A08^ADT_A01|synthetic-1|P|2.5.1\r";

    #[test]
    fn projects_pid_with_scoped_identifiers_and_escaped_name() {
        let wire = format!(
            "{HEADER}PID|1||42^^^HOSP&1.2.3&ISO^MR~7^^^LAB^PI||Sample\\F\\Family^Alex^Lee||19920229|F\r"
        );
        let patient = project_patient(&wire, Some(("LAB", "https://example.test/id/lab"))).unwrap();
        assert_eq!(patient["identifier"][0]["system"], "urn:oid:1.2.3");
        assert_eq!(patient["identifier"][0]["value"], "42");
        assert_eq!(
            patient["identifier"][1]["system"],
            "https://example.test/id/lab"
        );
        assert_eq!(patient["name"][0]["family"], "Sample|Family");
        assert_eq!(patient["name"][0]["given"], json!(["Alex", "Lee"]));
        assert_eq!(patient["birthDate"], "1992-02-29");
        assert_eq!(patient["gender"], "female");
        assert_eq!(patient["meta"]["tag"][0]["code"], "SUBSETTED");
    }

    #[test]
    fn rejects_unmapped_or_ambiguous_authority_and_unsupported_messages() {
        let wire = format!("{HEADER}PID|1||42^^^HOSP^MR\r");
        assert!(project_patient(&wire, None).is_err());
        assert!(project_patient(&wire, Some(("LAB", "https://example.test/id/lab"))).is_err());
        let invalid_oid = format!("{HEADER}PID|1||42^^^HOSP&1.99&ISO^MR\r");
        assert!(project_patient(&invalid_oid, None).is_err());
        let wrong_event = wire.replace("ADT^A08", "ADT^A40");
        assert!(project_patient(&wrong_event, Some(("HOSP", "https://example.test/id"))).is_err());
        let second_pid = format!("{wire}PID|1||43^^^HOSP^MR\r");
        assert!(project_patient(&second_pid, Some(("HOSP", "https://example.test/id"))).is_err());
    }
}
