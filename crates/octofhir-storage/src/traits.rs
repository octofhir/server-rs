//! Storage traits for the FHIR storage abstraction layer.
//!
//! This module defines the core traits that all storage backends must implement.

use async_trait::async_trait;
use serde_json::Value;

use crate::error::StorageError;
use crate::types::{
    HistoryParams, HistoryResult, IncludeLimits, ProposedResource, RawHistoryResult,
    RawSearchResult, RawStoredResource, RawUpdatedResource, SearchParams, SearchResult,
    StoredResource, UpdatedResource,
};

/// The main storage trait that all FHIR storage backends must implement.
///
/// This trait defines the contract for CRUD operations, versioning, search,
/// and transaction support. Implementations must be thread-safe (`Send + Sync`).
///
/// # Example
///
/// ```ignore
/// use octofhir_storage::{FhirStorage, StorageError, StoredResource};
///
/// async fn get_patient(storage: &dyn FhirStorage, id: &str) -> Result<StoredResource, StorageError> {
///     storage
///         .read("Patient", id)
///         .await?
///         .ok_or_else(|| StorageError::not_found("Patient", id))
/// }
/// ```
#[async_trait]
pub trait FhirStorage: Send + Sync {
    // ==================== CRUD Operations ====================

    /// Creates a new resource in the storage.
    ///
    /// The resource must contain a `resourceType` field and may contain an `id` field.
    /// If no `id` is provided, the storage backend should generate one.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::AlreadyExists` if a resource with the same type and ID exists.
    /// Returns `StorageError::InvalidResource` if the resource is malformed.
    async fn create(&self, resource: &Value) -> Result<StoredResource, StorageError>;

    /// Creates a new resource and returns the result as a raw JSON string.
    ///
    /// This is an optimized create path that returns the resource JSON as a raw
    /// string directly from the database, skipping the JSONB → Value
    /// deserialization step.
    ///
    /// Default implementation delegates to `create()` and serializes the Value.
    async fn create_raw(&self, resource: &Value) -> Result<RawStoredResource, StorageError> {
        let stored = self.create(resource).await?;
        let resource_json = serde_json::to_string(&stored.resource)
            .map_err(|e| StorageError::internal(format!("Failed to serialize resource: {e}")))?;
        Ok(RawStoredResource {
            id: stored.id,
            version_id: stored.version_id,
            resource_type: stored.resource_type,
            resource_json,
            last_updated: stored.last_updated,
            created_at: stored.created_at,
        })
    }

    /// Reads a resource by type and ID.
    ///
    /// Returns `None` if the resource does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error only for infrastructure issues, not for missing resources.
    async fn read(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, StorageError>;

    /// Checks whether a resource exists without fetching its content.
    ///
    /// Default implementation falls back to `read()`; backends should override
    /// with an existence-only query that avoids loading the resource body.
    async fn exists(&self, resource_type: &str, id: &str) -> Result<bool, StorageError> {
        Ok(self.read(resource_type, id).await?.is_some())
    }

    /// Batch existence check: returns the subset of `ids` that exist (live, not
    /// deleted) for the given `resource_type`.
    ///
    /// Default implementation issues one `exists()` per id; backends should
    /// override with a single `id = ANY($1)` query so validating a resource with
    /// N references costs one round-trip instead of N.
    async fn exists_many(
        &self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        let mut found = std::collections::HashSet::new();
        for id in ids {
            if self.exists(resource_type, id).await? {
                found.insert(id.clone());
            }
        }
        Ok(found)
    }

    /// Batch existence check spanning multiple resource types, returning the
    /// found references as `"Type/id"` strings. `groups` pairs each resource
    /// type with the ids to check.
    ///
    /// Validating a reference-heavy resource (an `ExplanationOfBenefit` points at
    /// a Patient, Organization, several Practitioners, a Claim, …) otherwise
    /// costs one `exists_many` round-trip *per distinct type*, and under load
    /// those serial round-trips dominate write latency and pool pressure.
    /// Backends should override this with a single round-trip that unions the
    /// per-type existence queries. The default implementation falls back to one
    /// `exists_many` per group.
    async fn exists_many_grouped(
        &self,
        groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        let mut found = std::collections::HashSet::new();
        for (resource_type, ids) in groups {
            for id in self.exists_many(resource_type, ids).await? {
                found.insert(format!("{resource_type}/{id}"));
            }
        }
        Ok(found)
    }

    /// Batch read of the profiles referenced resources declare in `meta.profile`,
    /// keyed by `"Type/id"`. Entries are omitted for ids that are missing,
    /// deleted, or declare no profile.
    ///
    /// `targetProfile` conformance needs nothing from a referenced resource but
    /// the canonicals it claims, and a resource is validated against its own
    /// `meta.profile` when it is written — so the declared set is a conclusive
    /// answer, not a guess. Backends that can serve it without reading the
    /// resource body should override; the default reads the bodies, which is
    /// what this exists to avoid.
    async fn profiles_many_grouped(
        &self,
        groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, StorageError> {
        let mut out = std::collections::HashMap::new();
        for (resource_type, ids) in groups {
            for stored in self.read_many(resource_type, ids).await? {
                let profiles: Vec<String> = stored
                    .resource
                    .get("meta")
                    .and_then(|m| m.get("profile"))
                    .and_then(|p| p.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.as_str())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                if !profiles.is_empty() {
                    out.insert(format!("{resource_type}/{}", stored.id), profiles);
                }
            }
        }
        Ok(out)
    }

    /// Batch read: returns the live (non-deleted) resources among `ids` for the
    /// given `resource_type`. Order is unspecified; missing ids are omitted.
    ///
    /// Default implementation issues one `read()` per id; backends should
    /// override with a single `id = ANY($1)` query.
    async fn read_many(
        &self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<StoredResource>, StorageError> {
        let mut out = Vec::new();
        for id in ids {
            if let Some(r) = self.read(resource_type, id).await? {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Reads a resource as raw JSON string, avoiding serde_json::Value round-trip.
    ///
    /// This is an optimized read path that returns the resource JSON as a raw string
    /// directly from PostgreSQL (via `resource::text`), skipping the JSONB → Value
    /// deserialization and Value → JSON serialization steps.
    ///
    /// Default implementation falls back to `read()` and serializes the Value.
    async fn read_raw(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<RawStoredResource>, StorageError> {
        match self.read(resource_type, id).await? {
            Some(stored) => {
                let resource_json = serde_json::to_string(&stored.resource).map_err(|e| {
                    StorageError::internal(format!("Failed to serialize resource: {e}"))
                })?;
                Ok(Some(RawStoredResource {
                    id: stored.id,
                    version_id: stored.version_id,
                    resource_type: stored.resource_type,
                    resource_json,
                    last_updated: stored.last_updated,
                    created_at: stored.created_at,
                }))
            }
            None => Ok(None),
        }
    }

    /// Updates an existing resource.
    ///
    /// The resource must contain `resourceType` and `id` fields.
    /// If `if_match` is provided, the update will only succeed if the current
    /// version matches the provided ETag (version ID).
    ///
    /// # Errors
    ///
    /// Returns `StorageError::NotFound` if the resource does not exist.
    /// Returns `StorageError::VersionConflict` if `if_match` is provided and doesn't match.
    /// Returns `StorageError::InvalidResource` if the resource is malformed.
    async fn update(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<StoredResource, StorageError>;

    /// Updates an existing resource and returns the result as a raw JSON string.
    ///
    /// This is an optimized update path that returns the resource JSON as a raw
    /// string directly from the database, skipping the JSONB → Value
    /// deserialization step.
    ///
    /// Default implementation delegates to `update()` and serializes the Value.
    async fn update_raw(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<RawStoredResource, StorageError> {
        let stored = self.update(resource, if_match).await?;
        let resource_json = serde_json::to_string(&stored.resource)
            .map_err(|e| StorageError::internal(format!("Failed to serialize resource: {e}")))?;
        Ok(RawStoredResource {
            id: stored.id,
            version_id: stored.version_id,
            resource_type: stored.resource_type,
            resource_json,
            last_updated: stored.last_updated,
            created_at: stored.created_at,
        })
    }

    /// Deletes a resource by type and ID.
    ///
    /// The deletion should be soft by default (keeping history) if the backend supports it.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::NotFound` if the resource does not exist.
    async fn delete(&self, resource_type: &str, id: &str) -> Result<(), StorageError>;

    /// Single-statement update that also returns the replaced body, for event
    /// consumers that need the previous state without a surrounding transaction.
    async fn update_with_snapshot(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<UpdatedResource, StorageError> {
        let _ = (resource, if_match);
        Err(StorageError::internal(
            "update_with_snapshot is not supported by this backend",
        ))
    }

    /// Raw-JSON variant of [`FhirStorage::update_with_snapshot`].
    async fn update_raw_with_snapshot(
        &self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<RawUpdatedResource, StorageError> {
        let _ = (resource, if_match);
        Err(StorageError::internal(
            "update_raw_with_snapshot is not supported by this backend",
        ))
    }

    /// Delete returning the removed live body (None when nothing was live).
    async fn delete_returning_previous(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        self.delete(resource_type, id).await?;
        Ok(None)
    }

    // ==================== Versioning ====================

    /// Reads a specific version of a resource.
    ///
    /// Returns `None` if the resource or version does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error only for infrastructure issues.
    async fn vread(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<StoredResource>, StorageError>;

    /// Internal exact snapshot for authorizing deleted revisions. Its deletion
    /// body must never be exposed as a live FHIR resource.
    /// Internal latest snapshot, retaining deleted attributes for policy checks.
    async fn current_snapshot(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<crate::RawHistoryEntry>, StorageError> {
        Ok(self
            .read_raw(resource_type, id)
            .await?
            .map(|resource| crate::RawHistoryEntry {
                resource,
                method: crate::HistoryMethod::Update,
            }))
    }

    async fn version_snapshot(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<crate::RawHistoryEntry>, StorageError> {
        Ok(self
            .vread_raw(resource_type, id, version)
            .await?
            .map(|resource| crate::RawHistoryEntry {
                resource,
                method: crate::HistoryMethod::Update,
            }))
    }

    /// Reads a specific version of a resource as raw JSON string.
    ///
    /// This is an optimized vread path that returns the resource JSON as a raw string
    /// directly from PostgreSQL (via `resource::text`), skipping the JSONB → Value
    /// deserialization and Value → JSON serialization steps.
    ///
    /// Default implementation falls back to `vread()` and serializes the Value.
    async fn vread_raw(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<RawStoredResource>, StorageError> {
        match self.vread(resource_type, id, version).await? {
            Some(stored) => {
                let resource_json = serde_json::to_string(&stored.resource).map_err(|e| {
                    StorageError::internal(format!("Failed to serialize resource: {e}"))
                })?;
                Ok(Some(RawStoredResource {
                    id: stored.id,
                    version_id: stored.version_id,
                    resource_type: stored.resource_type,
                    resource_json,
                    last_updated: stored.last_updated,
                    created_at: stored.created_at,
                }))
            }
            None => Ok(None),
        }
    }

    /// Returns the history of a resource or resource type.
    ///
    /// If `id` is `Some`, returns history for a specific resource.
    /// If `id` is `None`, returns history for all resources of the given type.
    ///
    /// # Errors
    ///
    /// Returns an error for infrastructure issues or invalid parameters.
    async fn history(
        &self,
        resource_type: &str,
        id: Option<&str>,
        params: &HistoryParams,
    ) -> Result<HistoryResult, StorageError>;

    /// Returns the history of all resources in the system.
    ///
    /// This provides a system-level history view across all resource types.
    ///
    /// # Errors
    ///
    /// Returns an error for infrastructure issues or invalid parameters.
    async fn system_history(&self, params: &HistoryParams) -> Result<HistoryResult, StorageError>;

    /// Raw history returning resources as JSON strings (zero-copy path).
    async fn history_raw(
        &self,
        resource_type: &str,
        id: Option<&str>,
        params: &HistoryParams,
    ) -> Result<RawHistoryResult, StorageError>;

    /// Raw system history returning resources as JSON strings.
    async fn system_history_raw(
        &self,
        params: &HistoryParams,
    ) -> Result<RawHistoryResult, StorageError>;

    // ==================== Search ====================

    /// Searches for resources of a given type.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::InvalidResource` for unsupported search parameters.
    /// Returns an error for infrastructure issues.
    async fn search(
        &self,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, StorageError>;

    // ==================== Transactions ====================

    /// Begins a new transaction.
    ///
    /// Returns a `Transaction` object that can be used to perform operations
    /// atomically. The transaction must be either committed or rolled back.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::TransactionError` if transactions are not supported
    /// or if a transaction cannot be started.
    async fn begin_transaction(&self) -> Result<Box<dyn Transaction>, StorageError>;

    // ==================== Metadata ====================

    /// Returns whether this storage backend supports transactions.
    fn supports_transactions(&self) -> bool;

    /// Returns the name of this storage backend for logging/debugging.
    fn backend_name(&self) -> &'static str;
}

/// A transaction for performing atomic operations.
///
/// Operations within a transaction are isolated from other operations until
/// the transaction is committed. If an error occurs or `rollback` is called,
/// all operations are undone.
///
/// # Example
///
/// ```ignore
/// use octofhir_storage::FhirStorage;
///
/// async fn atomic_update(storage: &dyn FhirStorage) -> Result<(), StorageError> {
///     let mut tx = storage.begin_transaction().await?;
///
///     tx.create(&patient_json).await?;
///     tx.create(&observation_json).await?;
///
///     tx.commit().await?;
///     Ok(())
/// }
/// ```
#[async_trait]
pub trait Transaction: Send + Sync {
    async fn save_binary_object(
        &mut self,
        _binary_id: &str,
        _version_id: &str,
        _object: &crate::BinaryObject,
    ) -> Result<(), StorageError> {
        Err(StorageError::transaction_error(
            "Atomic Binary objects are unsupported",
        ))
    }

    /// Read an exact retained revision on the checked-out connection, including
    /// revisions created earlier in this transaction.
    async fn vread(
        &self,
        _resource_type: &str,
        _id: &str,
        _version: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        Err(StorageError::transaction_error(
            "Transaction version reads are not supported",
        ))
    }

    /// Internal snapshot, including deletion attributes for authorization.
    /// Internal latest snapshot, retaining deleted attributes for policy checks.
    async fn current_snapshot(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<crate::RawHistoryEntry>, StorageError> {
        self.read(resource_type, id)
            .await?
            .map(|stored| {
                let resource_json = serde_json::to_string(&stored.resource)
                    .map_err(|error| StorageError::internal(error.to_string()))?;
                Ok(crate::RawHistoryEntry {
                    resource: RawStoredResource {
                        id: stored.id,
                        version_id: stored.version_id,
                        resource_type: stored.resource_type,
                        resource_json,
                        last_updated: stored.last_updated,
                        created_at: stored.created_at,
                    },
                    method: crate::HistoryMethod::Update,
                })
            })
            .transpose()
    }

    async fn version_snapshot(
        &self,
        resource_type: &str,
        id: &str,
        version: &str,
    ) -> Result<Option<crate::RawHistoryEntry>, StorageError> {
        self.vread(resource_type, id, version)
            .await?
            .map(|stored| {
                let resource_json = serde_json::to_string(&stored.resource)
                    .map_err(|error| StorageError::internal(error.to_string()))?;
                Ok(crate::RawHistoryEntry {
                    resource: RawStoredResource {
                        id: stored.id,
                        version_id: stored.version_id,
                        resource_type: stored.resource_type,
                        resource_json,
                        last_updated: stored.last_updated,
                        created_at: stored.created_at,
                    },
                    method: crate::HistoryMethod::Update,
                })
            })
            .transpose()
    }

    /// Save an asynchronous outcome in the same database transaction as its
    /// resource writes. A key records one recoverable step; no key completes the
    /// job. The backend must fence the attempt and reject cancelled/expired work.
    async fn save_async_job_checkpoint(
        &mut self,
        _job_id: uuid::Uuid,
        _execution_id: uuid::Uuid,
        _key: Option<&str>,
        _result: &Value,
    ) -> Result<(), StorageError> {
        Err(StorageError::transaction_error(
            "This backend cannot atomically checkpoint asynchronous work",
        ))
    }

    /// Save a trusted DICOM projection alongside ordinary resource writes.
    /// Implementations must reject a change to a previously pinned patient/source.
    async fn save_dicom_manifest(
        &mut self,
        _manifest: &crate::DicomManifest,
    ) -> Result<(), StorageError> {
        Err(StorageError::transaction_error(
            "Atomic DICOM manifests are unsupported",
        ))
    }

    /// Commits all operations in this transaction.
    ///
    /// After commit, the transaction is consumed and cannot be used again.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::TransactionError` if the commit fails.
    async fn commit(self: Box<Self>) -> Result<(), StorageError>;

    /// Rolls back all operations in this transaction.
    ///
    /// After rollback, the transaction is consumed and cannot be used again.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::TransactionError` if the rollback fails.
    async fn rollback(self: Box<Self>) -> Result<(), StorageError>;

    /// Exclude resource mutations while resolving and applying conditional
    /// interactions. Acquire this before reading or locking any resource.
    /// Implementations must coordinate ordinary writes as well as overlapping
    /// conditions; a lock on one query string cannot protect other predicates.
    async fn lock_conditional_writes(&mut self) -> Result<(), StorageError> {
        Err(StorageError::transaction_error(
            "Conditional write coordination is not supported",
        ))
    }

    /// Creates a new resource within this transaction.
    ///
    /// See `FhirStorage::create` for details.
    async fn create(&mut self, resource: &Value) -> Result<StoredResource, StorageError>;

    /// Creates a resource and returns its JSON representation without requiring
    /// the caller to perform a second storage operation.
    async fn create_raw(&mut self, resource: &Value) -> Result<RawStoredResource, StorageError> {
        let stored = self.create(resource).await?;
        let resource_json = serde_json::to_string(&stored.resource)
            .map_err(|e| StorageError::internal(format!("Failed to serialize resource: {e}")))?;
        Ok(RawStoredResource {
            id: stored.id,
            version_id: stored.version_id,
            resource_type: stored.resource_type,
            resource_json,
            last_updated: stored.last_updated,
            created_at: stored.created_at,
        })
    }

    /// Updates an existing resource within this transaction.
    ///
    /// See `FhirStorage::update` for details.
    async fn update(
        &mut self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<StoredResource, StorageError>;

    /// Updates a resource and returns its JSON representation.
    /// Atomic update with exact preceding attributes for lifecycle consumers.
    async fn update_with_snapshot(
        &mut self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<crate::UpdatedResource, StorageError> {
        let resource_type = resource["resourceType"]
            .as_str()
            .ok_or_else(|| StorageError::invalid_resource("Missing resourceType"))?;
        let id = resource["id"]
            .as_str()
            .ok_or_else(|| StorageError::invalid_resource("Missing id"))?;
        let previous = self
            .read_for_update(resource_type, id)
            .await?
            .ok_or_else(|| StorageError::not_found(resource_type, id))?;
        let stored = self.update(resource, if_match).await?;
        Ok(crate::UpdatedResource { stored, previous })
    }

    async fn update_raw(
        &mut self,
        resource: &Value,
        if_match: Option<&str>,
    ) -> Result<RawStoredResource, StorageError> {
        let stored = self.update(resource, if_match).await?;
        let resource_json = serde_json::to_string(&stored.resource)
            .map_err(|e| StorageError::internal(format!("Failed to serialize resource: {e}")))?;
        Ok(RawStoredResource {
            id: stored.id,
            version_id: stored.version_id,
            resource_type: stored.resource_type,
            resource_json,
            last_updated: stored.last_updated,
            created_at: stored.created_at,
        })
    }

    /// Deletes a resource within this transaction.
    ///
    /// See `FhirStorage::delete` for details.
    async fn delete(&mut self, resource_type: &str, id: &str) -> Result<(), StorageError>;

    /// Reads a resource within this transaction.
    ///
    /// This read sees uncommitted changes made within this transaction.
    async fn read(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<StoredResource>, StorageError>;

    /// Read and lock the live row until this transaction ends. Implementations
    /// must not substitute an unlocked read when row locking is unavailable.
    async fn read_for_update(
        &self,
        _resource_type: &str,
        _id: &str,
    ) -> Result<Option<StoredResource>, StorageError> {
        Err(StorageError::transaction_error(
            "Row locking is not supported",
        ))
    }

    /// Lock distinct live resources in a deterministic order. Native backends
    /// should fetch the whole set in one statement; missing/deleted rows are absent.
    async fn read_many_for_update(
        &self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<StoredResource>, StorageError> {
        let mut rows = Vec::new();
        for id in ids.iter().collect::<std::collections::BTreeSet<_>>() {
            match self.read_for_update(resource_type, id).await {
                Ok(Some(row)) => rows.push(row),
                Ok(None) | Err(StorageError::Deleted { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(rows)
    }

    /// Check live references while holding shared row locks until transaction
    /// completion. An unlocked existence check cannot replace this operation.
    async fn lock_references(
        &mut self,
        _groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        Err(StorageError::transaction_error(
            "Reference locking is not supported",
        ))
    }

    /// Read and hold the exact target body stable until commit/rollback. Used
    /// to compare reference conformance snapshots validated outside the pool.
    async fn lock_reference_snapshot(
        &mut self,
        _reference: &octofhir_core::FhirReference,
    ) -> Result<Option<Value>, StorageError> {
        Err(StorageError::transaction_error(
            "Reference snapshot locking is not supported",
        ))
    }

    /// Lock unique target bodies in batches, including exact historical
    /// versions. Missing targets are absent from the returned map.
    async fn lock_reference_snapshots(
        &mut self,
        references: &[octofhir_core::FhirReference],
    ) -> Result<std::collections::HashMap<String, Value>, StorageError> {
        let mut snapshots = std::collections::HashMap::new();
        for reference in references {
            if let Some(body) = self.lock_reference_snapshot(reference).await? {
                snapshots.insert(reference.to_versioned(), body);
            }
        }
        Ok(snapshots)
    }

    /// Lock the exact retained version of each literal reference. A live row
    /// with the same ID cannot substitute for the requested history version.
    async fn lock_reference_versions(
        &mut self,
        _references: &[octofhir_core::FhirReference],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        Err(StorageError::transaction_error(
            "Versioned reference locking is not supported",
        ))
    }

    /// Batch existence check using the same checked-out connection as the
    /// subsequent transactional write.
    async fn exists_many_grouped(
        &mut self,
        groups: &[(String, Vec<String>)],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        let mut found = std::collections::HashSet::new();
        for (resource_type, ids) in groups {
            for id in ids {
                if self.read(resource_type, id).await?.is_some() {
                    found.insert(format!("{resource_type}/{id}"));
                }
            }
        }
        Ok(found)
    }

    /// Searches for resources within this transaction.
    ///
    /// Search results must include uncommitted changes made earlier in the same transaction.
    async fn search(
        &self,
        resource_type: &str,
        params: &SearchParams,
    ) -> Result<SearchResult, StorageError>;

    /// Search multiple types with one global page and separate inline results.
    /// All primary rows, totals and inline hops must see this transaction's writes.
    /// Server callers prepare authorization and terminology before checking out
    /// the connection. Backends must not fall back to another pool connection.
    async fn search_system_raw(
        &self,
        _resource_types: &[&str],
        _params: &SearchParams,
        _include_limits: IncludeLimits,
        _strict: bool,
    ) -> Result<RawSearchResult, StorageError> {
        Err(StorageError::transaction_error(
            "Backend does not support transactional aggregate search",
        ))
    }

    /// Execute native search with application snapshot policies.
    ///
    /// Snapshot policies run before pagination/totals and at every include hop.
    /// This must use the same checked-out transaction as the resource writes.
    async fn search_system_raw_authorized(
        &self,
        resource_types: &[&str],
        params: &SearchParams,
        include_limits: IncludeLimits,
        strict: bool,
        authorization: crate::RawSearchAuthorization<'_>,
    ) -> Result<RawSearchResult, StorageError> {
        if authorization.main.is_none() && authorization.included.is_none() {
            return self
                .search_system_raw(resource_types, params, include_limits, strict)
                .await;
        }
        Err(StorageError::transaction_error(
            "Backend does not support transactional snapshot-authorized search",
        ))
    }

    /// Resolve independent prepared conditional predicates with native batching.
    /// Results correspond to input positions and contain at most two complete
    /// snapshots each. Trusted grants apply before each predicate's LIMIT;
    /// client result controls cannot alter cardinality. Never use another pool
    /// connection or fall back to a query per predicate.
    async fn search_conditional_batch(
        &self,
        _predicates: &[(String, SearchParams)],
    ) -> Result<Vec<Vec<StoredResource>>, StorageError> {
        Err(StorageError::transaction_error(
            "Backend does not support batched conditional search",
        ))
    }

    /// Reserve metadata without resource/history/event writes, or adopt a
    /// trusted reservation made by this request's validation preview.
    async fn reserve_write_metadata(
        &mut self,
        _planned: Option<&crate::TransactionWriteMetadata>,
    ) -> Result<crate::TransactionWriteMetadata, StorageError> {
        Err(StorageError::transaction_error(
            "Backend does not support planned write metadata",
        ))
    }

    /// Search the proposed graph with the same native predicates as saved rows.
    /// The overlay has no writes, history, events or DDL. Every identity occurs
    /// once; its old body is excluded before independent bounded matching.
    async fn search_proposed_conditional_batch(
        &self,
        _predicates: &[(String, SearchParams)],
        _proposed: &[ProposedResource],
    ) -> Result<Vec<Vec<StoredResource>>, StorageError> {
        Err(StorageError::transaction_error(
            "Backend does not support proposed graph search",
        ))
    }

    /// Independent candidate identity domains with a lookahead row per predicate.
    /// This is a native grouped query over the same proposed graph. The caller
    /// must reject domains larger than `max_candidates`, never truncate them.
    async fn search_proposed_conditional_candidates(
        &self,
        _predicates: &[(String, SearchParams)],
        _proposed: &[ProposedResource],
        _max_candidates: usize,
    ) -> Result<Vec<Vec<String>>, StorageError> {
        Err(StorageError::transaction_error(
            "Backend does not support conditional graph candidate search",
        ))
    }

    /// Bulk-creates many resources of the same `resource_type` within this
    /// transaction.
    ///
    /// All resources must share the same `resourceType` (or be missing one,
    /// in which case `resource_type` is set on the stored resource). Backends
    /// SHOULD use a single batched INSERT round-trip and a single search-index
    /// flush. The default implementation falls back to `create()` per resource
    /// for backends that don't support batching.
    async fn create_batch(
        &mut self,
        _resource_type: &str,
        resources: Vec<Value>,
    ) -> Result<Vec<StoredResource>, StorageError> {
        let mut out = Vec::with_capacity(resources.len());
        for r in &resources {
            out.push(self.create(r).await?);
        }
        Ok(out)
    }

    /// Bulk-updates many resources of the same `resource_type` within this
    /// transaction.
    ///
    /// Every resource must carry an `id`, and the ids must be distinct — a
    /// set-based UPDATE cannot apply two revisions of the same row in order.
    /// Resources whose id does not exist are *not* an error: they are reported
    /// back to the caller (via the missing-id list) so it can decide whether to
    /// create them (FHIR update-as-create) or fail.
    ///
    /// Returns the updated resources plus the ids that matched no live row.
    /// The default implementation falls back to `update()` per resource.
    async fn update_batch(
        &mut self,
        resource_type: &str,
        resources: &[Value],
    ) -> Result<BatchUpdateOutcome, StorageError> {
        let mut updated = Vec::with_capacity(resources.len());
        let mut previous = Vec::with_capacity(resources.len());
        let mut missing = Vec::new();
        for r in resources {
            let snapshot = self
                .read_for_update(resource_type, r["id"].as_str().unwrap_or_default())
                .await?;
            match self.update(r, None).await {
                Ok(stored) => {
                    if let Some(snapshot) = snapshot {
                        previous.push(snapshot);
                    }
                    updated.push(stored);
                }
                Err(StorageError::NotFound { .. }) => {
                    missing.push(r["id"].as_str().unwrap_or_default().to_string());
                }
                Err(e) => return Err(e),
            }
        }
        let _ = resource_type;
        Ok(BatchUpdateOutcome {
            updated,
            previous,
            missing,
        })
    }

    /// Bulk-deletes many resources of the same `resource_type` within this
    /// transaction while returning exact preceding snapshots and deletion
    /// revisions. Missing identities yield no snapshots or mutation events.
    async fn delete_batch_with_snapshots(
        &mut self,
        _resource_type: &str,
        _ids: &[String],
    ) -> Result<Vec<crate::DeletedResource>, StorageError> {
        Err(StorageError::transaction_error(
            "Atomic deletion snapshots are not supported",
        ))
    }

    /// Bulk-deletes many resources of the same `resource_type` within this
    /// transaction.
    ///
    /// Deletion is idempotent per FHIR, so ids that do not exist are silently
    /// ignored. Returns only identities actually deleted, once each, so callers
    /// can emit mutation events without another read. The default implementation
    /// locks each distinct live row before deleting it; backends should override
    /// this with a native DELETE RETURNING query where available.
    async fn delete_batch(
        &mut self,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<String>, StorageError> {
        let mut deleted = Vec::new();
        for id in ids.iter().collect::<std::collections::BTreeSet<_>>() {
            match self.read_for_update(resource_type, id).await {
                Ok(Some(_)) => {
                    self.delete(resource_type, id).await?;
                    deleted.push(id.clone());
                }
                Ok(None) | Err(StorageError::Deleted { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(deleted)
    }
}

/// Result of [`Transaction::update_batch`].
#[derive(Debug, Default)]
pub struct BatchUpdateOutcome {
    /// Resources that matched an existing row and were updated.
    pub updated: Vec<StoredResource>,
    /// Exact snapshots locked before the updates, for lifecycle consumers.
    pub previous: Vec<StoredResource>,
    /// Ids from the input that matched no live row.
    pub missing: Vec<String>,
}

/// Extension trait for storage with capability queries.
///
/// This trait provides additional methods for querying storage capabilities.
pub trait StorageCapabilities {
    /// Returns whether this storage supports version reads (`vread`).
    fn supports_vread(&self) -> bool {
        true
    }

    /// Returns whether this storage supports history queries.
    fn supports_history(&self) -> bool {
        true
    }

    /// Returns the supported search parameters for a resource type.
    ///
    /// Returns `None` if the resource type is not supported or if
    /// all standard FHIR search parameters are supported.
    fn supported_search_params(&self, _resource_type: &str) -> Option<Vec<String>> {
        None
    }
}

// ==================== Conformance Storage ====================

/// Storage trait for FHIR conformance resources (StructureDefinitions, ValueSets, etc.)
///
/// This trait provides CRUD operations for conformance resources stored in the
/// internal OctoFHIR schema. These resources define custom resource types like
/// App, CustomOperation, and their associated terminology.
///
/// # Hot-Reload Support
///
/// Implementations should support change notifications for hot-reload functionality.
/// When a conformance resource is modified, subscribers should be notified so they
/// can update their caches (e.g., canonical manager, FHIRSchema validator).
#[async_trait]
pub trait ConformanceStorage: Send + Sync {
    // ==================== StructureDefinition ====================

    /// Lists all StructureDefinitions.
    async fn list_structure_definitions(&self) -> Result<Vec<Value>, StorageError>;

    /// Gets a StructureDefinition by its canonical URL.
    async fn get_structure_definition_by_url(
        &self,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Value>, StorageError>;

    /// Gets a StructureDefinition by its database ID.
    async fn get_structure_definition(&self, id: &str) -> Result<Option<Value>, StorageError>;

    /// Creates a new StructureDefinition.
    async fn create_structure_definition(&self, resource: &Value) -> Result<Value, StorageError>;

    /// Updates an existing StructureDefinition.
    async fn update_structure_definition(
        &self,
        id: &str,
        resource: &Value,
    ) -> Result<Value, StorageError>;

    /// Deletes a StructureDefinition by ID.
    async fn delete_structure_definition(&self, id: &str) -> Result<(), StorageError>;

    // ==================== ValueSet ====================

    /// Lists all ValueSets.
    async fn list_value_sets(&self) -> Result<Vec<Value>, StorageError>;

    /// Gets a ValueSet by its canonical URL.
    async fn get_value_set_by_url(
        &self,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Value>, StorageError>;

    /// Gets a ValueSet by its database ID.
    async fn get_value_set(&self, id: &str) -> Result<Option<Value>, StorageError>;

    /// Creates a new ValueSet.
    async fn create_value_set(&self, resource: &Value) -> Result<Value, StorageError>;

    /// Updates an existing ValueSet.
    async fn update_value_set(&self, id: &str, resource: &Value) -> Result<Value, StorageError>;

    /// Deletes a ValueSet by ID.
    async fn delete_value_set(&self, id: &str) -> Result<(), StorageError>;

    // ==================== CodeSystem ====================

    /// Lists all CodeSystems.
    async fn list_code_systems(&self) -> Result<Vec<Value>, StorageError>;

    /// Gets a CodeSystem by its canonical URL.
    async fn get_code_system_by_url(
        &self,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Value>, StorageError>;

    /// Gets a CodeSystem by its database ID.
    async fn get_code_system(&self, id: &str) -> Result<Option<Value>, StorageError>;

    /// Creates a new CodeSystem.
    async fn create_code_system(&self, resource: &Value) -> Result<Value, StorageError>;

    /// Updates an existing CodeSystem.
    async fn update_code_system(&self, id: &str, resource: &Value) -> Result<Value, StorageError>;

    /// Deletes a CodeSystem by ID.
    async fn delete_code_system(&self, id: &str) -> Result<(), StorageError>;

    // ==================== SearchParameter ====================

    /// Lists all SearchParameters.
    async fn list_search_parameters(&self) -> Result<Vec<Value>, StorageError>;

    /// Gets a SearchParameter by its canonical URL.
    async fn get_search_parameter_by_url(
        &self,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Value>, StorageError>;

    /// Gets SearchParameters for a specific resource type.
    async fn get_search_parameters_for_resource(
        &self,
        resource_type: &str,
    ) -> Result<Vec<Value>, StorageError>;

    /// Gets a SearchParameter by its database ID.
    async fn get_search_parameter(&self, id: &str) -> Result<Option<Value>, StorageError>;

    /// Creates a new SearchParameter.
    async fn create_search_parameter(&self, resource: &Value) -> Result<Value, StorageError>;

    /// Updates an existing SearchParameter.
    async fn update_search_parameter(
        &self,
        id: &str,
        resource: &Value,
    ) -> Result<Value, StorageError>;

    /// Deletes a SearchParameter by ID.
    async fn delete_search_parameter(&self, id: &str) -> Result<(), StorageError>;

    // ==================== Bulk Operations ====================

    /// Loads all conformance resources (for cache initialization).
    ///
    /// Returns a tuple of (StructureDefinitions, ValueSets, CodeSystems, SearchParameters).
    async fn load_all_conformance(
        &self,
    ) -> Result<(Vec<Value>, Vec<Value>, Vec<Value>, Vec<Value>), StorageError>;
}

/// Notification about a conformance resource change.
#[derive(Debug, Clone)]
pub struct ConformanceChangeEvent {
    /// The type of conformance resource (StructureDefinition, ValueSet, etc.)
    pub resource_type: String,
    /// The operation that was performed
    pub operation: ConformanceChangeOp,
    /// The database ID of the resource
    pub id: String,
    /// The canonical URL of the resource (if available)
    pub url: Option<String>,
}

/// Type of conformance change operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConformanceChangeOp {
    /// Resource was created
    Insert,
    /// Resource was updated
    Update,
    /// Resource was deleted
    Delete,
}

// Ensure traits are object-safe by using them as trait objects
#[cfg(test)]
mod tests {
    use super::*;

    // Compile-time test that FhirStorage is object-safe
    fn _assert_storage_object_safe(_: &dyn FhirStorage) {}

    // Compile-time test that Transaction is object-safe
    fn _assert_transaction_object_safe(_: &dyn Transaction) {}

    // Compile-time test that StorageCapabilities is object-safe
    fn _assert_capabilities_object_safe(_: &dyn StorageCapabilities) {}

    // Compile-time test that ConformanceStorage is object-safe
    fn _assert_conformance_storage_object_safe(_: &dyn ConformanceStorage) {}
}
