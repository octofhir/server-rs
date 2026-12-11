use std::sync::Arc;

use octofhir_config::ConfigurationManager;
use octofhir_server::{
    AppConfig, PostgresStorageConfig, build_app,
    config::{Hl7v2Route, PackageSpec},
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
    server.abort();
}
