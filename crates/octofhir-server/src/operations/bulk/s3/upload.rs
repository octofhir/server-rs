//! Bounded S3 output. Only a completed object may enter the manifest.
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

use aws_sigv4::http_request::SignableBody;
use reqwest::{StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use super::ExportBucket;
use crate::operations::bulk::NDJSON_CONTENT_TYPE;

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(900);
const PART_SIZE: usize = 8 * 1024 * 1024;
pub(super) const CONCURRENCY: usize = 2;

#[derive(Deserialize)]
struct Initiated {
    #[serde(rename = "UploadId")]
    id: String,
}

#[derive(Deserialize)]
enum Completion {
    CompleteMultipartUploadResult {
        #[serde(rename = "ETag")]
        etag: String,
    },
}

pub(in crate::operations::bulk) struct ObjectUpload {
    bucket: Arc<ExportBucket>,
    url: Url,
    buffer: Vec<u8>,
    multipart: Option<Multipart>,
}

impl ExportBucket {
    async fn upload_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        self.parts
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "S3 upload stopped".into())
    }
}

impl ObjectUpload {
    pub(in crate::operations::bulk) fn new(bucket: Arc<ExportBucket>, url: Url) -> Self {
        Self {
            bucket,
            url,
            buffer: Vec::new(),
            multipart: None,
        }
    }

    pub(in crate::operations::bulk) async fn write_all(
        &mut self,
        mut bytes: &[u8],
    ) -> Result<(), String> {
        while !bytes.is_empty() {
            // Delay initiation until we know a single PUT is insufficient.
            if self.buffer.len() == PART_SIZE {
                if self.multipart.is_none() {
                    self.multipart =
                        Some(Multipart::start(self.bucket.clone(), self.url.clone()).await?);
                }
                let upload = self.multipart.as_mut().expect("initiated upload");
                upload.push(std::mem::take(&mut self.buffer)).await?;
            }
            let n = bytes.len().min(PART_SIZE - self.buffer.len());
            self.buffer.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        Ok(())
    }

    pub(in crate::operations::bulk) async fn finish(self) -> Result<(), String> {
        if let Some(mut upload) = self.multipart {
            upload.push(self.buffer).await?;
            return upload.complete().await;
        }
        let _permit = self.bucket.upload_permit().await?;
        let hash = hex::encode(Sha256::digest(&self.buffer));
        let request = self
            .bucket
            .client
            .put(self.url)
            .timeout(UPLOAD_TIMEOUT)
            .header(header::CONTENT_TYPE, NDJSON_CONTENT_TYPE)
            .body(self.buffer);
        let response = self
            .bucket
            .send(request, SignableBody::Precomputed(hash))
            .await?;
        super::expect_status(&response, "PUT", StatusCode::OK)
    }
}

struct Multipart {
    bucket: Arc<ExportBucket>,
    url: Url,
    pending: JoinSet<Result<(usize, String), String>>,
    parts: Vec<(usize, String)>,
    completed: bool,
}

impl Multipart {
    async fn start(bucket: Arc<ExportBucket>, mut url: Url) -> Result<Self, String> {
        let _permit = bucket.upload_permit().await?;
        let request = bucket
            .client
            .post(url.clone())
            .query(&[("uploads", "")])
            .header(header::CONTENT_TYPE, NDJSON_CONTENT_TYPE);
        let response = bucket.send(request, SignableBody::Bytes(&[])).await?;
        super::expect_status(&response, "initiate", StatusCode::OK)?;
        let xml = response
            .bytes()
            .await
            .map_err(|_| "Cannot read S3 upload ID")?;
        let initiated: Initiated = quick_xml::de::from_reader(xml.as_ref())
            .map_err(|_| "Invalid S3 initiation response")?;
        if initiated.id.is_empty() {
            return Err("Missing S3 upload ID".into());
        }
        url.query_pairs_mut().append_pair("uploadId", &initiated.id);
        Ok(Self {
            bucket,
            url,
            pending: JoinSet::new(),
            parts: Vec::new(),
            completed: false,
        })
    }

    async fn collect_one(&mut self) -> Result<(), String> {
        let part = self
            .pending
            .join_next()
            .await
            .ok_or("Missing S3 part")?
            .map_err(|_| "S3 part task failed")??;
        self.parts.push(part);
        Ok(())
    }

    async fn push(&mut self, body: Vec<u8>) -> Result<(), String> {
        if self.pending.len() >= CONCURRENCY {
            self.collect_one().await?;
        }
        let number = self.parts.len() + self.pending.len() + 1;
        if number > 10_000 {
            return Err("S3 part limit exceeded; lower max_resources_per_file".into());
        }
        let bucket = self.bucket.clone();
        let permit = bucket.upload_permit().await?;
        let mut url = self.url.clone();
        url.query_pairs_mut()
            .append_pair("partNumber", &number.to_string());
        self.pending.spawn(async move {
            let _permit = permit;
            let hash = hex::encode(Sha256::digest(&body));
            let request = bucket.client.put(url).timeout(UPLOAD_TIMEOUT).body(body);
            let response = bucket
                .send(request, SignableBody::Precomputed(hash))
                .await?;
            super::expect_status(&response, "upload part", StatusCode::OK)?;
            let tag = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .ok_or("Missing S3 part ETag")?;
            Ok((number, tag.to_owned()))
        });
        Ok(())
    }

    async fn complete(&mut self) -> Result<(), String> {
        while !self.pending.is_empty() {
            self.collect_one().await?;
        }
        self.parts.sort_unstable_by_key(|part| part.0);
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (number, tag) in &self.parts {
            write!(
                xml,
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                quick_xml::escape::escape(tag.as_str())
            )
            .expect("write to string");
        }
        xml.push_str("</CompleteMultipartUpload>");
        let hash = hex::encode(Sha256::digest(xml.as_bytes()));
        let _permit = self.bucket.upload_permit().await?;
        let request = self
            .bucket
            .client
            .post(self.url.clone())
            .header(header::CONTENT_TYPE, "application/xml")
            .body(xml);
        let response = self
            .bucket
            .send(request, SignableBody::Precomputed(hash))
            .await?;
        super::expect_status(&response, "complete", StatusCode::OK)?;
        // S3 can report a failed completion in the body of an HTTP 200 response.
        let xml = response
            .bytes()
            .await
            .map_err(|_| "Cannot read S3 completion")?;
        let Completion::CompleteMultipartUploadResult { etag } =
            quick_xml::de::from_reader(xml.as_ref())
                .map_err(|_| "S3 did not confirm multipart completion")?;
        if etag.is_empty() {
            return Err("Missing completed S3 ETag".into());
        }
        self.completed = true;
        Ok(())
    }
}

impl Drop for Multipart {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // Also runs when the job future is cancelled during a database read.
        let mut pending = std::mem::take(&mut self.pending);
        let bucket = self.bucket.clone();
        let url = self.url.clone();
        tokio::spawn(async move {
            while pending.join_next().await.is_some() {}
            let result = bucket
                .send(bucket.client.delete(url), SignableBody::Bytes(&[]))
                .await;
            if !matches!(result, Ok(r) if r.status().is_success() || r.status() == StatusCode::NOT_FOUND)
            {
                tracing::warn!("Failed to abort bulk export S3 multipart upload");
            }
        });
    }
}
