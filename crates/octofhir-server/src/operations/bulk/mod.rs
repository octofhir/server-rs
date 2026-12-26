//! FHIR Bulk Data Export Implementation
//!
//! This module implements the FHIR Bulk Data Access IG ($export) specification
//! for exporting large datasets in NDJSON format.
//!
//! ## Supported Operations
//!
//! - `GET /$export` - System-level export (all resources)
//! - `GET /Patient/$export` - Patient-level export (patient compartment data)
//! - `GET /Group/{id}/$export` - Group-level export (group member data)
//!
//! ## Parameters
//!
//! - `_outputFormat` - Output format (only `application/fhir+ndjson` supported)
//! - `_since`, `_until` - Only resources updated in this window
//! - `_type` - Resource types to include
//! - `_typeFilter` - FHIR search queries per resource type
//! - `_elements` - Root elements to keep
//! - `patient` - Limits Patient and Group exports to these patients
//! - `includeAssociatedData` - Which Provenance resources to include
//! - `organizeOutputBy` - `Patient`: output files of per-patient resource blocks
//! - `allowPartialManifests` - Manifest pages, available while the job runs
//!
//! `bulk_export.spec_version` selects the IG version these follow; see
//! `docs/bulk-data-spec.md` for what each one requires of the server.
//!
//! ## Response Flow
//!
//! 1. Client requests `$export` with `Prefer: respond-async` header
//! 2. Server returns `202 Accepted` with `Content-Location` header pointing to status URL
//! 3. Client polls status endpoint (`GET /fhir/_async-status/{job-id}`)
//! 4. When complete, status returns manifest with file URLs
//! 5. Client downloads NDJSON files from manifest URLs
//!
//! ## References
//!
//! - [Bulk Data Access IG](http://hl7.org/fhir/uv/bulkdata/)
//! - [FHIR Asynchronous Request Pattern](http://hl7.org/fhir/async.html)

pub(crate) use octofhir_bulk::manifest;
pub use octofhir_bulk::{DEFAULT_OUTPUT_FORMAT, NDJSON_CONTENT_TYPE, PollGate};

mod export;
mod import;
pub(crate) mod s3;
mod status;
pub(crate) mod submit;
mod writer;

pub use export::{ExportOperation, execute_bulk_export};
pub use import::{ImportOperation, execute_bulk_import};
pub use status::{
    BulkExportJob, BulkExportLevel, BulkExportManifest, BulkExportOutput, BulkExportStatus,
};
pub use submit::{
    BulkSubmitOperation, BulkSubmitStatusOperation, execute_bulk_submit, execute_bulk_submit_revert,
};
pub use writer::{NdjsonWriter, cleanup_expired_exports};
