//! S3 streaming for native Binary bodies. Object locations are stored separately from FHIR JSON.

use std::time::Duration;

use aws_sigv4::http_request::SignableBody;
use axum::{
    Extension,
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use octofhir_api::{ApiError, OperationOutcome};
use octofhir_storage::{BinaryObject, RawStoredResource};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx_core::{query::query, row::Row};
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
};

use crate::{
    config::BinaryS3Config,
    operations::OperationContext,
    server::AppState,
    storage_providers::{signing, store},
    write::AuthorizedWrite,
};

fn status(code: StatusCode, message: &str) -> ApiError {
    ApiError::issues(
        code,
        OperationOutcome::single("error", "processing", message).issue,
    )
}

fn s3_failure() -> ApiError {
    status(
        StatusCode::BAD_GATEWAY,
        "Binary object storage is unavailable",
    )
}

struct Bucket {
    client: reqwest::Client,
    credentials: aws_credential_types::Credentials,
    region: String,
    url: url::Url,
}

impl Bucket {
    async fn open(state: &AppState, object: &BinaryObject) -> Result<Self, ApiError> {
        let provider = store::resolve(&state.db_pool, &object.provider, &state.egress)
            .await
            .map_err(|_| s3_failure())?;
        let url = provider
            .provider
            .object_url(&object.bucket, &object.key, None)
            .map_err(|_| s3_failure())?;
        state.egress.check_url(&url).map_err(|_| s3_failure())?;
        let credentials = provider.credentials().await.map_err(|_| s3_failure())?;
        let client = state
            .egress
            .client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| s3_failure())?;
        Ok(Self {
            client,
            credentials,
            region: provider.provider.region,
            url,
        })
    }

    async fn send(
        &self,
        builder: reqwest::RequestBuilder,
        payload: SignableBody<'_>,
    ) -> Result<reqwest::Response, ApiError> {
        let mut request = builder.build().map_err(|_| s3_failure())?;
        signing::sign(&mut request, &self.credentials, &self.region, payload)
            .map_err(|_| s3_failure())?;
        self.client.execute(request).await.map_err(|_| s3_failure())
    }
}

pub(crate) fn upload_content_type(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let content_type = value.parse::<mime::Mime>().ok()?;
    (!matches!(
        content_type.essence_str(),
        "application/fhir+json" | "application/json" | "application/json+fhir"
    ))
    .then_some(value)
}

async fn authorize_context(
    state: &AppState,
    context: &OperationContext,
    reference: &str,
) -> Result<(), ApiError> {
    let (kind, id) = reference
        .split_once('/')
        .filter(|(kind, id)| {
            state.resource_type_set.load().contains(*kind) && octofhir_core::validate_id(id).is_ok()
        })
        .ok_or_else(|| {
            ApiError::bad_request("X-Security-Context must identify a local FHIR resource")
        })?;
    if context
        .read(state, kind, id)
        .await
        .map_err(ApiError::from)?
        .is_none()
    {
        return Err(ApiError::not_found(
            "Binary security context is unavailable",
        ));
    }
    Ok(())
}

pub(crate) async fn upload(
    state: AppState,
    context: OperationContext,
    authorization: Option<Extension<AuthorizedWrite>>,
    config: &BinaryS3Config,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    if headers.contains_key("If-None-Exist") || headers.contains_key(header::CONTENT_ENCODING) {
        return Err(ApiError::bad_request(
            "Native Binary upload requires an unconditional, unencoded body",
        ));
    }
    let content_type = upload_content_type(&headers)
        .ok_or_else(|| ApiError::bad_request("Native Binary requires a valid Content-Type"))?;
    let mut metadata = json!({"resourceType": "Binary", "contentType": content_type});
    if let Some(reference) = headers.get("X-Security-Context") {
        let reference = reference
            .to_str()
            .map_err(|_| ApiError::bad_request("Invalid X-Security-Context"))?;
        authorize_context(&state, &context, reference).await?;
        metadata["securityContext"] = json!({"reference": reference});
    }
    let size_hint = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let too_large = || {
        status(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Binary exceeds the configured size limit",
        )
    };
    if size_hint.is_some_and(|size| size > config.max_bytes) {
        return Err(too_large());
    }
    // Spool and hash in bounded chunks. A signed, sized PUT works with S3-compatible servers.
    let mut file = File::from_std(
        tempfile::tempfile().map_err(|_| ApiError::internal("Cannot stage Binary upload"))?,
    );
    let mut body = body.into_data_stream();
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(30), body.next())
        .await
        .map_err(|_| status(StatusCode::REQUEST_TIMEOUT, "Binary upload stalled"))?
    {
        let chunk = chunk.map_err(|_| ApiError::bad_request("Invalid Binary upload body"))?;
        size += chunk.len() as u64;
        if size > config.max_bytes {
            return Err(too_large());
        }
        hash.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|_| ApiError::internal("Cannot stage Binary upload"))?;
    }
    if size_hint.is_some_and(|expected| expected != size) {
        return Err(ApiError::bad_request(
            "Binary upload differs from Content-Length",
        ));
    }
    file.flush()
        .await
        .map_err(|_| ApiError::internal("Cannot flush Binary upload"))?;
    file.rewind()
        .await
        .map_err(|_| ApiError::internal("Cannot read staged Binary upload"))?;
    let mut object = BinaryObject {
        provider: config.provider.clone(),
        bucket: config.bucket.clone(),
        key: format!("binary/{}", uuid::Uuid::new_v4()),
        size: size as i64,
        etag: None,
    };
    let bucket = Bucket::open(&state, &object).await?;
    let uploaded = bucket
        .send(
            bucket
                .client
                .put(bucket.url.clone())
                .header(header::CONTENT_LENGTH, size)
                .header(header::CONTENT_TYPE, content_type)
                .timeout(Duration::from_secs(900))
                .body(file),
            SignableBody::Precomputed(hex::encode(hash.finalize())),
        )
        .await?;
    if uploaded.status() != StatusCode::OK {
        return Err(s3_failure());
    }
    object.etag = uploaded
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // PostgreSQL commits the resource and object association together. Keep the upload
    // on a write error because the transaction outcome can be unknown to this request.
    crate::handlers::create_resource_with_object(
        state,
        "Binary".into(),
        authorization,
        headers,
        metadata,
        Some(object),
    )
    .await
}

pub(crate) async fn find(
    state: &AppState,
    resource: &RawStoredResource,
) -> Result<Option<BinaryObject>, ApiError> {
    let found = query("SELECT provider,bucket,object_key,size,etag FROM binary_objects WHERE binary_id=$1 AND version_id=$2")
        .bind(&resource.id).bind(&resource.version_id).fetch_optional(state.db_pool.as_ref())
        .await.map_err(|_| ApiError::internal("Cannot read Binary object metadata"))?;
    Ok(found.map(|row| BinaryObject {
        provider: row.get("provider"),
        bucket: row.get("bucket"),
        key: row.get("object_key"),
        size: row.get("size"),
        etag: row.get("etag"),
    }))
}

pub(crate) async fn read_context(
    state: &AppState,
    context: &OperationContext,
    resource: &RawStoredResource,
    headers: &mut HeaderMap,
) -> Result<(), ApiError> {
    let metadata: Value = serde_json::from_str(&resource.resource_json)
        .map_err(|_| ApiError::internal("Invalid stored Binary resource"))?;
    if let Some(reference) = metadata["securityContext"]["reference"].as_str() {
        authorize_context(state, context, reference).await?;
        headers.insert(
            "X-Security-Context",
            HeaderValue::from_str(reference)
                .map_err(|_| ApiError::internal("Invalid stored Binary security context"))?,
        );
    }
    Ok(())
}

async fn get_object(
    state: &AppState,
    object: &BinaryObject,
) -> Result<reqwest::Response, ApiError> {
    let bucket = Bucket::open(state, object).await?;
    let mut get = bucket
        .client
        .get(bucket.url.clone())
        .header(header::ACCEPT_ENCODING, "identity");
    if let Some(etag) = &object.etag {
        get = get.header(header::IF_MATCH, etag);
    }
    let download = bucket.send(get, SignableBody::Bytes(&[])).await?;
    if download.status() != StatusCode::OK || download.content_length() != Some(object.size as u64)
    {
        return Err(s3_failure());
    }
    Ok(download)
}

pub(crate) async fn download(
    state: &AppState,
    object: &BinaryObject,
    mut headers: HeaderMap,
    content_type: HeaderValue,
) -> Result<Response, ApiError> {
    let download = get_object(state, object).await?;
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&object.size.to_string())
            .map_err(|_| ApiError::internal("Invalid stored Binary size"))?,
    );
    Ok(crate::binary::native_response(
        headers,
        content_type,
        Body::from_stream(download.bytes_stream()),
    ))
}

pub(crate) async fn download_json(
    state: &AppState,
    object: &BinaryObject,
    mut headers: HeaderMap,
    metadata: &[u8],
) -> Result<Response, ApiError> {
    let metadata = std::str::from_utf8(metadata)
        .map_err(|_| ApiError::internal("Invalid stored Binary JSON"))?
        .trim_end()
        .strip_suffix('}')
        .ok_or_else(|| ApiError::internal("Invalid stored Binary JSON"))?;
    let prefix = format!("{metadata},\"data\":\"");
    let mut download = Box::pin(get_object(state, object).await?.bytes_stream());
    let stream = async_stream::stream! {
        yield Ok::<_, std::io::Error>(axum::body::Bytes::from(prefix));
        let mut pending = Vec::new();
        while let Some(chunk) = download.next().await {
            let Ok(chunk) = chunk else {
                yield Err(std::io::Error::other("Binary object stream interrupted"));
                return;
            };
            pending.extend_from_slice(&chunk);
            let aligned = pending.len() / 3 * 3;
            if aligned != 0 {
                yield Ok(axum::body::Bytes::from(STANDARD.encode(&pending[..aligned])));
                pending.drain(..aligned);
            }
        }
        if !pending.is_empty() {
            yield Ok(axum::body::Bytes::from(STANDARD.encode(&pending)));
        }
        yield Ok(axum::body::Bytes::from_static(b"\"}"));
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/fhir+json; charset=utf-8"),
    );
    let mut response = Response::new(Body::from_stream(stream));
    *response.headers_mut() = headers;
    Ok(response)
}
