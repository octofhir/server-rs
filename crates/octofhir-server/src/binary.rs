use std::collections::HashMap;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use mime::Mime;
use octofhir_api::{ApiError, OperationOutcome};
use serde::Deserialize;

pub(crate) struct NativeBinary {
    pub(crate) content_type: HeaderValue,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BinaryPayload {
    content_type: Option<String>,
    data: Option<String>,
}

struct MediaRange {
    media: Mime,
    quality: f32,
}

type Preference = (f32, u8, usize);

pub(crate) fn is_read_path(path: &str) -> bool {
    let Some(path) = path.strip_prefix("/fhir/Binary/") else {
        return false;
    };
    let mut segments = path.split('/');
    let Some(id) = segments.next() else {
        return false;
    };
    if id.is_empty() || id == "_history" || id.starts_with('$') {
        return false;
    }
    match segments.next() {
        None => true,
        Some("_history") => {
            segments.next().is_some_and(|version| !version.is_empty()) && segments.next().is_none()
        }
        _ => false,
    }
}

pub(crate) fn negotiate(
    resource_json: &str,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    external: bool,
) -> Result<Option<NativeBinary>, ApiError> {
    if let Some(format) = params.get("_format") {
        let fhir_json = format.parse::<Mime>().is_ok_and(|media| {
            matches!(
                media.essence_str(),
                "application/fhir+json" | "application/json" | "application/json+fhir"
            )
        });
        return if format.eq_ignore_ascii_case("json") || fhir_json {
            Ok(None)
        } else {
            Err(not_acceptable())
        };
    }
    // Preserve the existing JSON response for clients with no media preference.
    if !headers.contains_key(header::ACCEPT) {
        return Ok(None);
    }

    let ranges = media_ranges(headers);
    let fhir = preference(&ranges, |range| match range.essence_str() {
        "application/fhir+json" | "application/json+fhir" => Some(3),
        "application/json" => Some(2),
        "application/*" => Some(1),
        "*/*" => Some(0),
        _ => None,
    });
    let mut payload: BinaryPayload = serde_json::from_str(resource_json)
        .map_err(|_| ApiError::internal("Invalid stored Binary resource"))?;
    if external && payload.data.is_none() {
        payload.data = Some(String::new());
    }
    if let Some((content_type, data)) = payload.content_type.zip(payload.data)
        && let Ok(media) = content_type.parse::<Mime>()
    {
        let native = preference(&ranges, |range| native_specificity(range, &media));
        let names_media_type = ranges
            .iter()
            .any(|range| range.quality > 0.0 && range.media.type_() != mime::STAR);
        if let Some(native) = native
            && fhir.is_none_or(|fhir| {
                native > fhir || (native == fhir && fhir.1 < 3 && names_media_type)
            })
        {
            let content_type = HeaderValue::from_str(&content_type)
                .map_err(|_| ApiError::internal("Invalid stored Binary contentType"))?;
            return Ok(Some(NativeBinary { content_type, data }));
        }
    }

    fhir.map(|_| None).ok_or_else(not_acceptable)
}

fn media_ranges(headers: &HeaderMap) -> Vec<MediaRange> {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| {
            let mut quoted = false;
            let mut escaped = false;
            value.split(move |character| {
                if escaped {
                    escaped = false;
                    return false;
                }
                escaped = quoted && character == '\\';
                if character == '"' {
                    quoted = !quoted;
                }
                character == ',' && !quoted
            })
        })
        .filter_map(|value| {
            let media: Mime = value.trim().parse().ok()?;
            let quality = match media.get_param("q") {
                Some(q) => q.as_str().parse().ok()?,
                None => 1.0,
            };
            (0.0..=1.0)
                .contains(&quality)
                .then_some(MediaRange { media, quality })
        })
        .collect()
}

fn preference(ranges: &[MediaRange], matches: impl Fn(&Mime) -> Option<u8>) -> Option<Preference> {
    let ((specificity, params), quality) = ranges
        .iter()
        .filter_map(|range| {
            let specificity = matches(&range.media)?;
            let params = range
                .media
                .params()
                .take_while(|(name, _)| *name != "q")
                .count();
            Some(((specificity, params), range.quality))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))?;
    (quality > 0.0).then_some((quality, specificity, params))
}

fn native_specificity(range: &Mime, media: &Mime) -> Option<u8> {
    if !range
        .params()
        .take_while(|(name, _)| *name != "q")
        .all(|(name, value)| media.get_param(name) == Some(value))
    {
        return None;
    }
    match range.essence_str() {
        "application/fhir+json"
        | "application/json+fhir"
        | "application/fhir+xml"
        | "application/xml+fhir"
        | "application/fhir+turtle" => None,
        "*/*" => Some(0),
        _ if range.type_() == media.type_() && range.subtype() == mime::STAR => Some(1),
        _ if range.essence_str() == media.essence_str() => Some(3),
        "application/json" if media.suffix() == Some(mime::JSON) => Some(2),
        "application/xml" | "text/xml"
            if media.suffix() == Some(mime::XML)
                || matches!(media.essence_str(), "application/xml" | "text/xml") =>
        {
            Some(2)
        }
        _ => None,
    }
}

fn not_acceptable() -> ApiError {
    ApiError::issues(
        StatusCode::NOT_ACCEPTABLE,
        OperationOutcome::single(
            "error",
            "not-supported",
            "Request a supported FHIR JSON format or the Binary's contentType",
        )
        .issue,
    )
}

/// Marks a payload whose declared content type must survive FHIR JSON normalization.
#[derive(Clone)]
pub(crate) struct NativeBinaryResponse;

impl NativeBinary {
    pub(crate) fn into_response(mut self, headers: HeaderMap) -> Result<Response, ApiError> {
        self.data
            .retain(|character| !character.is_ascii_whitespace());
        let bytes = STANDARD
            .decode(self.data)
            .map_err(|_| ApiError::internal("Invalid base64 in stored Binary data"))?;
        Ok(native_response(
            headers,
            self.content_type,
            Body::from(bytes),
        ))
    }
}

pub(crate) fn native_response(
    headers: HeaderMap,
    content_type: HeaderValue,
    body: Body,
) -> Response {
    let mut response = Response::new(body);
    *response.headers_mut() = headers;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // A Binary can contain user-authored HTML or SVG. Its scripts run with an opaque origin.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; \
                 style-src 'unsafe-inline'; img-src data:; frame-src 'self'; \
                 base-uri 'none'; form-action 'none'",
        ),
    );
    response.extensions_mut().insert(NativeBinaryResponse);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn representation(content_type: &str, accept: &str) -> Result<Option<NativeBinary>, ApiError> {
        let resource = json!({"contentType": content_type, "data": "PGgxPng8L2gxPg=="});
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, accept.parse().unwrap());
        negotiate(&resource.to_string(), &headers, &HashMap::new(), false)
    }

    #[test]
    fn only_instance_reads_negotiate_binary_content() {
        for path in [
            "/fhir/Binary/workspace",
            "/fhir/Binary/workspace/_history/1",
        ] {
            assert!(is_read_path(path));
        }
        for path in [
            "/fhir/Binary",
            "/fhir/Binary/_history",
            "/fhir/Binary/$validate",
            "/fhir/Binary/workspace/_history",
            "/fhir/Binary/workspace/$validate",
            "/fhir/DocumentReference/workspace",
        ] {
            assert!(!is_read_path(path));
        }
    }

    #[test]
    fn accepts_native_types_and_generic_json_or_xml() {
        for (content_type, accept) in [
            ("text/html; charset=utf-8", "text/html"),
            ("application/pdf", "application/pdf"),
            ("image/png", "image/*"),
            ("application/vnd.sample+json", "application/json"),
            ("application/vnd.sample+xml", "text/xml"),
        ] {
            assert_eq!(
                representation(content_type, accept)
                    .unwrap()
                    .unwrap()
                    .content_type,
                content_type
            );
        }
    }

    #[test]
    fn honors_explicit_fhir_json_and_accept_quality() {
        for accept in [
            "application/fhir+json",
            "text/html;q=0.5, application/fhir+json",
            "text/html;q=0, */*;q=0.9",
            "application/json",
            "*/*",
        ] {
            assert!(representation("text/html", accept).unwrap().is_none());
        }
        assert!(
            representation("text/html", "application/fhir+json;q=0.5, text/html")
                .unwrap()
                .is_some()
        );
        assert!(
            representation("application/fhir+json", "application/fhir+json")
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            representation("image/png", "application/pdf"),
            Err(error) if error.status_code() == StatusCode::NOT_ACCEPTABLE
        ));
    }

    #[tokio::test]
    async fn format_overrides_accept_and_native_response_preserves_bytes() {
        let resource = r#"{"contentType":"application/octet-stream","data":"AAH/\n/g=="}"#;
        let headers = HeaderMap::from_iter([(
            header::ACCEPT,
            HeaderValue::from_static("application/octet-stream"),
        )]);
        let params = HashMap::from([("_format".into(), "application/json".into())]);
        assert!(
            negotiate(resource, &headers, &params, false)
                .unwrap()
                .is_none()
        );

        let response = negotiate(resource, &headers, &HashMap::new(), false)
            .unwrap()
            .unwrap()
            .into_response(HeaderMap::new())
            .unwrap();
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let body = axum::body::to_bytes(response.into_body(), 4).await.unwrap();
        assert_eq!(body.as_ref(), &[0, 1, 255, 254]);
    }
}
