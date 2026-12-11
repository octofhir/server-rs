//! FHIR Operations Framework
//!
//! This module provides the infrastructure for loading, registering, and
//! routing FHIR operations. It supports system-level, type-level, and
//! instance-level operations as defined in OperationDefinition resources.
//!
//! # Architecture
//!
//! The operations framework consists of several components:
//!
//! - **OperationDefinition**: Core types representing FHIR operation definitions
//! - **OperationRegistry**: Storage and lookup for registered operations
//! - **OperationHandler**: Trait for implementing operation logic
//! - **OperationParams**: Parameter extraction from HTTP requests
//! - **Loader**: Loading operations from the canonical manager
//! - **Router**: HTTP handlers for operation endpoints
//!
//! # Example
//!
//! ```ignore
//! use octofhir_server::operations::{OperationHandler, OperationError, OperationRegistry};
//!
//! struct ValidateHandler;
//!
//! #[async_trait::async_trait]
//! impl OperationHandler for ValidateHandler {
//!     fn code(&self) -> &str {
//!         "validate"
//!     }
//!
//!     async fn handle_type(
//!         &self,
//!         state: &AppState,
//!         context: &OperationContext,
//!         resource_type: &str,
//!         params: &serde_json::Value,
//!     ) -> Result<serde_json::Value, OperationError> {
//!         // Implementation
//!         Ok(serde_json::json!({"resourceType": "OperationOutcome"}))
//!     }
//! }
//! ```

pub mod auth_session;
pub mod bulk;
mod care_dates;
pub mod ccda;
pub mod context;
pub mod cql;
pub mod data_requirements;
pub mod db_console_api;
pub mod definition;
pub mod dicom;
pub(crate) mod dicom_sync;
pub(crate) mod dicom_ups;
pub mod evaluate_measure;
pub mod everything;
pub mod expunge;
pub mod fhirpath;
pub mod fml;
pub mod graph;
pub(crate) mod group;
pub mod handler;
mod hl7v2_convert;
mod hl7v2_oru;
mod hl7v2_patient;
pub mod loader;
pub mod meta;
pub mod notifications;
pub mod params;
mod patient_link;
mod patient_match;
pub mod purge;
pub mod registry;
pub mod router;
pub mod sof;
pub mod sql;
pub mod summary;
pub mod terminology;
pub mod validate;
pub(crate) mod validation_reference;
mod validation_write;
pub mod versions;

// Re-export main types for convenience
pub use bulk::{
    BulkExportJob, BulkExportLevel, BulkExportManifest, BulkExportStatus, BulkSubmitOperation,
    BulkSubmitStatusOperation, ExportOperation, ImportOperation, cleanup_expired_exports,
    execute_bulk_export, execute_bulk_import, execute_bulk_submit, execute_bulk_submit_revert,
};
pub use context::OperationContext;
pub use cql::CqlOperation;
pub use data_requirements::DataRequirementsOperation;
pub use definition::{OperationDefinition, OperationKind, OperationParameter, ParameterUse};
pub use evaluate_measure::{EvaluateMeasureOperation, EvaluateOperation};
pub use everything::EverythingOperation;
pub use fhirpath::FhirPathOperation;
pub use fml::{ConvertOperation, ExtractOperation, TransformOperation};
pub use graph::GraphOperation;
pub use handler::{DynOperationHandler, OperationError, OperationHandler};
pub use loader::{LoadError, load_operations};
pub use meta::{MetaAddOperation, MetaDeleteOperation, MetaOperation};
pub use params::OperationParams;
pub use registry::OperationRegistry;
pub use router::{
    compartment_post_handler, delete_compartment_history_handler, delete_instance_history_handler,
    delete_version_handler, instance_operation_handler, instance_operation_or_history_handler,
    is_operation, merged_root_get_handler, merged_root_post_handler, merged_type_get_handler,
    merged_type_post_handler, system_operation_handler, type_operation_handler,
};
pub use sof::{
    SqlDescribeOperation, SqlExportOperation, SqlRunOperation, ViewDefinitionRunOperation,
    ViewDefinitionRunSpecOperation, ViewDefinitionSqlOperation, execute_sql_export,
    execute_viewdefinition_export,
};
pub use terminology::{
    ClosureOperation, ExpandOperation, LookupOperation, SubsumesOperation, TranslateOperation,
    ValidateCodeOperation,
};
pub use validate::{Issue, Severity, ValidateOperation};

use std::collections::HashMap;
use std::sync::Arc;

use crate::server::SharedModelProvider;
use octofhir_fhirpath::FhirPathEngine;

/// Registers the core FHIR operations.
///
/// This function creates and registers handlers for:
/// - `$validate` - Resource validation
/// - `$meta` - Get resource metadata
/// - `$meta-add` - Add metadata elements
/// - `$meta-delete` - Remove metadata elements
/// - `$everything` - Retrieve complete record for Patient, Encounter, or Group
/// - `$export` - Bulk data export (system, patient, group, ViewDefinition level)
/// - `$run` - Execute ViewDefinition synchronously (SQL on FHIR)
/// - `$sql` - Generate SQL from ViewDefinition (SQL on FHIR)
///
/// # Arguments
///
/// * `fhirpath_engine` - The FHIRPath engine for validation constraints
/// * `model_provider` - The schema provider for type information
/// * `bulk_export_config` - Configuration for bulk export operations
///
/// # Returns
///
/// A HashMap mapping operation codes to their handlers.
pub fn register_core_operations(
    fhirpath_engine: Arc<FhirPathEngine>,
    model_provider: SharedModelProvider,
) -> HashMap<String, DynOperationHandler> {
    register_core_operations_with_config(
        fhirpath_engine,
        model_provider,
        crate::config::BulkExportConfig::default(),
    )
}

/// Registers core operations with explicit bulk export configuration.
pub fn register_core_operations_with_config(
    fhirpath_engine: Arc<FhirPathEngine>,
    model_provider: SharedModelProvider,
    bulk_export_config: crate::config::BulkExportConfig,
) -> HashMap<String, DynOperationHandler> {
    register_core_operations_full(
        fhirpath_engine,
        model_provider,
        bulk_export_config,
        crate::config::SqlOnFhirConfig::default(),
        false, // CQL disabled by default
    )
}

/// Registers core operations with all configuration options.
pub fn register_core_operations_full(
    fhirpath_engine: Arc<FhirPathEngine>,
    model_provider: SharedModelProvider,
    bulk_export_config: crate::config::BulkExportConfig,
    sql_on_fhir_config: crate::config::SqlOnFhirConfig,
    cql_enabled: bool,
) -> HashMap<String, DynOperationHandler> {
    register_core_operations_all(
        fhirpath_engine,
        model_provider,
        bulk_export_config,
        sql_on_fhir_config,
        cql_enabled,
        crate::config::BulkImportConfig::default(),
        crate::config::BulkSubmitConfig::default(),
        crate::config::FmlConfig::default(),
    )
}

/// Registers core operations with all configuration options.
pub fn register_core_operations_all(
    fhirpath_engine: Arc<FhirPathEngine>,
    model_provider: SharedModelProvider,
    bulk_export_config: crate::config::BulkExportConfig,
    sql_on_fhir_config: crate::config::SqlOnFhirConfig,
    cql_enabled: bool,
    bulk_import_config: crate::config::BulkImportConfig,
    bulk_submit_config: crate::config::BulkSubmitConfig,
    fml_config: crate::config::FmlConfig,
) -> HashMap<String, DynOperationHandler> {
    let mut handlers: HashMap<String, DynOperationHandler> = HashMap::new();

    handlers.insert("dicom-import".into(), Arc::new(dicom::DicomImportOperation));
    handlers.insert("dicom-ups".into(), Arc::new(dicom_ups::DicomUpsOperation));
    handlers.insert("dicom-notify".into(), Arc::new(dicom_sync::DicomNotify));
    handlers.insert("dicom-discover".into(), Arc::new(dicom_sync::DicomDiscover));
    handlers.insert(
        "dicom-sync-status".into(),
        Arc::new(dicom_sync::DicomSyncStatus),
    );

    // $validate operation
    handlers.insert(
        "validate".to_string(),
        Arc::new(ValidateOperation::new(
            fhirpath_engine.clone(),
            model_provider.clone(),
        )),
    );

    // $meta operations
    handlers.insert("meta".to_string(), Arc::new(MetaOperation));
    handlers.insert("meta-add".to_string(), Arc::new(MetaAddOperation));
    handlers.insert("meta-delete".to_string(), Arc::new(MetaDeleteOperation));

    // $everything operation
    handlers.insert(
        "everything".to_string(),
        Arc::new(EverythingOperation::new()),
    );
    handlers.insert("match".to_string(), Arc::new(patient_match::PatientMatch));
    handlers.insert("link-patients".into(), Arc::new(patient_link::PatientLink));
    handlers.insert(
        "hl7v2-to-patient".to_string(),
        Arc::new(hl7v2_patient::Hl7v2ToPatient),
    );

    // Terminology operations
    handlers.insert("expand".to_string(), Arc::new(ExpandOperation::new()));
    handlers.insert(
        "validate-code".to_string(),
        Arc::new(ValidateCodeOperation::new()),
    );
    handlers.insert("lookup".to_string(), Arc::new(LookupOperation::new()));
    handlers.insert("subsumes".to_string(), Arc::new(SubsumesOperation::new()));
    handlers.insert("translate".to_string(), Arc::new(TranslateOperation::new()));
    handlers.insert("closure".to_string(), Arc::new(ClosureOperation::new()));

    // $export operation (Bulk Data Access + ViewDefinition/SQL on FHIR)
    // The unified ExportOperation handles:
    // - /$export (system level)
    // - /Patient/$export (patient level)
    // - /Group/{id}/$export (group level)
    // - /ViewDefinition/$export (SQL on FHIR type level)
    // - /ViewDefinition/{id}/$export (SQL on FHIR instance level)
    // $sql-export (SQL on FHIR v3): subjects of any kind as one async job.
    handlers.insert(
        "sql-export".to_string(),
        Arc::new(SqlExportOperation::new(
            sql_on_fhir_config.enabled,
            bulk_export_config.clone(),
        )),
    );
    let view_export = sql_on_fhir_config.enabled && sql_on_fhir_config.viewdefinition_export;
    if bulk_export_config.enabled || view_export {
        handlers.insert(
            "export".to_string(),
            Arc::new(ExportOperation::with_sql_on_fhir(
                bulk_export_config,
                view_export,
            )),
        );
    }

    // SQL on FHIR operations ($run, $sql on ViewDefinition)
    // Always register - the handlers check if feature is enabled
    handlers.insert(
        "run".to_string(),
        Arc::new(ViewDefinitionRunOperation::new(sql_on_fhir_config.enabled)),
    );
    handlers.insert(
        "sql".to_string(),
        Arc::new(ViewDefinitionSqlOperation::new(sql_on_fhir_config.enabled)),
    );
    // $viewdefinition-run as the SQL on FHIR IG defines it (system, type and
    // instance level; the rows in the requested format).
    handlers.insert(
        "viewdefinition-run".to_string(),
        Arc::new(ViewDefinitionRunSpecOperation::new(
            sql_on_fhir_config.enabled,
        )),
    );
    // $sql-run (SQL on FHIR v3): ViewDefinition, SQLQuery and SQLView subjects.
    handlers.insert(
        "sql-run".to_string(),
        Arc::new(SqlRunOperation::new(sql_on_fhir_config.enabled)),
    );
    // $sql-describe (console): the columns and dependencies of a $sql-run subject.
    handlers.insert(
        "sql-describe".to_string(),
        Arc::new(SqlDescribeOperation::new(sql_on_fhir_config.enabled)),
    );

    // Notification operations
    handlers.insert(
        "resend".to_string(),
        Arc::new(notifications::ResendOperation),
    );
    handlers.insert(
        "resend-all".to_string(),
        Arc::new(notifications::ResendAllOperation),
    );
    handlers.insert("stats".to_string(), Arc::new(notifications::StatsOperation));
    handlers.insert("send".to_string(), Arc::new(notifications::SendOperation));
    handlers.insert(
        "cancel".to_string(),
        Arc::new(notifications::CancelOperation),
    );

    // Subscription $status operation
    handlers.insert(
        "status".to_string(),
        Arc::new(crate::subscriptions::operations::StatusOperation),
    );

    // $fhirpath operation
    handlers.insert("fhirpath".to_string(), Arc::new(FhirPathOperation::new()));

    // CQL expression operation and measure evaluation on it
    if cql_enabled {
        tracing::info!("Registering CQL operations (cql_enabled=true)");
        handlers.insert("cql".to_string(), Arc::new(CqlOperation::new()));
        handlers.insert(
            "evaluate-measure".to_string(),
            Arc::new(EvaluateMeasureOperation::new()),
        );
        handlers.insert("evaluate".to_string(), Arc::new(EvaluateOperation));
        handlers.insert(
            "data-requirements".to_string(),
            Arc::new(DataRequirementsOperation),
        );
        tracing::info!("CQL operations registered");
    } else {
        tracing::info!("CQL operations NOT registered (cql_enabled=false)");
    }

    // $import operation
    handlers.insert(
        "import".to_string(),
        Arc::new(ImportOperation::new(bulk_import_config)),
    );

    // $bulk-submit and $bulk-submit-status (Bulk Data Access IG, STU 4 ballot)
    handlers.insert(
        "bulk-submit".to_string(),
        Arc::new(BulkSubmitOperation::new(bulk_submit_config.clone())),
    );
    handlers.insert(
        "bulk-submit-status".to_string(),
        Arc::new(BulkSubmitStatusOperation::new(bulk_submit_config)),
    );

    // $graph operation
    handlers.insert("graph".to_string(), Arc::new(GraphOperation::new()));

    // $expunge operation
    handlers.insert("expunge".to_string(), Arc::new(expunge::ExpungeOperation));

    // Patient/$purge and Group/$purge (the definitions come with the R6 package)
    handlers.insert("purge".to_string(), Arc::new(purge::PurgeOperation));

    // $versions
    handlers.insert(
        "versions".to_string(),
        Arc::new(versions::VersionsOperation),
    );

    // Patient/$summary (International Patient Summary)
    handlers.insert("summary".to_string(), Arc::new(summary::SummaryOperation));

    // StructureMap/$transform, QuestionnaireResponse/$extract and $convert (FHIR Mapping Language)
    let fml_enabled = fml_config.enabled;
    let (transform, extract, convert) = fml::operations(fml_config);
    let transform = Arc::new(transform);
    handlers.insert(
        "hl7v2-convert".to_string(),
        Arc::new(hl7v2_convert::Hl7v2Convert::new(transform.clone())),
    );
    handlers.insert("transform".to_string(), transform);
    handlers.insert("extract".to_string(), Arc::new(extract));
    handlers.insert("convert".to_string(), Arc::new(convert));

    // $ccda-to-fhir and $fhir-to-ccda (C-CDA documents as Binary, FML maps)
    if fml_enabled {
        let (to_fhir, to_cda) = ccda::operations();
        handlers.insert("ccda-to-fhir".to_string(), Arc::new(to_fhir));
        handlers.insert("fhir-to-ccda".to_string(), Arc::new(to_cda));
    }

    handlers
}

pub(crate) fn register_patient_identity_definitions(registry: &mut OperationRegistry) {
    if registry.get_type_operation("Patient", "match").is_none() {
        registry.register(patient_match::definition());
    }
    registry.register(patient_link::definition());
    registry.register(hl7v2_patient::definition());
    registry.register(hl7v2_convert::definition());
}

/// Bulk operations have distinct standard definitions for their invocation
/// levels, even though the callable FHIR code is shared.
pub(crate) fn register_export_definitions(
    registry: &mut OperationRegistry,
    bulk_enabled: bool,
    sof_enabled: bool,
    submit_enabled: bool,
) {
    registry.register(OperationDefinition {
        code: "expunge".into(),
        url: "http://octofhir.org/OperationDefinition/expunge".into(),
        kind: OperationKind::Operation,
        system: false,
        type_level: false,
        instance: true,
        resource: vec!["Resource".into()],
        parameters: vec![],
        affects_state: true,
    });
    registry.register(OperationDefinition {
        code: "summary".into(),
        url: "http://hl7.org/fhir/uv/ips/OperationDefinition/summary".into(),
        kind: OperationKind::Operation,
        system: false,
        type_level: true,
        instance: true,
        resource: vec!["Patient".into()],
        parameters: vec![],
        affects_state: false,
    });
    // The notification queue: `Notification` is no FHIR resource, only where these live.
    for (code, type_level, instance, affects_state) in [
        ("send", true, false, true),
        ("stats", true, false, false),
        ("resend-all", true, false, true),
        ("resend", false, true, true),
        ("cancel", false, true, true),
    ] {
        registry.register(OperationDefinition {
            code: code.into(),
            url: format!("http://octofhir.org/OperationDefinition/notification-{code}"),
            kind: OperationKind::Operation,
            system: false,
            type_level,
            instance,
            resource: vec!["Notification".into()],
            parameters: vec![],
            affects_state,
        });
    }
    if submit_enabled {
        for (code, affects_state) in [("bulk-submit", true), ("bulk-submit-status", true)] {
            registry.register(OperationDefinition {
                code: code.into(),
                url: format!("http://hl7.org/fhir/uv/bulkdata/OperationDefinition/{code}"),
                kind: OperationKind::Operation,
                system: true,
                type_level: false,
                instance: false,
                resource: vec![],
                parameters: vec![],
                affects_state,
            });
        }
    }
    if bulk_enabled {
        for (name, system, type_level, instance, resource) in [
            ("export", true, false, false, vec![]),
            ("patient-export", false, true, false, vec!["Patient".into()]),
            ("group-export", false, false, true, vec!["Group".into()]),
        ] {
            registry.register(OperationDefinition {
                code: "export".into(),
                url: format!("http://hl7.org/fhir/uv/bulkdata/OperationDefinition/{name}"),
                kind: OperationKind::Operation,
                system,
                type_level,
                instance,
                resource,
                parameters: vec![],
                affects_state: false,
            });
        }
        if sof_enabled {
            registry.register(OperationDefinition {
                code: "export".into(),
                url: "http://octofhir.org/OperationDefinition/ViewDefinition-export".into(),
                kind: OperationKind::Operation,
                system: false,
                type_level: true,
                instance: true,
                resource: vec!["ViewDefinition".into()],
                parameters: vec![],
                affects_state: false,
            });
        }
    }
}
