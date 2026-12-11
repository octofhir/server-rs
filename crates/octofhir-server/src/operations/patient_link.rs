//! Confirm reciprocal Patient links through the authorized FHIR transaction path.

use std::sync::Arc;

use async_trait::async_trait;
use axum::{Extension, Json, extract::State, http::HeaderMap, response::IntoResponse};
use octofhir_api::ApiError;
use octofhir_storage::StoredResource;
use serde_json::{Value, json};

use super::{
    OperationContext, OperationDefinition, OperationError, OperationHandler, OperationKind,
    definition::{OperationParameter, ParameterUse},
    handler::OperationLevel,
    params::single_parameter,
};
use crate::server::AppState;

const CODE: &str = "link-patients";

pub(crate) struct PatientLink;

pub(super) fn definition() -> OperationDefinition {
    let parameters = [
        ("left", "Reference"),
        ("right", "Reference"),
        ("leftVersion", "id"),
        ("rightVersion", "id"),
        ("confirmed", "boolean"),
    ];
    OperationDefinition {
        code: CODE.into(),
        url: format!("http://octofhir.org/OperationDefinition/{CODE}"),
        kind: OperationKind::Operation,
        system: false,
        type_level: true,
        instance: false,
        resource: vec!["Patient".into()],
        parameters: parameters
            .into_iter()
            .map(|(name, kind)| OperationParameter {
                name: name.into(),
                use_: ParameterUse::In,
                min: 1,
                max: "1".into(),
                param_type: Some(kind.into()),
                search_type: None,
                target_profile: vec![],
                parts: vec![],
            })
            .collect(),
        affects_state: true,
    }
}

fn is_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
}

fn patient_id<'a>(params: &'a Value, name: &str) -> Result<&'a str, OperationError> {
    single_parameter(params, name)?
        .and_then(|p| p["valueReference"]["reference"].as_str())
        .and_then(|reference| reference.strip_prefix("Patient/"))
        .filter(|id| is_id(id))
        .ok_or_else(|| {
            OperationError::InvalidParameters(format!("{name} requires a local Patient reference"))
        })
}

fn version<'a>(params: &'a Value, name: &str) -> Result<&'a str, OperationError> {
    single_parameter(params, name)?
        .and_then(|p| p["valueId"].as_str())
        .filter(|id| is_id(id))
        .ok_or_else(|| {
            OperationError::InvalidParameters(format!("{name} requires the reviewed version ID"))
        })
}

fn link_entry(mut patient: StoredResource, other: &str) -> Result<(Value, bool), OperationError> {
    if patient.resource["active"] == false
        || patient.resource["link"]
            .as_array()
            .is_some_and(|links| links.iter().any(|link| link["type"] == "replaced-by"))
    {
        return Err(ApiError::conflict("Only active, non-replaced Patients can be linked").into());
    }
    let reference = format!("Patient/{other}");
    if patient.resource.get("link").is_none() {
        patient.resource["link"] = json!([]);
    }
    let links = patient.resource["link"]
        .as_array_mut()
        .ok_or_else(|| ApiError::conflict("Patient link data is not an array"))?;
    let existing = links
        .iter()
        .find(|link| link["other"]["reference"] == reference);
    if existing.is_some_and(|existing| existing["type"] != "seealso") {
        return Err(ApiError::conflict("Patients already have a different link").into());
    }
    let changed = existing.is_none();
    if changed {
        links.push(json!({"other": {"reference": reference}, "type": "seealso"}));
    }
    Ok((
        json!({
            "resource": patient.resource,
            "request": {
                "method": "PUT", "url": format!("Patient/{}", patient.id),
                "ifMatch": format!("W/\"{}\"", patient.version_id)
            }
        }),
        changed,
    ))
}

#[async_trait]
impl OperationHandler for PatientLink {
    fn code(&self) -> &str {
        CODE
    }

    fn supports_level(&self, level: OperationLevel, resource_type: Option<&str>) -> bool {
        level == OperationLevel::Type && resource_type == Some("Patient")
    }

    async fn handle_type(
        &self,
        state: &AppState,
        context: &OperationContext,
        _: &str,
        params: &Value,
    ) -> Result<Value, OperationError> {
        if context.is_get()
            || !single_parameter(params, "confirmed")?.is_some_and(|p| p["valueBoolean"] == true)
        {
            return Err(OperationError::InvalidParameters(
                "Confirm that both records represent the same patient".into(),
            ));
        }
        let left = patient_id(params, "left")?;
        let right = patient_id(params, "right")?;
        if left == right {
            return Err(OperationError::InvalidParameters(
                "Choose two distinct Patients".into(),
            ));
        }
        let (left_patient, right_patient) = tokio::try_join!(
            context.read_primary(state, "Patient", left),
            context.read_primary(state, "Patient", right),
        )?;
        let (Some(left_patient), Some(right_patient)) = (left_patient, right_patient) else {
            return Err(OperationError::NotFound(
                "Both Patients must be available".into(),
            ));
        };
        if left_patient.version_id != version(params, "leftVersion")?
            || right_patient.version_id != version(params, "rightVersion")?
        {
            return Err(ApiError::precondition_failed(
                "Review the current versions of both Patients",
            )
            .into());
        }
        let (left_update, left_changed) = link_entry(left_patient, right)?;
        let (right_update, right_changed) = link_entry(right_patient, left)?;
        if left_changed || right_changed {
            let auth = context
                .auth()
                .cloned()
                .map(Arc::new)
                .unwrap_or_else(|| state.anonymous_auth_context.clone());
            let response = Box::pin(crate::handlers::transaction_handler(
                State(state.clone()),
                Extension(auth),
                HeaderMap::new(),
                Json(json!({"resourceType":"Bundle", "type":"transaction", "entry":[left_update,right_update]})),
            ))
            .await?
            .into_response();
            if !response.status().is_success() {
                return Err(OperationError::Internal(
                    "Patient link transaction failed".into(),
                ));
            }
        }
        Ok(json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "left", "valueReference": {"reference": format!("Patient/{left}")}},
                {"name": "right", "valueReference": {"reference": format!("Patient/{right}")}}
            ]
        }))
    }
}
