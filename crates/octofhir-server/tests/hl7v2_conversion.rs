use std::sync::Arc;

use octofhir_config::ConfigurationManager;
use octofhir_hl7v2::{ack, mllp::transport, wire::Message};
use octofhir_server::{
    AppConfig, PostgresStorageConfig, build_app,
    config::{BackendClientConfig, Hl7v2MllpConfig, Hl7v2MllpTarget, Hl7v2Route, PackageSpec},
};
use serde_json::{Value, json};
use testcontainers::{ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

const MAP_URL: &str = "https://example.test/StructureMap/Er7ToBasic";
const ADT: &str = concat!(
    "MSH|^~\\&|REG|CLINIC|FHIR|LOCAL|202612110900||ADT^A08^ADT_A01|demo-1|P|2.5.1\r",
    "PID|1||demo-42^^^HOSP&1.2.3&ISO^MR||Sample^Alex||19920229|F\r",
);
const MAP: &str = r#"
/// url = 'https://example.test/StructureMap/Er7ToBasic'
/// name = 'Er7ToBasic'
/// version = '1.0'
uses "http://octofhir.org/StructureDefinition/Hl7v2Message" alias Hl7v2Message as source
uses "http://hl7.org/fhir/StructureDefinition/Basic" alias Basic as target

group Main(source src : Hl7v2Message, target tgt : Basic) {
  src -> tgt.code = create('CodeableConcept') as code then {
    src -> code.text = 'HL7 v2 message' "set-text";
  } "set-code";
  src.element as item where path = 'MSH-10.1.1' then {
    item.value as value -> tgt.id = value "set-id";
  } "message-id";
}
"#;

#[test]
fn hl7v2_conversion_selects_configured_mapping_and_checks_target() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(scenario()))
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn scenario() {
    let postgres = Postgres::default()
        .with_fsync_enabled()
        .with_tag("18-alpine")
        .start()
        .await
        .unwrap();
    let port = postgres.get_host_port_ipv4(5432).await.unwrap();
    let maps = tempfile::tempdir().unwrap();
    std::fs::write(maps.path().join("example.fml"), MAP).unwrap();

    let mut config = AppConfig::default();
    config.fhir.version = "R4".into();
    config.storage.postgres = Some(PostgresStorageConfig {
        url: Some(format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
        )),
        ..Default::default()
    });
    config.packages.load = vec![PackageSpec::Table {
        id: Some("hl7.fhir.r4.core".into()),
        version: Some("4.0.1".into()),
        path: None,
        url: Some("https://hl7.org/fhir/R4/hl7.fhir.r4.core.tgz".into()),
    }];
    config.auth.policy.anonymous_access = true;
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mllp_addr = reserved.local_addr().unwrap();
    config.bootstrap.backend_client = Some(BackendClientConfig {
        client_id: "hl7v2-test".into(),
        client_secret: Some("isolated-hl7v2-test-secret".into()),
        name: None,
        description: None,
        scopes: vec!["system/Bundle.crs".into()],
    });
    config.hl7v2.mllp = Some(Hl7v2MllpConfig {
        listen: mllp_addr,
        interface: "synthetic-adt".into(),
        sender_application: "REG".into(),
        sender_facility: "CLINIC".into(),
        peer_networks: Vec::new(),
        client_id: "hl7v2-test".into(),
        scopes: vec!["system/Bundle.crs".into()],
        target: Hl7v2MllpTarget::Patient,
    });
    config.fml.map_folders = vec![maps.path().to_string_lossy().into_owned()];
    let canonical = format!("{MAP_URL}|1.0");
    config.hl7v2.routes = vec![Hl7v2Route {
        message_type: "ADT".into(),
        trigger_event: "A08".into(),
        version: "2.5.1".into(),
        source: canonical.clone(),
        target: "Basic".into(),
    }];
    let manager = Arc::new(ConfigurationManager::builder().build().await.unwrap());
    drop(reserved);
    let app = build_app(&config, manager).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/fhir/$hl7v2-convert",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();

    let convert = |message: &str, extras: &[Value]| {
        let mut parameters = vec![json!({"name": "message", "valueString": message})];
        parameters.extend_from_slice(extras);
        client
            .post(&endpoint)
            .json(&json!({"resourceType": "Parameters", "parameter": parameters}))
            .send()
    };
    let auto = json!({"name": "auto", "valueBoolean": true});
    let response = convert(ADT, std::slice::from_ref(&auto)).await.unwrap();
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await.unwrap();
    assert_eq!(
        response["parameter"][0]["resource"]["resourceType"],
        "Basic"
    );
    assert_eq!(response["parameter"][0]["resource"]["id"], "demo-1");
    assert_eq!(response["parameter"][1]["valueCanonical"], canonical);

    let unmapped = ADT.replace("2.5.1", "2.5");
    let response = convert(&unmapped, std::slice::from_ref(&auto))
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    let response = convert(
        ADT,
        &[auto, json!({"name": "target", "valueCode": "Observation"})],
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
    let response = convert(ADT, &[]).await.unwrap();
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await.unwrap();
    assert_eq!(
        response["parameter"][0]["resource"]["resourceType"],
        "Patient"
    );
    let obr = [
        "OBR",
        "1",
        "",
        "order-demo",
        "24323-8^Metabolic panel^LN",
        "",
        "",
        "20261211090000+0000",
    ]
    .into_iter()
    .chain(std::iter::repeat_n("", 17))
    .chain(["F"])
    .collect::<Vec<_>>()
    .join("|");
    let oru = [
        "MSH|^~\\&|LAB|CLINIC|FHIR|LOCAL|202612110900||ORU^R01^ORU_R01|oru-demo-1|P|2.5.1",
        "PID|1||demo-42^^^HOSP&1.2.3&ISO^MR||Sample^Alex",
        &obr,
        "OBX|1|NM|2823-3^Potassium^LN||4.5|mmol/L^millimoles per liter^UCUM|||||F",
    ]
    .join("\r");
    let bundle_target = json!({"name": "target", "valueCode": "Bundle"});
    let response = convert(&oru, std::slice::from_ref(&bundle_target))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await.unwrap();
    let entries = &response["parameter"][0]["resource"]["entry"];
    assert_eq!(entries[0]["resource"]["valueQuantity"]["value"], 4.5);
    assert_eq!(
        entries[0]["resource"]["subject"]["identifier"]["value"],
        "demo-42"
    );
    assert_eq!(entries[1]["resource"]["resourceType"], "DiagnosticReport");
    assert_eq!(
        entries[1]["resource"]["result"][0]["reference"],
        entries[0]["fullUrl"]
    );
    let repeated = oru.replace("|4.5|", "|4.5~4.6|");
    assert_eq!(
        convert(&repeated, &[bundle_target]).await.unwrap().status(),
        400
    );

    let wire = ADT.replacen("2.5.1\r", "2.5.1|||AL|NE\r", 1);
    let mut connection = transport::Connection::connect(mllp_addr, transport::Config::default())
        .await
        .unwrap();
    let message = Message::parse(wire.as_bytes()).unwrap();
    let first = connection
        .request(&message, ack::Mode::EnhancedAcceptOnly)
        .await
        .unwrap();
    let duplicate = connection
        .request(&message, ack::Mode::EnhancedAcceptOnly)
        .await
        .unwrap();
    assert_eq!(first.code, ack::Code::CA);
    assert_eq!(first.message.original(), duplicate.message.original());
    let changed = wire.replace("Sample^Alex", "Synthetic^Different");
    let changed = Message::parse(changed.as_bytes()).unwrap();
    let conflict = connection
        .request(&changed, ack::Mode::EnhancedAcceptOnly)
        .await
        .unwrap();
    assert_eq!(conflict.code, ack::Code::CE);
    let pool = sqlx_postgres::PgPoolOptions::new()
        .connect(&config.storage.postgres.as_ref().unwrap().connection_url())
        .await
        .unwrap();
    let mut state = String::new();
    for _ in 0..60 {
        state = sqlx_core::query_scalar::query_scalar("SELECT state FROM hl7v2.inbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        if state == "completed" || state == "quarantined" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(state, "completed");
    let bundles: Value = client
        .get(format!(
            "{}/Bundle",
            endpoint.trim_end_matches("/$hl7v2-convert")
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let published = &bundles["entry"][0]["resource"];
    assert_eq!(published["entry"][0]["resource"]["resourceType"], "Patient");
    assert_eq!(bundles["entry"].as_array().unwrap().len(), 1);
    patient_review(&client, endpoint.trim_end_matches("/$hl7v2-convert")).await;
    server.abort();
}

async fn patient_review(client: &reqwest::Client, base: &str) {
    let fragment = json!({
        "resourceType": "Patient",
        "name": [{"given": ["Synthetic"], "family": "Review"}],
        "birthDate": "1992-02-29"
    });
    let mut patients = Vec::new();
    for _ in 0..2 {
        let response = client
            .post(format!("{base}/Patient"))
            .json(&fragment)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
        patients.push(response.json::<Value>().await.unwrap());
    }
    let matched = client
        .post(format!("{base}/Patient/$match"))
        .json(&fragment)
        .send()
        .await
        .unwrap();
    assert_eq!(matched.status(), 200);
    let matched: Value = matched.json().await.unwrap();
    assert_eq!(matched["entry"].as_array().unwrap().len(), 2);
    assert_eq!(
        matched["entry"][0]["search"]["extension"][0]["valueCode"],
        "possible"
    );
    let left = format!("Patient/{}", patients[0]["id"].as_str().unwrap());
    let right = format!("Patient/{}", patients[1]["id"].as_str().unwrap());
    let mut parameters = json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "left", "valueReference": {"reference": left}},
            {"name": "right", "valueReference": {"reference": right}},
            {"name": "leftVersion", "valueId": patients[0]["meta"]["versionId"]},
            {"name": "rightVersion", "valueId": patients[1]["meta"]["versionId"]},
            {"name": "confirmed", "valueBoolean": false}
        ]
    });
    let operation = format!("{base}/Patient/$link-patients");
    let response = client
        .post(&operation)
        .json(&parameters)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    parameters["parameter"][4]["valueBoolean"] = json!(true);
    let response = client
        .post(&operation)
        .json(&parameters)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    for (source, target) in [(&left, &right), (&right, &left)] {
        let patient: Value = client
            .get(format!("{base}/{source}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            patient["link"][0],
            json!({"type":"seealso", "other":{"reference":target}})
        );
    }
    let stale = client
        .post(&operation)
        .json(&parameters)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 412);
}
