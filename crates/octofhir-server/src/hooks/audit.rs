//! Async audit hook.
//!
//! This hook logs resource changes asynchronously without blocking the API response.
//! It creates FHIR AuditEvent resources for tracking system activity.

use std::sync::Arc;

use async_trait::async_trait;
use octofhir_core::events::{HookError, ResourceEvent, ResourceEventType, ResourceHook};
use tracing::debug;

use crate::audit::{AuditAction, AuditEventBuilder, AuditOutcome, AuditService};

/// Hook that creates audit events asynchronously for resource changes.
///
/// When a resource is created, updated, or deleted, this hook:
/// 1. Checks if audit logging is enabled for this resource type
/// 2. Builds a FHIR AuditEvent resource
/// 3. Stores it asynchronously (fire-and-forget)
///
/// # Example
///
/// ```ignore
/// let hook = AsyncAuditHook::new(audit_service.clone());
/// registry.register(Arc::new(hook));
/// ```
pub struct AsyncAuditHook {
    audit_service: Arc<AuditService>,
}

impl AsyncAuditHook {
    /// Create a new async audit hook.
    ///
    /// # Arguments
    ///
    /// * `audit_service` - The audit service for creating audit events
    pub fn new(audit_service: Arc<AuditService>) -> Self {
        Self { audit_service }
    }
}

#[async_trait]
impl ResourceHook for AsyncAuditHook {
    fn name(&self) -> &str {
        "async_audit"
    }

    fn resource_types(&self) -> &[&str] {
        // Subscribe to all resource types - filtering is done by audit config
        &[]
    }

    async fn handle(&self, event: &ResourceEvent) -> Result<(), HookError> {
        // Map event type to audit action
        let action = match event.event_type {
            ResourceEventType::Created => AuditAction::ResourceCreate,
            ResourceEventType::Updated => AuditAction::ResourceUpdate,
            ResourceEventType::Deleted => AuditAction::ResourceDelete,
        };

        // Check if this action should be logged based on config
        if !self
            .audit_service
            .should_log(&action, Some(&event.resource_type))
        {
            return Ok(());
        }

        // Build the audit event
        let audit_builder = AuditEventBuilder::new(action)
            .outcome(AuditOutcome::Success)
            .system()
            .entity(
                Some(event.resource_type.clone()),
                Some(event.resource_id.clone()),
                None,
            );

        self.audit_service.enqueue(audit_builder.build()).await;

        debug!(
            resource_type = %event.resource_type,
            resource_id = %event.resource_id,
            action = ?action,
            "Audit event handled"
        );

        Ok(())
    }
}

impl std::fmt::Debug for AsyncAuditHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncAuditHook")
            .field("enabled", &self.audit_service.is_enabled())
            .finish()
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use octofhir_db_postgres::{PostgresStorage, SchemaManager};
    use testcontainers::{ImageExt, runners::AsyncRunner};

    #[tokio::test]
    async fn shutdown_drains_audit_queue_and_duplicate_ids_do_not_drop_siblings() {
        let postgres = testcontainers_modules::postgres::Postgres::default()
            .with_tag("18-alpine")
            .start()
            .await
            .unwrap();
        let port = postgres.get_host_port_ipv4(5432).await.unwrap();
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let pool = sqlx_postgres::PgPool::connect(&url).await.unwrap();
        octofhir_db_postgres::migrations::run(&pool, &url)
            .await
            .unwrap();
        SchemaManager::ensure_archive_function(&pool).await.unwrap();
        SchemaManager::new(pool.clone())
            .create_resource_schema("AuditEvent")
            .await
            .unwrap();
        let runtime = crate::lifecycle::BackgroundRuntime::default();
        let service = AuditService::new(
            Arc::new(PostgresStorage::from_pool(pool.clone())),
            true,
            Default::default(),
        )
        .with_worker(&runtime);
        // The current-thread runtime cannot run the worker until we yield.
        // The first group fails on a duplicate, the next must still commit.
        for i in 0..=70 {
            let mut body = AuditEventBuilder::new(AuditAction::ResourceCreate)
                .system()
                .build();
            body["id"] = format!("audit-{}", i.max(1)).into();
            service.enqueue(body).await;
        }
        runtime.stop();
        tokio::time::timeout(std::time::Duration::from_secs(10), runtime.wait())
            .await
            .unwrap();
        let (rows, revisions): (i64, i64) = sqlx_core::query_as::query_as(
            "SELECT count(*), count(DISTINCT txid) FROM auditevent WHERE id LIKE 'audit-%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 70);
        assert!(
            revisions < rows,
            "the second group should share one revision"
        );
    }
}
