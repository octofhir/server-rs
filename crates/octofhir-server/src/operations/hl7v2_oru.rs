//! Built-in projection of a single-patient HL7 v2.5.1 ORU^R01 result message.

use octofhir_hl7v2::wire::{Decimal, Message, Presence, Segment, Value as WireValue};
use serde_json::{Number, Value, json};
use uuid::Uuid;

use super::OperationError;
use super::hl7v2_patient::{component, invalid, issuer_system, scalar};

fn required(value: WireValue<'_>, path: &str) -> Result<String, OperationError> {
    scalar(value, path)?
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("{path} is required for ORU conversion")))
}

fn coded(value: WireValue<'_>, path: &str) -> Result<Value, OperationError> {
    let code = required(value.child(1), path)?;
    let mut coding = json!({"code": code});
    if let Some(display) = scalar(value.child(2), path)? {
        coding["display"] = json!(display);
    }
    if let Some(system) = scalar(value.child(3), path)? {
        match system.as_str() {
            "LN" => coding["system"] = json!("http://loinc.org"),
            "SCT" => coding["system"] = json!("http://snomed.info/sct"),
            _ if url::Url::parse(&system).is_ok() => coding["system"] = json!(system),
            _ => {}
        }
    }
    Ok(json!({"coding": [coding]}))
}

fn fhir_date_time(value: WireValue<'_>, path: &str) -> Result<Option<String>, OperationError> {
    if value.presence() != Presence::Value {
        return Ok(None);
    }
    let date = value
        .date_time()
        .map_err(|_| invalid(format!("{path} must be a valid HL7 v2 date/time")))?;
    let mut fhir = format!("{:04}", date.year());
    if let Some(month) = date.month() {
        fhir.push_str(&format!("-{month:02}"));
    }
    if let Some(day) = date.day() {
        fhir.push_str(&format!("-{day:02}"));
    }
    if let Some(hour) = date.hour() {
        let (Some(minute), Some(second), Some(offset)) =
            (date.minute(), date.second(), date.offset_minutes())
        else {
            return Err(invalid(format!("{path} requires seconds and a UTC offset")));
        };
        fhir.push_str(&format!("T{hour:02}:{minute:02}:{second:02}"));
        if let Some(fraction) = date.fraction_digits() {
            fhir.push('.');
            fhir.push_str(std::str::from_utf8(fraction).expect("date parser checks digits"));
        }
        let sign = if offset < 0 { '-' } else { '+' };
        let offset = offset.unsigned_abs();
        fhir.push_str(&format!("{sign}{:02}:{:02}", offset / 60, offset % 60));
    }
    Ok(Some(fhir))
}

fn quantity(value: WireValue<'_>, unit: WireValue<'_>) -> Result<Value, OperationError> {
    let decimal = value
        .decimal()
        .map_err(|_| invalid("OBX-5 must be numeric for NM"))?;
    let digits = std::str::from_utf8(decimal.integer_digits()).expect("decimal contains ASCII");
    let digits = digits.trim_start_matches('0');
    let mut spelling = if decimal.sign() == Some(b'-') {
        "-".to_owned()
    } else {
        String::new()
    };
    spelling.push_str(if digits.is_empty() { "0" } else { digits });
    if let Some(fraction) = decimal
        .fraction_digits()
        .filter(|digits| !digits.is_empty())
    {
        spelling.push('.');
        spelling.push_str(std::str::from_utf8(fraction).expect("decimal contains ASCII"));
    }
    let number = spelling
        .parse::<Number>()
        .map_err(|_| invalid("OBX-5 is outside the supported FHIR decimal range"))?;
    if !Decimal::parse(number.to_string().as_bytes())
        .is_ok_and(|encoded| encoded.numeric_cmp(&decimal).is_eq())
    {
        return Err(invalid(
            "OBX-5 cannot be represented as an exact FHIR decimal",
        ));
    }
    let mut quantity = json!({"value": number});
    let code = scalar(unit.child(1), "OBX-6.1")?;
    let display = scalar(unit.child(2), "OBX-6.2")?;
    if let Some(label) = display.as_ref().or(code.as_ref()) {
        quantity["unit"] = json!(label);
    }
    if let Some(code) = code
        && scalar(unit.child(3), "OBX-6.3")?.as_deref() == Some("UCUM")
    {
        quantity["system"] = json!("http://unitsofmeasure.org");
        quantity["code"] = json!(code);
    }
    Ok(quantity)
}

fn observation(segment: Segment<'_>, subject: &Value) -> Result<Value, OperationError> {
    let status = match required(component(segment.field(11), 1, 1), "OBX-11")?.as_str() {
        "F" => "final",
        "P" => "preliminary",
        "C" => "corrected",
        _ => {
            return Err(invalid(
                "Built-in ORU conversion supports F, P and C in OBX-11",
            ));
        }
    };
    let mut resource = json!({
        "resourceType": "Observation",
        "status": status,
        "code": coded(segment.field(3).child(1), "OBX-3")?,
        "subject": subject,
    });
    let value = segment.field(5);
    if value.child_count() != 1 || value.presence() != Presence::Value {
        return Err(invalid(
            "Built-in ORU conversion requires one OBX-5 value per OBX",
        ));
    }
    let value = value.child(1);
    let (field, value) = match required(component(segment.field(2), 1, 1), "OBX-2")?.as_str() {
        "NM" => ("valueQuantity", quantity(value, segment.field(6).child(1))?),
        "ST" | "TX" => ("valueString", json!(required(value, "OBX-5")?)),
        "CE" | "CWE" => ("valueCodeableConcept", coded(value, "OBX-5")?),
        _ => {
            return Err(invalid(
                "Built-in ORU conversion supports NM, ST, TX, CE and CWE in OBX-2",
            ));
        }
    };
    resource[field] = value;
    if let Some(date) = fhir_date_time(component(segment.field(14), 1, 1), "OBX-14")? {
        resource["effectiveDateTime"] = json!(date);
    }
    Ok(resource)
}

fn finish_report(mut report: Value, results: Vec<Value>) -> Result<Value, OperationError> {
    if results.is_empty() {
        return Err(invalid("Every OBR must be followed by at least one OBX"));
    }
    report["result"] = json!(results);
    Ok(json!({"fullUrl": format!("urn:uuid:{}", Uuid::new_v4()), "resource": report}))
}

pub(super) fn project(
    message: &Message,
    authority: Option<(&str, &str)>,
) -> Result<Value, OperationError> {
    let msh = message
        .segment_named(b"MSH", 1)
        .ok_or_else(|| invalid("Missing MSH"))?;
    if scalar(component(msh.field(9), 1, 1), "MSH-9.1")?.as_deref() != Some("ORU")
        || scalar(component(msh.field(9), 1, 2), "MSH-9.2")?.as_deref() != Some("R01")
        || scalar(component(msh.field(12), 1, 1), "MSH-12.1")?.as_deref() != Some("2.5.1")
    {
        return Err(invalid(
            "The built-in Bundle mapping requires ORU^R01 in HL7 v2.5.1",
        ));
    }
    let pid = message
        .segment_named(b"PID", 1)
        .filter(|_| message.segment_named(b"PID", 2).is_none())
        .ok_or_else(|| invalid("Built-in ORU conversion requires one PID segment"))?;
    if pid.field(3).child_count() != 1 {
        return Err(invalid(
            "Built-in ORU conversion requires one PID-3 identifier",
        ));
    }
    let issuer = pid.field(3).child(1);
    let subject = json!({
        "type": "Patient",
        "identifier": {
            "system": issuer_system(issuer, authority)?,
            "value": required(issuer.child(1), "PID-3.1")?
        }
    });
    let mut report = None;
    let mut results = Vec::new();
    let mut entries = Vec::new();
    for segment in message.segments() {
        match segment.id() {
            b"OBR" => {
                if segment.occurrence() < pid.occurrence() {
                    return Err(invalid("PID must precede the first OBR"));
                }
                if let Some(previous) = report.take() {
                    entries.push(finish_report(previous, std::mem::take(&mut results))?);
                }
                let status = match required(component(segment.field(25), 1, 1), "OBR-25")?.as_str()
                {
                    "F" => "final",
                    "P" => "preliminary",
                    "C" => "corrected",
                    _ => {
                        return Err(invalid(
                            "Built-in ORU conversion supports F, P and C in OBR-25",
                        ));
                    }
                };
                let mut next = json!({
                    "resourceType": "DiagnosticReport", "status": status,
                    "code": coded(segment.field(4).child(1), "OBR-4")?,
                    "subject": subject,
                });
                if let Some(date) = fhir_date_time(component(segment.field(7), 1, 1), "OBR-7")? {
                    next["effectiveDateTime"] = json!(date);
                }
                report = Some(next);
            }
            b"OBX" => {
                if report.is_none() {
                    return Err(invalid("An OBX must follow its OBR"));
                }
                let observation = observation(segment, &subject)?;
                let full_url = format!("urn:uuid:{}", Uuid::new_v4());
                results.push(json!({"reference": full_url}));
                entries.push(json!({"fullUrl": full_url, "resource": observation}));
            }
            b"SPM" | b"SAC" => {
                return Err(invalid("Use a StructureMap for specimen-level results"));
            }
            _ => {}
        }
    }
    entries.push(finish_report(
        report.ok_or_else(|| invalid("At least one OBR is required"))?,
        results,
    )?);
    Ok(json!({"resourceType": "Bundle", "type": "collection", "entry": entries}))
}
