//! Bridge SQL on FHIR output and server operation errors.
use crate::operations::OperationError;
use octofhir_sof_output::OutputError;
pub(crate) use octofhir_sof_output::{
    ENVELOPE_KEY, Negotiated, OutputColumn, PARQUET_MEDIA_TYPE, render,
};

impl From<OutputError> for OperationError {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::InvalidParameters(message) => Self::InvalidParameters(message),
            OutputError::NotSupported(message) => Self::NotSupported(message),
            OutputError::Internal(message) => Self::Internal(message),
            OutputError::Unprocessable(message) => {
                Self::Api(octofhir_api::ApiError::unprocessable_entity(message, None))
            }
        }
    }
}

/// Whether the server's FHIR version has integer64 (R5 and later).
pub(crate) fn has_integer64(state: &crate::server::AppState) -> bool {
    !matches!(
        state.config.fhir.release(),
        Ok(octofhir_core::fhir::FhirVersion::R4 | octofhir_core::fhir::FhirVersion::R4B) | Err(_)
    )
}
