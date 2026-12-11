//! Map a single HL7 v2 ER7 message to a FHIR resource.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use octofhir_api::ApiError;
use octofhir_hl7v2::wire::{Message, ParseOptions, Presence, Value as WireValue};
use serde_json::{Value, json};

use super::definition::{OperationParameter, ParameterUse};
use super::fml::TransformOperation;
use super::handler::OperationLevel;
use super::hl7v2_oru;
use super::hl7v2_patient::{Hl7v2ToPatient, input_string, local_authority};
use super::params::single_parameter;
use super::{
    OperationContext, OperationDefinition, OperationError, OperationHandler, OperationKind,
};
use crate::{config::Hl7v2Route, server::AppState};

const CODE: &str = "hl7v2-convert";
const MODEL: &str = "Hl7v2Message";
const MODEL_URL: &str = "http://octofhir.org/StructureDefinition/Hl7v2Message";

pub(crate) struct Hl7v2Convert {
    transform: Arc<TransformOperation>,
}

impl Hl7v2Convert {
    pub(crate) fn new(transform: Arc<TransformOperation>) -> Self {
        Self { transform }
    }
}

pub(crate) fn definition() -> OperationDefinition {
    let parameters = [
        ("message", ParameterUse::In, 1, "string"),
        ("source", ParameterUse::In, 0, "canonical"),
        ("srcMap", ParameterUse::In, 0, "string"),
        ("auto", ParameterUse::In, 0, "boolean"),
        ("target", ParameterUse::In, 0, "code"),
        ("namespace", ParameterUse::In, 0, "string"),
        ("identifierSystem", ParameterUse::In, 0, "uri"),
        ("return", ParameterUse::Out, 1, "Resource"),
        ("mapping", ParameterUse::Out, 0, "canonical"),
        ("outcome", ParameterUse::Out, 0, "OperationOutcome"),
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

fn logical_model() -> Value {
    let mut elements = vec![json!({"id": MODEL, "path": MODEL, "min": 0, "max": "*"})];
    for (name, kind, min, max) in [
        ("element", "BackboneElement", 0, "*"),
        ("element.path", "string", 1, "1"),
        ("element.occurrence", "positiveInt", 1, "1"),
        ("element.repetition", "positiveInt", 1, "1"),
        ("element.presence", "code", 1, "1"),
        ("element.raw", "string", 0, "1"),
        ("element.value", "string", 0, "1"),
    ] {
        let path = format!("{MODEL}.{name}");
        elements.push(json!({
            "id": path, "path": path, "min": min, "max": max, "type": [{"code": kind}],
        }));
    }
    json!({
        "resourceType": "StructureDefinition",
        "url": MODEL_URL,
        "name": MODEL,
        "status": "active",
        "kind": "logical",
        "abstract": false,
        "type": MODEL,
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Element",
        "derivation": "specialization",
        "snapshot": {"element": elements},
    })
}

fn scalar(value: WireValue<'_>, path: String, occurrence: usize, repetition: usize) -> Value {
    let presence = match value.presence() {
        Presence::Value => "value",
        Presence::Empty => "empty",
        Presence::Null => "null",
        Presence::Missing => unreachable!("only indexed wire elements are projected"),
    };
    let mut element = json!({
        "path": path, "occurrence": occurrence, "repetition": repetition, "presence": presence,
    });
    if let Some(raw) = value.raw().and_then(|raw| std::str::from_utf8(raw).ok()) {
        element["raw"] = json!(raw);
    }
    if presence == "value"
        && let Ok(decoded) = value.decode()
        && let Ok(decoded) = std::str::from_utf8(&decoded)
    {
        element["value"] = json!(decoded);
    }
    element
}

fn parse_er7(wire: &str) -> Result<Message, OperationError> {
    Message::parse_with_options(
        wire.as_bytes(),
        ParseOptions {
            compatible_line_endings: true,
            max_nodes: 16_384,
            ..ParseOptions::default()
        },
    )
    .map_err(|_| {
        OperationError::InvalidParameters(
            "'message' must contain one valid HL7 v2 ER7 message within the parser limits".into(),
        )
    })
}

fn route_for<'a>(
    message: &Message,
    routes: &'a [Hl7v2Route],
) -> Result<&'a Hl7v2Route, OperationError> {
    let invalid_header = || {
        OperationError::InvalidParameters(
            "Automatic mapping requires MSH-9.1, MSH-9.2 and MSH-12.1".into(),
        )
    };
    let msh = message
        .segment_named(b"MSH", 1)
        .ok_or_else(invalid_header)?;
    let header_value = |field: usize, component: usize| {
        let field = msh.field(field);
        let component = field.child(1).child(component);
        let leaf = component.child(1);
        if field.child_count() != 1
            || component.child_count() != 1
            || leaf.presence() != Presence::Value
        {
            return Err(invalid_header());
        }
        leaf.raw()
            .and_then(|value| std::str::from_utf8(value).ok())
            .ok_or_else(invalid_header)
    };
    let key = (
        header_value(9, 1)?,
        header_value(9, 2)?,
        header_value(12, 1)?,
    );
    routes
        .iter()
        .find(|route| route.key() == key)
        .ok_or_else(|| {
            ApiError::unprocessable_entity(
                "No automatic HL7 v2 mapping matches this message type, trigger event and version",
                None,
            )
            .into()
        })
}

fn er7_input(message: &Message) -> Value {
    let mut elements = Vec::new();
    let mut occurrences = HashMap::new();
    for segment in message.segments() {
        let occurrence = occurrences.entry(segment.id()).or_insert(0);
        *occurrence += 1;
        let name = std::str::from_utf8(segment.id()).expect("the parser accepts ASCII segment IDs");
        for field_number in 1..=segment.field_count() {
            let field = segment.field(field_number);
            let path = format!("{name}-{field_number}");
            // MSH-1 and MSH-2 are scalar delimiter declarations.
            if field.child_count() == 0 {
                elements.push(scalar(field, format!("{path}.1.1"), *occurrence, 1));
                continue;
            }
            for repetition in 1..=field.child_count() {
                let values = field.child(repetition);
                for component in 1..=values.child_count() {
                    let parts = values.child(component);
                    for subcomponent in 1..=parts.child_count() {
                        elements.push(scalar(
                            parts.child(subcomponent),
                            format!("{path}.{component}.{subcomponent}"),
                            *occurrence,
                            repetition,
                        ));
                    }
                }
            }
        }
    }
    json!({"element": elements})
}

#[async_trait]
impl OperationHandler for Hl7v2Convert {
    fn code(&self) -> &str {
        CODE
    }

    fn supports_level(&self, level: OperationLevel, _resource_type: Option<&str>) -> bool {
        level == OperationLevel::System
    }

    async fn handle_system(
        &self,
        state: &AppState,
        context: &OperationContext,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if context.is_get() {
            return Err(OperationError::InvalidParameters(
                "Send the ER7 message in a POST Parameters body".into(),
            ));
        }
        let mut target = input_string(params, "target", "valueCode")?;
        let mut source = input_string(params, "source", "valueCanonical")?;
        let inline = input_string(params, "srcMap", "valueString")?;
        let auto = single_parameter(params, "auto")?
            .map(|parameter| {
                parameter["valueBoolean"].as_bool().ok_or_else(|| {
                    OperationError::InvalidParameters("'auto' must be a boolean".into())
                })
            })
            .transpose()?
            .unwrap_or(false);
        if auto && (source.is_some() || inline.is_some()) {
            return Err(OperationError::InvalidParameters(
                "Automatic mapping cannot be combined with source or srcMap".into(),
            ));
        }
        if !auto
            && source.is_none()
            && inline.is_none()
            && target.is_none_or(|name| name == "Patient")
        {
            return Hl7v2ToPatient.handle_system(state, context, params).await;
        }
        if !auto && source.is_none() && inline.is_none() && target == Some("Bundle") {
            let wire = input_string(params, "message", "valueString")?.ok_or_else(|| {
                OperationError::InvalidParameters("Provide a message containing HL7 v2 ER7".into())
            })?;
            let bundle = hl7v2_oru::project(&parse_er7(wire)?, local_authority(params)?)?;
            return Ok(json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "return", "resource": bundle},
                    {"name": "outcome", "resource": {
                        "resourceType": "OperationOutcome",
                        "issue": [{
                            "severity": "information", "code": "informational",
                            "diagnostics": "Built-in ORU conversion projects selected PID, OBR and OBX fields."
                        }]
                    }}
                ]
            }));
        }
        if input_string(params, "namespace", "valueString")?.is_some()
            || input_string(params, "identifierSystem", "valueUri")?.is_some()
        {
            return Err(OperationError::InvalidParameters(
                "namespace and identifierSystem apply only to built-in mappings".into(),
            ));
        }
        let message = input_string(params, "message", "valueString")?.ok_or_else(|| {
            OperationError::InvalidParameters("Provide a message containing HL7 v2 ER7".into())
        })?;
        let message = parse_er7(message)?;
        if auto {
            let route = route_for(&message, &state.config.hl7v2.routes)?;
            if let Some(expected) = target
                && route.target != expected
            {
                return Err(OperationError::InvalidParameters(format!(
                    "Expected {expected}, but the automatic route targets {}",
                    route.target
                )));
            }
            source = Some(&route.source);
            target = Some(&route.target);
        }
        let map = match (source, inline) {
            (Some(canonical), None) => json!({"name": "source", "valueCanonical": canonical}),
            (None, Some(fml)) => json!({"name": "srcMap", "valueString": fml}),
            _ => {
                return Err(OperationError::InvalidParameters(
                    "Choose either source or srcMap to map to the requested target".into(),
                ));
            }
        };
        let content = er7_input(&message);
        let transform_params = json!({
            "resourceType": "Parameters",
            "parameter": [
                map,
                {"name": "model", "resource": logical_model()},
                {"name": "content", "valueString": content.to_string()}
            ]
        });
        let (resource, warnings) = self
            .transform
            .transform_to_fhir(state, context, &transform_params)
            .await?;
        if let Some(target) = target
            && resource["resourceType"] != target
        {
            return Err(OperationError::InvalidParameters(format!(
                "Expected {target}, but the map produced {}",
                resource["resourceType"].as_str().unwrap_or_default()
            )));
        }
        let mut parameters = vec![json!({"name": "return", "resource": resource})];
        if auto {
            parameters.push(json!({"name": "mapping", "valueCanonical": source}));
        }
        if !warnings.is_empty() {
            let issues: Vec<_> = warnings
                .into_iter()
                .map(|warning| {
                    json!({"severity": "warning", "code": "processing", "diagnostics": warning})
                })
                .collect();
            parameters.push(json!({
                "name": "outcome",
                "resource": {"resourceType": "OperationOutcome", "issue": issues}
            }));
        }
        Ok(json!({"resourceType": "Parameters", "parameter": parameters}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_wire_positions_repetitions_and_presence() {
        let message = parse_er7(concat!(
            "MSH|^~\\&|REG|CLINIC|FHIR|LOCAL|202612110900||ADT^A08|demo-1|P|2.5.1\n",
            "ZXX|a~b^c||\"\"\n",
            "ZXX|x\\F\\y\n",
        ))
        .unwrap();
        let input = er7_input(&message);
        let elements = input["element"].as_array().unwrap();
        let at = |path: &str, occurrence: usize, repetition: usize| {
            elements
                .iter()
                .find(|element| {
                    element["path"] == path
                        && element["occurrence"] == occurrence
                        && element["repetition"] == repetition
                })
                .unwrap()
        };
        assert_eq!(at("MSH-1.1.1", 1, 1)["value"], "|");
        assert_eq!(at("MSH-10.1.1", 1, 1)["value"], "demo-1");
        assert_eq!(at("ZXX-1.2.1", 1, 2)["value"], "c");
        assert_eq!(at("ZXX-2.1.1", 1, 1)["presence"], "empty");
        assert_eq!(at("ZXX-3.1.1", 1, 1)["presence"], "null");
        assert_eq!(at("ZXX-1.1.1", 2, 1)["value"], "x|y");
    }

    #[test]
    fn routes_using_wire_delimiters_event_and_version() {
        let message = parse_er7(
            "MSH*%~\\&*REG*CLINIC*FHIR*LOCAL*202612110900**ADT%A08%ADT_A01*demo-1*P*2.5.1\r",
        )
        .unwrap();
        let correct = Hl7v2Route {
            message_type: "ADT".into(),
            trigger_event: "A08".into(),
            version: "2.5.1".into(),
            source: "https://example.test/StructureMap/Er7ToBasic|1.0".into(),
            target: "Basic".into(),
        };
        let other = Hl7v2Route {
            version: "2.5".into(),
            ..correct.clone()
        };
        let routes = [other, correct];
        assert!(route_for(&message, &routes[..1]).is_err());
        assert_eq!(
            route_for(&message, &routes).unwrap().source,
            routes[1].source
        );
    }
}
