//! Installed-guide review against one synthetic Patient and a disposable PostgreSQL.
use std::{sync::Arc, time::Duration};

use octofhir_config::ConfigurationManager;
use octofhir_server::{
    AppConfig, PostgresStorageConfig, build_app,
    config::{AdminUserConfig, PackageSpec},
};
use reqwest::{Client, Response, StatusCode, header::CACHE_CONTROL};
use serde_json::{Value, json};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use testcontainers::{ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

const PROFILE: &str = "https://example.org/StructureDefinition/ReviewPatient";
const BASE: &str = "https://example.org/StructureDefinition/BasePatient";
const PRIVATE_VALUE: &str = "private-impact-example-427";

async fn guides(pool: &PgPool) {
    // Only the pinned dependency changes the rule. Resolving both roots
    // against the newest installed dependency would hide the regression.
    for (version, min) in [("1.0.0", 0), ("2.0.0", 1)] {
        for (name, url, base, pins) in [
            (
                "example.base",
                BASE,
                "http://hl7.org/fhir/StructureDefinition/Patient",
                json!({"hl7.fhir.r4.core":"4.0.1"}),
            ),
            (
                "example.review",
                PROFILE,
                BASE,
                json!({"example.base":version}),
            ),
        ] {
            let id = url.rsplit('/').next().unwrap();
            let mut elements = vec![json!({"id":"Patient","path":"Patient"})];
            if url == BASE {
                elements.push(json!({"id":"Patient.name","path":"Patient.name","min":min}));
            }
            let definition = json!({
                "resourceType":"StructureDefinition", "id":id, "url":url,
                "name":id, "version":version, "status":"active", "kind":"resource",
                "type":"Patient", "derivation":"constraint", "abstract":false,
                "baseDefinition":base, "differential":{"element":elements}
            });
            query(
                "INSERT INTO fcm.packages
                (name,version,fhir_version,manifest_hash,resource_count,manifest_dependencies)
                VALUES ($1,$2,'4.0.1',$3,1,$4)",
            )
            .bind(name)
            .bind(version)
            .bind(format!("{name}@{version}"))
            .bind(pins)
            .execute(pool)
            .await
            .unwrap();
            query(
                "INSERT INTO fcm.resources
                (resource_type,resource_id,url,version,package_name,package_version,
                 fhir_version,content_hash,content)
                VALUES ('StructureDefinition',$1,$2,$3,$4,$3,'4.0.1',$5,$6)",
            )
            .bind(id)
            .bind(url)
            .bind(version)
            .bind(name)
            .bind(format!("{id}@{version}"))
            .bind(definition)
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

async fn token(client: &Client, base: &str, scope: &str) -> String {
    let response = client
        .post(format!("{base}/auth/token"))
        .form(&[
            ("grant_type", "password"),
            ("client_id", "octofhir-ui"),
            ("username", "admin"),
            ("password", "isolated-test-password"),
            ("scope", scope),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_owned()
}

async fn report(response: Response, expected: StatusCode) -> Value {
    assert_eq!(response.status(), expected);
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let body: Value = response.json().await.unwrap();
    assert!(!body.to_string().contains(PRIVATE_VALUE));
    assert!(body.get("versions").is_none());
    body
}

#[test]
fn only_broad_admin_can_review_pinned_guides_against_stored_snapshots() {
    // Keep the server setup future off the small test harness stack.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(scenario()));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn scenario() {
    let postgres = Postgres::default()
        .with_tag("18-alpine")
        .start()
        .await
        .unwrap();
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let database = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut config = AppConfig::default();
    assert!(!config.packages.impact_enabled);
    config.packages.impact_enabled = true;
    config.storage.postgres = Some(PostgresStorageConfig {
        url: Some(database.clone()),
        pool_size: 10,
        connect_timeout_ms: 30000,
        ..Default::default()
    });
    config.packages.load = vec![PackageSpec::Table {
        id: Some("hl7.fhir.r4.core".into()),
        version: Some("4.0.1".into()),
        path: None,
        url: Some("https://hl7.org/fhir/R4/hl7.fhir.r4.core.tgz".into()),
    }];
    config.server.base_url = Some(base.clone());
    config.auth.issuer = base.clone();
    config.bootstrap.admin_user = Some(AdminUserConfig {
        username: "admin".into(),
        password: "isolated-test-password".into(),
        email: None,
        fhir_user: None,
    });
    let manager = Arc::new(ConfigurationManager::builder().build().await.unwrap());
    let app = build_app(&config, manager).await.unwrap();
    let pool = PgPool::connect(&database).await.unwrap();
    guides(&pool).await;
    pool.close().await;
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new();
    let admin = token(&client, &base, "user/*.cruds").await;
    let limited = token(&client, &base, "user/Patient.rs").await;
    let patient = client
        .post(format!("{base}/fhir/Patient"))
        .bearer_auth(&admin)
        .json(
            &json!({"resourceType":"Patient","active":true,"identifier":[{"value":PRIVATE_VALUE}]}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(patient.status(), StatusCode::CREATED);
    let patient: Value = patient.json().await.unwrap();
    let id = patient["id"].as_str().unwrap();

    let endpoint = format!("{base}/api/packages/impact");
    let request = json!({"old":"example.review@1.0.0","new":"example.review@2.0.0",
        "resourceType":"Patient","profile":PROFILE,"limit":10});
    let start = || client.post(&endpoint).json(&request);
    assert_eq!(
        start().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        start().bearer_auth(&limited).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let queued = report(
        start().bearer_auth(&admin).send().await.unwrap(),
        StatusCode::ACCEPTED,
    )
    .await;
    assert_eq!(queued["status"], "queued");
    let status = format!("{endpoint}/{}", queued["id"].as_str().unwrap());
    assert_eq!(
        client
            .get(&status)
            .bearer_auth(&limited)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let completed = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let body = report(
                client
                    .get(&status)
                    .bearer_auth(&admin)
                    .send()
                    .await
                    .unwrap(),
                StatusCode::OK,
            )
            .await;
            match body["status"].as_str() {
                Some("queued" | "running") => tokio::time::sleep(Duration::from_millis(100)).await,
                Some("completed") => break body,
                _ => panic!("Package review failed: {body}"),
            }
        }
    })
    .await
    .expect("review did not complete");
    assert_eq!(completed["summary"]["total"], 1, "{completed}");
    assert_eq!(completed["summary"]["previouslyValid"], 1);
    assert_eq!(completed["summary"]["newlyInvalid"], 1);
    assert_eq!(completed["summary"]["unresolved"], 0);
    assert_eq!(completed["truncated"], false);
    let affected = completed["affected"].as_array().unwrap();
    assert_eq!(affected.len(), 1);
    assert_eq!(affected[0]["id"], id);
    assert_eq!(affected[0]["status"], "newly_invalid");
    let issues = affected[0]["issues"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|i| i["path"] == json!(["Patient", "name"])),
        "{issues:?}"
    );
    for issue in issues {
        assert!(
            issue
                .as_object()
                .unwrap()
                .keys()
                .all(|k| matches!(k.as_str(), "side" | "code" | "path"))
        );
    }

    // The original report must not be returned after the reviewed snapshot changes.
    let updated = client.put(format!("{base}/fhir/Patient/{id}")).bearer_auth(&admin)
        .json(&json!({"resourceType":"Patient","id":id,"active":true,"name":[{"family":PRIVATE_VALUE}]}))
        .send().await.unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let stale = client
        .get(&status)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(!stale.text().await.unwrap().contains(PRIVATE_VALUE));
    server.abort();
}
