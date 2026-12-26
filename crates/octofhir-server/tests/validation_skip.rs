//! Integration tests for X-Skip-Validation header support.
//!
//! These tests verify that validation can be skipped when:
//! 1. The X-Skip-Validation header is present and set to "true"
//! 2. The allow_skip_validation config option is enabled
//!
//! Tests also verify that the feature is disabled by default for security.

use axum::http::StatusCode;
use octofhir_config::ConfigurationManager;
use octofhir_server::{AppConfig, PostgresStorageConfig, build_app};
use serde_json::json;
use std::sync::Arc;
use testcontainers::{ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

#[tokio::test]
async fn validation_skip_requires_both_configuration_and_header() {
    let postgres = Postgres::default()
        .with_tag("18-alpine")
        .start()
        .await
        .expect("start postgres container");
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let mut config = AppConfig::default();
    assert!(!config.validation.allow_skip_validation);
    config.storage.postgres = Some(PostgresStorageConfig {
        url: Some(format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
        )),
        pool_size: 5,
        connect_timeout_ms: 10000,
        idle_timeout_ms: Some(60000),
        ..Default::default()
    });
    config.auth.policy.anonymous_access = true;
    check_writes(&config).await;
    config.validation.allow_skip_validation = true;
    check_writes(&config).await;
}

async fn check_writes(config: &AppConfig) {
    let manager = Arc::new(ConfigurationManager::builder().build().await.unwrap());
    let app = build_app(config, manager).await.expect("build app");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/fhir/Patient", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    for request_skip in [false, true] {
        let expected = (request_skip && config.validation.allow_skip_validation).then_some("true");
        let patient = json!({"resourceType":"Patient", "active":true, "name":[{"family":"Doe"}]});
        let mut request = client
            .post(&base)
            .header("accept", "application/fhir+json")
            .header("content-type", "application/fhir+json");
        if request_skip {
            request = request.header("X-Skip-Validation", "true");
        }
        let created = request.json(&patient).send().await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(
            created
                .headers()
                .get("X-Validation-Skipped")
                .map(|v| v.to_str().unwrap()),
            expected,
            "POST enabled={} header={request_skip}",
            config.validation.allow_skip_validation
        );

        // Switch the request flag for PUT to catch accidental reuse of the POST decision.
        let body: serde_json::Value = created.json().await.unwrap();
        let id = body["id"].as_str().unwrap();
        let mut update = client
            .put(format!("{base}/{id}"))
            .header("accept", "application/fhir+json")
            .header("content-type", "application/fhir+json");
        if !request_skip {
            update = update.header("X-Skip-Validation", "true");
        }
        let result = update.json(&json!({
            "resourceType":"Patient","id":id,"active":false,"name":[{"family":"Doe","given":["Jane"]}]
        })).send().await.unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(
            result
                .headers()
                .get("X-Validation-Skipped")
                .map(|v| v.to_str().unwrap()),
            (!request_skip && config.validation.allow_skip_validation).then_some("true"),
            "PUT enabled={} header={}",
            config.validation.allow_skip_validation,
            !request_skip
        );
    }
    tx.send(()).unwrap();
    server.await.unwrap();
}
