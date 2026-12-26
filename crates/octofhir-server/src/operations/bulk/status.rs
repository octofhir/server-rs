//! Bind the protocol types to the server's validated storage destination.

use crate::config::BulkExportS3Config;
use octofhir_bulk::status;
pub use octofhir_bulk::status::{
    AssociatedData, BulkExportLevel, BulkExportManifest, BulkExportOutput, BulkExportStatus,
};

pub type BulkExportParams = status::BulkExportParams<BulkExportS3Config>;
pub type BulkExportJob = status::BulkExportJob<BulkExportS3Config>;
