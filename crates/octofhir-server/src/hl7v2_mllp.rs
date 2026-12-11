//! Receive HL7 v2 into the durable inbox and publish converted Bundles.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    body::to_bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue},
};
use octofhir_auth::smart::scopes::FhirOperation;
use octofhir_hl7v2::{
    inbox::{AckMetadata, Claim, ClaimOptions, Inbox, Lease, Outcome},
    mllp::transport::{self, ReceiverConfig},
    wire::{Message, ParseOptions},
};
use octofhir_storage::SearchParams;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::{
    config::Hl7v2MllpConfig,
    lifecycle::BackgroundRuntime,
    operations::{OperationContext, OperationError},
    server::AppState,
    write::AuthorizedWrite,
};

const RECEIPT_SYSTEM: &str = "https://octofhir.org/identifier/hl7v2-inbox";
const MAX_PAYLOAD: usize = 8 * 1024 * 1024;

struct Interface {
    config: Hl7v2MllpConfig,
    peer_networks: Vec<ipnetwork::IpNetwork>,
    inbox: Inbox,
    scope: String,
    plan: [u8; 32],
}

pub(crate) async fn start(state: &AppState, runtime: &BackgroundRuntime) -> anyhow::Result<()> {
    let Some(config) = state.config.hl7v2.mllp.clone() else {
        return Ok(());
    };
    let durable: bool = sqlx_core::query_scalar::query_scalar(
        "SELECT current_setting('fsync') = 'on'
            AND current_setting('full_page_writes') = 'on'
            AND current_setting('synchronous_commit') IN ('on','local','remote_write','remote_apply')",
    )
    .fetch_one(state.db_pool.as_ref())
    .await?;
    anyhow::ensure!(
        durable,
        "HL7 v2 MLLP requires durable PostgreSQL WAL settings"
    );
    let scope = hex::encode(Sha256::digest(serde_json::to_vec(&[
        &config.interface,
        &config.sender_application,
        &config.sender_facility,
    ])?));
    let plan = Sha256::digest(format!(
        "octofhir-hl7v2-built-in-v1:{}",
        config.target.resource_type()
    ))
    .into();
    let inbox = Inbox::new(
        (*state.db_pool).clone(),
        MAX_PAYLOAD,
        Duration::from_secs(10),
    )?;
    let peer_networks = config
        .peer_networks
        .iter()
        .map(|network| network.parse())
        .collect::<Result<Vec<_>, _>>()?;
    let interface = Arc::new(Interface {
        config,
        peer_networks,
        inbox,
        scope,
        plan,
    });
    let context = service_context(state, &interface).await?;
    for operation in [FhirOperation::Search, FhirOperation::Create] {
        context.policy_context(state, operation, "Bundle", None, &SearchParams::new())?;
    }
    let listener = TcpListener::bind(interface.config.listen).await?;
    tracing::info!(addr = %listener.local_addr()?, "HL7 v2 MLLP listener ready");

    let connections = interface.clone();
    let shutdown = runtime.cancellation.clone();
    runtime.spawn_tracked(async move {
        let result = transport::serve(
            listener,
            ReceiverConfig::default(),
            shutdown.cancelled(),
            move |peer, payload| {
                let connections = connections.clone();
                async move { receive(&connections, peer, payload).await }
            },
            |_, _| {},
        )
        .await;
        if result.is_err() {
            tracing::warn!("HL7 v2 MLLP listener stopped with a transport error");
        }
    });
    let state = state.clone();
    runtime.spawn(async move { work(state, interface).await });
    Ok(())
}

async fn receive(
    interface: &Interface,
    peer: SocketAddr,
    payload: Arc<[u8]>,
) -> Result<Option<Vec<u8>>, transport::Error> {
    let peer_ip = match peer.ip() {
        std::net::IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(peer.ip(), Into::into),
        ip => ip,
    };
    let allowed = if interface.peer_networks.is_empty() {
        peer_ip.is_loopback()
    } else {
        interface
            .peer_networks
            .iter()
            .any(|network| network.contains(peer_ip))
    };
    if !allowed {
        return Err(transport::Error::Closed);
    }
    let message = Message::from_shared(payload, ParseOptions::default())?;
    let sender = &interface.config;
    if message.value(&[1, 3]).raw() != Some(sender.sender_application.as_bytes())
        || message.value(&[1, 4]).raw() != Some(sender.sender_facility.as_bytes())
    {
        return Err(transport::Error::Closed);
    }
    let control = Uuid::new_v4().simple().to_string();
    let timestamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year][month][day][hour][minute][second]+0000"
        ))
        .map_err(|_| transport::Error::Configuration)?;
    let receipt = interface
        .inbox
        .receive(
            &interface.scope,
            &peer_ip.to_string(),
            &message,
            &interface.plan,
            AckMetadata {
                control_id: control.as_bytes(),
                timestamp: timestamp.as_bytes(),
            },
        )
        .await
        .map_err(|error| transport::Error::Handler(Box::new(error)))?;
    Ok(Some(receipt.acknowledgement))
}

async fn service_context(
    state: &AppState,
    interface: &Interface,
) -> Result<OperationContext, OperationError> {
    OperationContext::for_service_operation(
        state,
        &interface.config.client_id,
        &interface.config.scopes,
        "$hl7v2-convert",
    )
    .await
}

async fn work(state: AppState, interface: Arc<Interface>) {
    let worker = Uuid::new_v4().to_string();
    loop {
        match interface
            .inbox
            .claim(
                &interface.scope,
                &worker,
                &interface.plan,
                ClaimOptions::default(),
            )
            .await
        {
            Ok(Claim::Work(lease)) => {
                let result = tokio::time::timeout(
                    Duration::from_secs(40),
                    publish(&state, &interface, &lease),
                )
                .await;
                let (outcome, report): (_, &[u8]) = match result {
                    Ok(Ok(())) => (Outcome::Completed, b"Converted Bundle stored"),
                    Ok(Err(error)) if permanent(&error) => {
                        (Outcome::Quarantine, b"Message conversion rejected")
                    }
                    _ => (
                        Outcome::RetryAfter(Duration::from_secs(15)),
                        b"Publication will be retried",
                    ),
                };
                if lease.finish(outcome, report).await.is_err() {
                    tracing::warn!("Unable to checkpoint HL7 v2 inbox work");
                }
            }
            Ok(Claim::Quarantined { .. }) => continue,
            Ok(Claim::Empty) => tokio::time::sleep(Duration::from_secs(1)).await,
            Err(_) => {
                tracing::warn!("Unable to claim HL7 v2 inbox work");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

fn permanent(error: &OperationError) -> bool {
    matches!(error, OperationError::InvalidParameters(_))
        || matches!(error, OperationError::Api(error) if matches!(error.status_code().as_u16(), 400 | 422))
}

async fn publish(
    state: &AppState,
    interface: &Interface,
    lease: &Lease,
) -> Result<(), OperationError> {
    let context = service_context(state, interface).await?;
    // The inbox row survives retries and replays. A conditional FHIR create protects
    // the interval between committing the Bundle and finishing the inbox lease.
    let identifier = format!("{}-{}", interface.scope, lease.message_id());
    let criterion = format!("{RECEIPT_SYSTEM}|{identifier}");
    let found = context
        .search_primary(
            state,
            "Bundle",
            &SearchParams::new()
                .with_count(1)
                .with_param("identifier", &criterion),
        )
        .await?;
    if !found.entries.is_empty() {
        return Ok(());
    }
    let wire = std::str::from_utf8(lease.payload())
        .map_err(|_| OperationError::InvalidParameters("MLLP payload must use UTF-8".into()))?;
    let operation = state
        .operation_handlers
        .get("hl7v2-convert")
        .ok_or_else(|| OperationError::Internal("HL7 v2 operation is unavailable".into()))?;
    let converted = operation
        .handle_system(
            state,
            &context,
            &json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "message", "valueString": wire},
                    {"name": "target", "valueCode": interface.config.target.resource_type()},
                ]
            }),
        )
        .await?;
    let mut bundle = converted["parameter"][0]["resource"].clone();
    if bundle["resourceType"] != "Bundle" {
        bundle = json!({"resourceType":"Bundle","type":"collection","entry":[{"resource":bundle}]});
    }
    bundle["identifier"] = json!({"system": RECEIPT_SYSTEM, "value": identifier});
    let authorization = context
        .policy_context(
            state,
            FhirOperation::Create,
            "Bundle",
            None,
            &SearchParams::new(),
        )?
        .map(|context| Extension(AuthorizedWrite(context)));
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("identifier", &criterion)
        .finish();
    let mut headers = HeaderMap::new();
    headers.insert(
        "If-None-Exist",
        HeaderValue::from_str(&query)
            .map_err(|_| OperationError::Internal("Invalid inbox Bundle criterion".into()))?,
    );
    headers.insert("Prefer", HeaderValue::from_static("return=minimal"));
    let response = crate::handlers::create_resource(
        State(state.clone()),
        Path("Bundle".into()),
        authorization,
        headers,
        Json(bundle),
    )
    .await?;
    if !response.status().is_success() {
        return Err(OperationError::Internal(
            "HL7 v2 Bundle write failed".into(),
        ));
    }
    to_bytes(response.into_body(), 1024)
        .await
        .map_err(|_| OperationError::Internal("Invalid inbox write response".into()))?;
    Ok(())
}
