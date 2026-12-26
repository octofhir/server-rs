//! Resolve through the same storage traits the server passes to CanonicalManager.
//! Each test uses a new local PostgreSQL instance, never a configured server.
use octofhir_canonical_core::{
    CanonicalManager, FcmConfig, PackageStore, SearchStorage,
    package::{ExtractedPackage, FhirResource},
    resolver::{CanonicalResolver, ResolutionConfig, ResolutionPath},
};
use octofhir_db_postgres::{PostgresPackageStore, migrations};
use serde_json::{Value, json};
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::{PgPool, PgPoolOptions};
use std::{sync::Arc, time::Instant};
use testcontainers::{ImageExt, core::IntoContainerPort, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

const URL: &str = "https://example.org/ValueSet/colors";

async fn fixture() -> (
    testcontainers::ContainerAsync<Postgres>,
    Arc<PostgresPackageStore>,
    CanonicalManager,
) {
    let container = Postgres::default()
        .with_fsync_enabled()
        .with_tag("18-alpine")
        .with_cmd([
            "postgres",
            "-c",
            "shared_preload_libraries=pg_stat_statements",
        ])
        .with_mapped_port(0, 5432.tcp())
        .with_host_config_modifier(|cfg| {
            for binding in cfg
                .port_bindings
                .iter_mut()
                .flat_map(|map| map.values_mut())
                .flatten()
                .flatten()
            {
                binding.host_ip = Some("127.0.0.1".into());
            }
        })
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    migrations::run(&pool, &url).await.unwrap();
    query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .execute(&pool)
        .await
        .unwrap();
    let store = Arc::new(PostgresPackageStore::new(pool));
    let manager =
        CanonicalManager::new_with_storage(FcmConfig::default(), store.clone(), store.clone())
            .await
            .unwrap();
    (container, store, manager)
}

async fn install(
    store: &PostgresPackageStore,
    name: &str,
    version: &str,
    release: &str,
    docs: Vec<Value>,
) {
    let resources = docs
        .into_iter()
        .map(|content| FhirResource {
            resource_type: content["resourceType"].as_str().unwrap().to_owned(),
            id: content["id"].as_str().unwrap().to_owned(),
            url: content["url"].as_str().map(str::to_owned),
            version: content["version"].as_str().map(str::to_owned),
            content,
            file_path: Default::default(),
        })
        .collect();
    let pkg = ExtractedPackage {
        name: name.into(),
        version: version.into(),
        manifest: serde_json::from_value(
            json!({"name":name,"version":version,"fhirVersions":[release]}),
        )
        .unwrap(),
        resources,
        extraction_path: Default::default(),
        raw_bytes: Default::default(),
    };
    store.add_package(&pkg).await.unwrap();
}

#[tokio::test]
async fn reinstall_replaces_manifest_pins_without_merging_versions() {
    let (_container, store, _manager) = fixture().await;
    for dependencies in [
        json!({"base.ig":"1.9.0"}),
        json!({"base.ig":"1.10.0"}),
        json!({}),
    ] {
        let package = ExtractedPackage {
            name: "child.ig".into(),
            version: "1.0.0".into(),
            manifest: serde_json::from_value(json!({
                "name":"child.ig","version":"1.0.0","fhirVersions":["4.0.1"],
                "dependencies":dependencies
            }))
            .unwrap(),
            resources: vec![],
            extraction_path: Default::default(),
            raw_bytes: Default::default(),
        };
        store.add_package(&package).await.unwrap();
        let stored: Value = query_scalar(
            "SELECT manifest_dependencies FROM fcm.packages WHERE name = 'child.ig' AND version = '1.0.0'",
        ).fetch_one(store.pool()).await.unwrap();
        assert_eq!(stored, dependencies);
    }
}

#[tokio::test]
async fn failed_reinstall_keeps_previous_definitions_and_pins() {
    let (_container, store, manager) = fixture().await;
    let old = resource(URL, "1.0.0", "original");
    install(&store, "child.ig", "1.0.0", "4.0.1", vec![old.clone()]).await;
    query(
        "ALTER TABLE fcm.resources ADD CONSTRAINT reject_fixture CHECK (resource_id <> 'rejected')",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let package = ExtractedPackage {
        name: "child.ig".into(),
        version: "1.0.0".into(),
        manifest: serde_json::from_value(json!({
            "name":"child.ig","version":"1.0.0","fhirVersions":["4.0.1"],
            "dependencies":{"other.ig":"1.0.0"}
        }))
        .unwrap(),
        resources: vec![FhirResource {
            resource_type: "ValueSet".into(),
            id: "rejected".into(),
            url: Some(URL.into()),
            version: None,
            content: json!({"resourceType":"ValueSet","id":"rejected","url":URL}),
            file_path: Default::default(),
        }],
        extraction_path: Default::default(),
        raw_bytes: Default::default(),
    };
    assert!(store.add_package(&package).await.is_err());
    let pins: Value =
        query_scalar("SELECT manifest_dependencies FROM fcm.packages WHERE name = 'child.ig'")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(pins, json!({}));
    let found = manager
        .resolve_with_fhir_version(URL, "4.0.1")
        .await
        .unwrap();
    assert_eq!(found.resource.content, old);
}

async fn resource_reads(pool: &PgPool) -> i64 {
    query_scalar("SELECT COALESCE(SUM(calls),0)::bigint FROM pg_stat_statements WHERE query ILIKE '%FROM fcm.resources%' AND query NOT LIKE '%pg_stat_statements%'")
        .fetch_one(pool).await.unwrap()
}

fn resource(url: &str, version: &str, publisher: &str) -> Value {
    json!({"resourceType":"ValueSet","id":"colors","url":url,"version":version,"publisher":publisher,"status":"active"})
}

#[tokio::test]
async fn exact_resolution_preserves_release_priority_and_business_version() {
    let (_container, store, manager) = fixture().await;
    let old = resource(URL, "1.9.0", "old");
    let new = resource(URL, "1.10.0", "Équipe 文");
    install(
        &store,
        "r4.test",
        "1.0.0",
        "4.0.1",
        vec![old.clone(), new.clone()],
    )
    .await;
    let r5 = resource(URL, "2.0.0", "R5");
    install(&store, "r5.test", "1.0.0", "5.0.0", vec![r5.clone()]).await;
    let before = resource_reads(store.pool()).await;
    let hit = manager
        .resolve_with_fhir_version(URL, "5.0.0")
        .await
        .unwrap();
    assert_eq!(hit.resource.content, r5);
    assert_eq!(resource_reads(store.pool()).await - before, 1);
    let before = resource_reads(store.pool()).await;
    let hit = manager
        .resolve_with_fhir_version(URL, "4.0.1")
        .await
        .unwrap();
    assert_eq!(hit.resource.content, new);
    assert_eq!(hit.metadata.version.as_deref(), Some("1.10.0"));
    assert_eq!(hit.metadata.publisher.as_deref(), Some("Équipe 文"));
    assert_eq!(resource_reads(store.pool()).await - before, 2);
    assert!(
        manager
            .resolve_with_fhir_version(URL, "4.3.0")
            .await
            .is_err()
    );
    assert_eq!(manager.resolve(URL).await.unwrap().resource.content, r5);
    store
        .set_package_priority("r4.test", "1.0.0", 10)
        .await
        .unwrap();
    let hit = manager.resolve(URL).await.unwrap();
    assert_eq!(hit.package_info.name, "r4.test");
    assert_eq!(hit.resource.content, new);
    for expected in [old, new] {
        let key = format!("{URL}|{}", expected["version"].as_str().unwrap());
        let hit = manager.resolve(&key).await.unwrap();
        assert_eq!(hit.resource.content, expected);
    }
    assert!(manager.resolve(&format!("{URL}|7.0.0")).await.is_err());
    let index = PackageStore::find_resource(store.as_ref(), URL)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.get_resource(&index).await.unwrap().content,
        hit.resource.content
    );
    store.pool().close().await;
}

#[tokio::test]
async fn exact_lookup_prefers_case_then_priority_and_preserves_fallbacks() {
    let (_container, store, manager) = fixture().await;
    let lower = resource(&URL.to_lowercase(), "9.0.0", "lower");
    let exact = resource(URL, "1.0.0", "exact");
    install(&store, "lower.test", "1.0.0", "4.0.1", vec![lower]).await;
    install(&store, "exact.test", "1.0.0", "4.0.1", vec![exact.clone()]).await;
    store
        .set_package_priority("lower.test", "1.0.0", 5)
        .await
        .unwrap();
    let before = resource_reads(store.pool()).await;
    let hit = manager.resolve(URL).await.unwrap();
    assert_eq!(hit.resource.content, exact);
    assert_eq!(resource_reads(store.pool()).await - before, 1);
    let folded = store
        .find_resource_with_content(&URL.to_uppercase(), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(folded.0.package_name, "lower.test");
    assert_eq!(folded.1.content["publisher"], "lower");
    let fallback = manager.resolve(&format!("{URL}/2.0.0")).await.unwrap();
    assert!(matches!(
        fallback.resolution_path,
        ResolutionPath::VersionFallback { .. }
    ));
    assert_eq!(fallback.resource.content, exact);
    let config = ResolutionConfig {
        enable_fuzzy_matching: true,
        ..Default::default()
    };
    let resolver = CanonicalResolver::with_config(store.clone(), config).await;
    let fuzzy = resolver.resolve(&format!("{URL}x")).await.unwrap();
    assert!(matches!(
        fuzzy.resolution_path,
        ResolutionPath::FuzzyMatch { .. }
    ));
    assert_eq!(fuzzy.resource.content, exact);
    store.pool().close().await;
}

#[tokio::test]
async fn tied_versions_refetch_only_the_winning_row_and_reject_replacements() {
    use octofhir_canonical_core::error::{FcmError, StorageError};
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_container, store, manager) = fixture().await;
    for (version, business, label) in [
        ("1.9.0", "2.0.0", "earlier"),
        ("1.10.0", "2.0.0", "winner"),
        ("3.0.0", "2.0.0-beta.1", "prerelease"),
    ] {
        install(
            &store,
            "ties.test",
            version,
            "4.0.1",
            vec![resource(URL, business, label)],
        )
        .await;
    }
    let result = manager.resolve(URL).await.unwrap();
    assert_eq!(result.package_info.version, "1.10.0");
    assert_eq!(result.resource.content["publisher"], "winner");

    // The only connection is returned between the two statements. Replace
    // the winner at precisely that point, just as a reinstall would do.
    let armed = AtomicBool::new(true);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_release(move |conn, _| {
            let replace = armed.swap(false, Ordering::Relaxed);
            Box::pin(async move {
                if replace {
                    query(
                        r#"
                        WITH prior AS (
                            DELETE FROM fcm.resources WHERE package_version = '1.10.0'
                            RETURNING *
                        )
                        INSERT INTO fcm.resources (
                            resource_type, resource_id, url, version, package_name,
                            package_version, fhir_version, content_hash, content
                        )
                        SELECT resource_type, resource_id, url, version, package_name,
                               package_version, fhir_version, content_hash,
                               jsonb_set(content, '{publisher}', '"replacement"')
                        FROM prior
                        "#,
                    )
                    .execute(conn)
                    .await?;
                }
                Ok(true)
            })
        })
        .connect_lazy_with((*store.pool().connect_options()).clone());
    let racing = PostgresPackageStore::new(pool);
    let error = racing
        .find_resource_with_content(URL, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        FcmError::Storage(StorageError::ResourceNotFound { .. })
    ));
    let result = manager.resolve(URL).await.unwrap();
    assert_eq!(result.resource.content["publisher"], "replacement");
    assert_eq!(result.metadata.publisher.as_deref(), Some("replacement"));
    racing.pool().close().await;
    store.pool().close().await;
}

#[tokio::test]
#[ignore = "manual local PostgreSQL benchmark"]
async fn measure_default_manager_reads() {
    let (_container, store, manager) = fixture().await;
    let docs: Vec<_> = (0..211)
        .map(|i| {
            let mut doc = resource(&format!("{URL}/{i}"), "1.0.0", "example");
            doc["id"] = json!(format!("colors-{i}"));
            doc["description"] = json!("x".repeat(4096));
            doc
        })
        .collect();
    install(&store, "bench.test", "1.0.0", "4.0.1", docs.clone()).await;
    let mut samples = Vec::new();
    for round in 0..=10 {
        let before = resource_reads(store.pool()).await;
        let start = Instant::now();
        for expected in &docs {
            let hit = manager
                .resolve(expected["url"].as_str().unwrap())
                .await
                .unwrap();
            assert_eq!(hit.resource.content, *expected);
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        let reads = resource_reads(store.pool()).await - before;
        if round != 0 {
            samples.push(elapsed);
        }
        println!("round {round}, reads {reads}, {elapsed:.3} ms");
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "median per 211 resources {:.3} ms",
        (samples[4] + samples[5]) / 2.
    );
    store.pool().close().await;
}

#[tokio::test]
async fn required_binding_respects_fhir_release_and_explicit_code_system_version() {
    use octofhir_fhir_model::terminology::TerminologyProvider;
    use octofhir_search::{HybridTerminologyProvider, TerminologyConfig};
    let (_container, store, manager) = fixture().await;
    let manager = Arc::new(manager);
    let vs = "http://hl7.org/fhir/ValueSet/encounter-status";
    let cs = "http://hl7.org/fhir/encounter-status";
    let releases = [
        ("4.0.1", "finished", "completed"),
        ("5.0.0", "completed", "finished"),
    ];
    for (version, code, _) in releases {
        let docs = vec![
            json!({
                "resourceType": "ValueSet", "id": "encounter-status", "url": vs,
                "version": version, "compose": {"include": [{"system": cs}]}
            }),
            json!({
                "resourceType": "CodeSystem", "id": "encounter-status", "url": cs,
                "version": version, "content": "complete", "concept": [{"code": code}]
            }),
        ];
        install(&store, "example.core", version, version, docs).await;
    }

    // Business versions of an included system are independent of the FHIR release.
    let pinned = "https://example.org/ValueSet/pinned";
    let system = "https://example.org/CodeSystem/status";
    for (version, code) in [("1.0.0", "old"), ("2.0.0", "new")] {
        let docs = vec![
            json!({
                "resourceType": "ValueSet", "id": "pinned", "url": pinned,
                "version": version, "compose": {"include": [{"system": system, "version": "1.0.0"}]}
            }),
            json!({
                "resourceType": "CodeSystem", "id": "status", "url": system,
                "version": version, "content": "complete", "concept": [{"code": code}]
            }),
        ];
        install(&store, "example.status", version, "4.0.1", docs).await;
    }
    let config = TerminologyConfig {
        server_url: "http://127.0.0.1:1".into(),
        ..Default::default()
    };
    for (release, valid, invalid) in releases {
        let provider =
            HybridTerminologyProvider::for_release(manager.clone(), &config, release).unwrap();
        for url in [format!("{vs}|{release}"), vs.to_owned()] {
            for (code, expected) in [(valid, true), (invalid, false), (valid, true)] {
                let result = provider
                    .validate_code_vs(&url, None, code, None)
                    .await
                    .unwrap();
                assert!(result.message.is_none(), "{:?}", result.message);
                assert_eq!(result.result, expected, "{release} {url} {code}");
            }
        }
    }
    let provider = HybridTerminologyProvider::for_release(manager, &config, "4.0.1").unwrap();
    let expansion = provider.expand_valueset(pinned, None).await.unwrap();
    assert_eq!(expansion.contains.len(), 1);
    assert_eq!(expansion.contains[0].code, "old");
    assert_eq!(expansion.contains[0].system.as_deref(), Some(system));
}
