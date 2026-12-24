use std::path::Path;

use super::*;
use crate::operations::bulk::NdjsonWriter;
use serde_json::json;
use wiremock::matchers::{method, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MIB: usize = 1024 * 1024;

fn bucket(endpoint: &str, credentials: Credentials) -> ExportBucket {
    ExportBucket {
        egress: Arc::new(crate::egress::EgressPolicy::new(true, &[]).unwrap()),
        provider: serde_json::from_value(json!({
            "id": "test", "endpoint": endpoint, "allowHttp": true
        }))
        .unwrap(),
        credentials,
        bucket: "exports".into(),
        client: Client::builder().no_proxy().build().unwrap(),
        parts: Arc::new(Semaphore::new(upload::CONCURRENCY)),
    }
}

async fn writer(server: &MockServer, dir: &Path) -> NdjsonWriter {
    let bucket = bucket(
        &server.uri(),
        Credentials::new("test", "test-secret", None, None, "test"),
    );
    NdjsonWriter::for_destination(dir, Uuid::new_v4(), 1, Some(bucket))
        .await
        .unwrap()
}

async fn multipart(server: &MockServer, completion: &str) {
    Mock::given(method("POST")).and(query_param("uploads", ""))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<InitiateMultipartUploadResult><UploadId>a+/=</UploadId></InitiateMultipartUploadResult>"))
        .expect(1).mount(server).await;
    for number in 1..=2 {
        Mock::given(method("PUT"))
            .and(query_param("uploadId", "a+/="))
            .and(query_param("partNumber", number.to_string()))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", format!("\"part-{number}\""))
                    .set_delay(Duration::from_millis(if number == 1 { 100 } else { 0 })),
            )
            .expect(1)
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(query_param("uploadId", "a+/="))
        .respond_with(ResponseTemplate::new(200).set_body_string(completion))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn export_rotates_from_single_put_to_ordered_multipart_without_staging() {
    let server = MockServer::start().await;
    multipart(
        &server,
        "<CompleteMultipartUploadResult><ETag>ok</ETag></CompleteMultipartUploadResult>",
    )
    .await;
    Mock::given(method("PUT"))
        .and(wiremock::matchers::body_string("小\n"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut w = writer(&server, dir.path()).await;
    let job_dir = w.job_dir();
    w.write_raw("Patient", "小").await.unwrap();
    let line = "x".repeat(8 * MIB + 3);
    w.write_raw("Patient", &line).await.unwrap();
    let files = w.finish().await.unwrap();
    assert_eq!(files["Patient"].len(), 2);
    assert!(!job_dir.exists());
    let requests = server.received_requests().await.unwrap();
    let part = |n: &str| {
        requests
            .iter()
            .find(|r| {
                r.url
                    .query_pairs()
                    .any(|(k, v)| k == "partNumber" && v == n)
            })
            .unwrap()
    };
    assert_eq!(part("1").body, line.as_bytes()[..8 * MIB]);
    assert_eq!(part("2").body, b"xxx\n");
    let xml = requests
        .iter()
        .find(|r| r.body.starts_with(b"<CompleteMultipartUpload>"))
        .unwrap();
    let body = std::str::from_utf8(&xml.body).unwrap();
    assert!(body.find("part-1").unwrap() < body.find("part-2").unwrap());
}

#[tokio::test]
async fn embedded_completion_error_aborts_instead_of_publishing() {
    let server = MockServer::start().await;
    multipart(&server, "<Error><Code>InternalError</Code></Error>").await;
    Mock::given(method("DELETE"))
        .and(query_param("uploadId", "a+/="))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut w = writer(&server, dir.path()).await;
    w.write_raw("Patient", &"x".repeat(8 * MIB)).await.unwrap();
    assert!(w.finish().await.is_err());
    tokio::time::timeout(Duration::from_secs(3), async {
        while !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method == Method::DELETE)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn exact_part_size_including_newline_uses_one_put() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(wiremock::matchers::query_param_is_missing("uploadId"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut w = writer(&server, dir.path()).await;
    w.write_raw("Patient", &"x".repeat(8 * MIB - 1))
        .await
        .unwrap();
    w.finish().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body.len(), 8 * MIB);
    assert_eq!(requests[0].body.last(), Some(&b'\n'));
}

#[tokio::test]
async fn cancelling_an_open_file_waits_for_the_part_then_aborts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<Result><UploadId>abandoned</UploadId></Result>"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(query_param("partNumber", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "one")
                .set_delay(Duration::from_millis(50)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let aborted = Arc::new(tokio::sync::Notify::new());
    let signal = aborted.clone();
    Mock::given(method("DELETE"))
        .and(query_param("uploadId", "abandoned"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(204)
        })
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut w = writer(&server, dir.path()).await;
    w.write_raw("Patient", &"x".repeat(8 * MIB)).await.unwrap();
    assert!(w.take_closed().is_empty());
    drop(w);
    tokio::time::timeout(Duration::from_secs(3), aborted.notified())
        .await
        .unwrap();
}

/// Exercise the real SigV4 and multipart XML protocol against a local RustFS.
/// The test owns a unique prefix and does not create or empty the bucket.
#[tokio::test]
#[ignore = "requires local RustFS with the octofhir-export bucket and RUSTFS_* credentials"]
async fn rustfs_streamed_export_round_trip() {
    let port: u16 = std::env::var("RUSTFS_PORT")
        .unwrap_or_else(|_| "9000".into())
        .parse()
        .unwrap();
    let endpoint = format!("http://127.0.0.1:{port}");
    let test_bucket = || {
        let credentials = Credentials::new(
            std::env::var("RUSTFS_ACCESS_KEY").unwrap(),
            std::env::var("RUSTFS_SECRET_KEY").unwrap(),
            None,
            None,
            "rustfs-test",
        );
        let mut b = bucket(&endpoint, credentials);
        b.bucket = "octofhir-export".into();
        b
    };
    let dir = tempfile::tempdir().unwrap();
    let job = Uuid::new_v4();
    let mut writer = NdjsonWriter::for_destination(dir.path(), job, 1, Some(test_bucket()))
        .await
        .unwrap();
    let resources = [
        json!({"resourceType":"Patient","id":"one","name":[{"family":"Иванов"}]}),
        json!({"resourceType":"Patient","id":"two","text":{"status":"generated","div":"x".repeat(17*MIB)}}),
    ];
    writer.write_resources("Patient", &resources).await.unwrap();
    let files = writer.finish().await.unwrap();
    let reader = test_bucket();
    assert_eq!(files["Patient"].len(), resources.len());
    for ((path, count), resource) in files["Patient"].iter().zip(resources) {
        assert_eq!(*count, 1);
        assert!(!path.exists());
        let name = path.file_name().unwrap().to_str().unwrap();
        let response = reader.get(job, name, Method::GET).await.unwrap().unwrap();
        assert_eq!(response.bytes().await.unwrap(), format!("{resource}\n"));
    }
    reader.delete_job(job).await.unwrap();
}
