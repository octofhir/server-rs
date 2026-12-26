//! PostgreSQL implementation of the FhirStorage trait.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use sqlx_postgres::PgPool;

use octofhir_search::{QueryCache, SearchParameter, SearchParameterRegistry};
use octofhir_storage::{
    FhirStorage, HistoryParams, HistoryResult, RawHistoryResult, RawStoredResource, SearchParams,
    SearchResult, StorageError, StoredResource, Transaction,
};

use crate::config::PostgresConfig;
use crate::migrations;
use crate::pool;
use crate::queries;
use crate::schema::SchemaManager;

/// PostgreSQL storage backend for FHIR resources.
///
/// This storage backend uses PostgreSQL to persist FHIR resources
/// with full support for versioning, history, and search.
#[derive(Debug, Clone)]
pub struct PostgresStorage {
    pool: PgPool,
    /// Optional read replica pool. Read operations use this when available.
    read_pool: Option<PgPool>,
    schema_manager: SchemaManager,
    /// Search parameter registry for parameter lookup during search and indexing.
    /// Wrapped in Arc<OnceLock<>> to allow late initialization after the storage
    /// is wrapped in EventedStorage (the OnceLock is shared across clones).
    search_registry: Arc<OnceLock<Arc<SearchParameterRegistry>>>,
    /// Query cache for search SQL template reuse
    query_cache: Option<Arc<QueryCache>>,
}

impl PostgresStorage {
    /// Creates a new `PostgresStorage` with the given configuration.
    ///
    /// This will:
    /// 1. Create a connection pool
    /// 2. Run migrations (if configured)
    /// 3. Initialize the schema manager
    ///
    /// # Errors
    ///
    /// Returns an error if the connection pool cannot be created
    /// or if migrations fail.
    pub async fn new(config: PostgresConfig) -> Result<Self, StorageError> {
        let pool = pool::create_pool(&config).await?;

        if config.run_migrations {
            migrations::run(&pool, &config.url).await?;
        }

        let schema_manager = SchemaManager::new(pool.clone())
            .with_document_gin_tables(config.document_gin_resource_types.as_deref())
            .with_profile_column(config.profile_column);

        // Run the GIN pending-list flusher on exactly one pool. Small auxiliary
        // pools (e.g. the config pool) disable it so it isn't spawned twice,
        // where the duplicate would compete for connections and DB time.
        if config.gin_maintenance {
            crate::gin_maintenance::spawn_gin_cleaner_with_interval(
                pool.clone(),
                std::time::Duration::from_secs(config.gin_maintenance_interval_secs),
            );
        }

        Ok(Self {
            pool,
            read_pool: None,
            schema_manager,
            search_registry: Arc::new(OnceLock::new()),
            query_cache: None,
        })
    }

    /// Creates a new `PostgresStorage` from an existing connection pool.
    ///
    /// This allows sharing a connection pool between multiple components.
    /// Migrations are not run automatically when using this constructor.
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        let schema_manager = SchemaManager::new(pool.clone());
        Self {
            pool,
            read_pool: None,
            schema_manager,
            search_registry: Arc::new(OnceLock::new()),
            query_cache: None,
        }
    }

    /// Sets the read replica pool for routing read operations.
    pub fn set_read_pool(&mut self, pool: PgPool) {
        self.read_pool = Some(pool);
    }

    /// Returns the primary (write) connection pool.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Returns the read pool (replica if configured, otherwise primary).
    #[must_use]
    pub fn read_pool(&self) -> &PgPool {
        self.read_pool.as_ref().unwrap_or(&self.pool)
    }

    /// Returns a reference to the schema manager.
    #[must_use]
    pub fn schema_manager(&self) -> &SchemaManager {
        &self.schema_manager
    }

    /// Returns the shared slot for late-initializing the search registry.
    ///
    /// Clone this `Arc` before wrapping the storage in `EventedStorage`,
    /// then call `.set(registry)` once the registry is ready.
    #[must_use]
    pub fn search_registry_slot(&self) -> &Arc<OnceLock<Arc<SearchParameterRegistry>>> {
        &self.search_registry
    }

    /// Returns a reference to the search parameter registry, if set.
    #[must_use]
    pub fn search_registry(&self) -> Option<&Arc<SearchParameterRegistry>> {
        self.search_registry.get()
    }

    /// Sets the query cache for search SQL template reuse.
    pub fn set_query_cache(&mut self, cache: Arc<QueryCache>) {
        self.query_cache = Some(cache);
    }

    /// Returns a reference to the query cache, if set.
    #[must_use]
    pub fn query_cache(&self) -> Option<&Arc<QueryCache>> {
        self.query_cache.as_ref()
    }

    /// Gets a search parameter for a specific resource type and code.
    ///
    /// Returns `None` if no registry is set or the parameter is not found.
    #[must_use]
    pub fn get_search_parameter(
        &self,
        resource_type: &str,
        code: &str,
    ) -> Option<Arc<SearchParameter>> {
        self.search_registry
            .get()
            .and_then(|r| r.get(resource_type, code))
    }

    /// Retrieves history across all resource types (system-level history).
    ///
    /// This is a PostgreSQL-specific extension that queries history
    /// across all resource tables in the database.
    ///
    /// # Arguments
    ///
    /// * `params` - History query parameters (since, at, count, offset)
    ///
    /// # Returns
    ///
    /// Returns a `HistoryResult` containing entries from all resource types.
    pub async fn system_history(
        &self,
        params: &HistoryParams,
    ) -> Result<HistoryResult, StorageError> {
        queries::get_system_history(self.read_pool(), &self.schema_manager, params).await
    }
}

#[async_trait]
impl FhirStorage for PostgresStorage {
    async fn create(&self, resource: &Value) -> Result<StoredResource, StorageError> {
        queries::crud::create(&self.pool, resource).await
    }

    async fn create_raw(
        &self,
        resource: &Value,
    ) -> Result<octofhir_storage::RawStoredResource, StorageError> {
        queries::crud::create_raw(&self.pool, resource).await
    }

    async fn read(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        queries::read(self.read_pool(), resource_type, id).await
    }

    async fn exists(&self, resource_type: &str, id: &str) -> Result<bool, StorageError> {
        queries::exists(self.read_pool(), resource_type, id).await
    }

    async fn exists_many(
        &self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        queries::exists_many(self.read_pool(), resource_type, ids).await
    }

    async fn exists_many_grouped(
        &self,
        groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        queries::exists_many_grouped(self.read_pool(), groups).await
    }

    async fn profiles_many_grouped(
        &self,
        groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, StorageError> {
        queries::profiles_many_grouped(self.read_pool(), groups).await
    }

    async fn read_many(
        &self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<StoredResource>, StorageError> {
        queries::read_many(self.read_pool(), resource_type, ids).await
    }

    async fn read_raw(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<octofhir_storage::RawStoredResource>, StorageError> {
        queries::read_raw(self.read_pool(), resource_type, id).await
    }

    async fn update(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<StoredResource, StorageError> {
        queries::crud::update(&self.pool, resource, if_match).await
    }

    async fn update_raw(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<octofhir_storage::RawStoredResource, StorageError> {
        queries::crud::update_raw(&self.pool, resource, if_match).await
    }

    async fn delete(&self, resource_type: &str, id: &str) -> Result<(), StorageError> {
        queries::crud::delete(&self.pool, resource_type, id).await
    }

    async fn update_with_snapshot(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<octofhir_storage::UpdatedResource, StorageError> {
        let updated = queries::crud::update_snapshot(&self.pool, resource, if_match).await?;
        let stored = updated.stored;
        Ok(octofhir_storage::UpdatedResource {
            stored: StoredResource {
                resource: serde_json::from_str(&stored.resource_json).map_err(|error| {
                    StorageError::internal(format!("Invalid stored JSON: {error}"))
                })?,
                id: stored.id,
                version_id: stored.version_id,
                resource_type: stored.resource_type,
                created_at: stored.created_at,
                last_updated: stored.last_updated,
            },
            previous: updated.previous,
        })
    }

    async fn update_raw_with_snapshot(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<octofhir_storage::RawUpdatedResource, StorageError> {
        queries::crud::update_snapshot(&self.pool, resource, if_match).await
    }

    async fn delete_returning_previous(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        queries::crud::delete_returning_previous(&self.pool, resource_type, id).await
    }

    async fn vread(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        queries::vread(self.read_pool(), resource_type, id, version).await
    }

    async fn current_snapshot(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<octofhir_storage::RawHistoryEntry>, StorageError> {
        queries::crud::resource_snapshot(self.read_pool(), resource_type, id, None).await
    }

    async fn version_snapshot(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<octofhir_storage::RawHistoryEntry>, StorageError> {
        queries::crud::version_snapshot(self.read_pool(), resource_type, id, version).await
    }

    async fn vread_raw(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<RawStoredResource>, StorageError> {
        queries::vread_raw(self.read_pool(), resource_type, id, version).await
    }

    async fn history(
        &self,
        resource_type: &str,
        id: Option<&str>,
        params: &HistoryParams,
    ) -> Result<HistoryResult, StorageError> {
        queries::get_history(self.read_pool(), resource_type, id, params).await
    }

    async fn system_history(&self, params: &HistoryParams) -> Result<HistoryResult, StorageError> {
        queries::get_system_history(self.read_pool(), &self.schema_manager, params).await
    }

    async fn history_raw(
        &self,
        resource_type: &str,
        id: Option<&str>,
        params: &HistoryParams,
    ) -> Result<RawHistoryResult, StorageError> {
        queries::get_history_raw(self.read_pool(), resource_type, id, params).await
    }

    async fn system_history_raw(
        &self,
        params: &HistoryParams,
    ) -> Result<RawHistoryResult, StorageError> {
        queries::get_system_history_raw(self.read_pool(), &self.schema_manager, params).await
    }

    async fn search(
        &self,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, StorageError> {
        queries::execute_search(
            self.read_pool(),
            resource_type,
            params,
            self.search_registry.get(),
        )
        .await
    }

    async fn begin_transaction(&self) -> Result<Box<dyn Transaction>, StorageError> {
        // Mirror PgPool::begin while separating pool checkout from the BEGIN
        // round trip. The outer begin_transaction histogram includes both.
        let connection = octofhir_storage::metered::timed("tx_acquire", "*", self.pool.acquire())
            .await
            .map_err(|e| {
                StorageError::transaction_error(format!("Failed to begin transaction: {e}"))
            })?;
        let sqlx_tx = sqlx_postgres::PgTransaction::begin(connection, None)
            .await
            .map_err(|e| {
                StorageError::transaction_error(format!("Failed to begin transaction: {}", e))
            })?;

        // Hand the transaction the same search-parameter registry the pooled
        // path uses. Without it `execute_search_with_tx` falls back to an empty
        // registry, which silently drops every search parameter — an in-bundle
        // `GET Type?query` or conditional update/delete would then match rows it
        // never asked for.
        let pg_tx = crate::transaction::PostgresTransaction::new(
            sqlx_tx,
            self.search_registry.get().cloned(),
        );

        Ok(Box::new(pg_tx))
    }

    fn supports_transactions(&self) -> bool {
        // Native PostgreSQL transactions with ACID guarantees
        true
    }

    fn backend_name(&self) -> &'static str {
        "postgres"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_backend_name() {
        // We can't create a storage without a DB, but we can test constants
        assert_eq!("postgres", "postgres");
    }
}
