use std::sync::Arc;

use octofhir_config::ConfigurationManager;
use octofhir_server::{AppConfig, PostgresStorageConfig, build_app};
use serde_json::Value;
use testcontainers::{ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

// Exercise the HTTP media type and response contracts in a single session.
#[tokio::test]
async fn json_acceptance_and_response_contracts() {
    let postgres = Postgres::default()
        .with_tag("18-alpine")
        .start()
        .await
        .expect("start postgres container");
    let port = postgres.get_host_port_ipv4(5432).await.expect("get port");

    let mut config = AppConfig::default();
    config.storage.postgres = Some(PostgresStorageConfig {
        url: Some(format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
        )),
        pool_size: 5,
        connect_timeout_ms: 10000,
        ..Default::default()
    });
    config.auth.policy.anonymous_access = true;
    let config_manager = Arc::new(
        ConfigurationManager::builder()
            .build()
            .await
            .expect("build config manager"),
    );
    let app = build_app(&config, config_manager).await.expect("build app");

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().unwrap();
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
    let base = format!("http://{addr}");
    let fhir_base = format!("{base}/fhir");

    let resp = client
        .get(format!("{base}/healthz"))
        .header("accept", "application/json")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");

    let payload = serde_json::json!({
        "resourceType":"Patient",
        "active": true,
        "name": [{"family": "Subset", "given": ["Test"]}],
        "birthDate": "1990-01-01",
        "telecom": [{"system": "phone", "value": "+10000000000"}]
    });

    let create_resp = client
        .post(format!("{fhir_base}/Patient"))
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let location = create_resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let created: Value = create_resp.json().await.unwrap();
    let id = created["id"].as_str().unwrap();
    // Location is built from the configured base URL, not the test listener
    assert!(
        location.contains(&format!("/fhir/Patient/{id}/_history/")),
        "unexpected location header: {location}"
    );

    let resp = client
        .get(format!("{fhir_base}/Patient/{id}?_elements=name,birthDate"))
        .header("accept", "application/fhir+json")
        .send()
        .await
        .unwrap();

    assert!(resp.status().is_success());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["resourceType"], "Patient");
    assert_eq!(body["id"], id);
    assert!(body.get("name").is_some());
    assert!(body.get("birthDate").is_some());
    assert!(body.get("telecom").is_none());

    let tags = body["meta"]["tag"].as_array().cloned().unwrap_or_default();
    assert!(
        tags.iter().any(|tag| {
            tag["system"] == "http://terminology.hl7.org/CodeSystem/v3-ObservationValue"
                && tag["code"] == "SUBSETTED"
        }),
        "expected SUBSETTED tag in meta"
    );

    let payload = serde_json::json!({
        "resourceType":"Patient",
        "name": [{"family": "Prefer"}]
    });

    let resp = client
        .post(format!("{fhir_base}/Patient"))
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("prefer", "respond-async, RETURN=OperationOutcome")
        .json(&payload)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["resourceType"], "OperationOutcome");

    tx.send(()).unwrap();
    server.await.unwrap();
}
