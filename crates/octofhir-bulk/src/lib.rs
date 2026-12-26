//! FHIR Bulk Data Access export protocol and job tracking.
//!
//! The host supplies storage destination validation and handles authorization.
//! This crate owns the protocol rules and the on-disk manifest page format.

pub mod manifest;
mod params;
mod selection;
pub mod status;

pub use params::parse_params;
pub use selection::{block_owners, latest_provenance};

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

use dashmap::{DashMap, mapref::entry::Entry};
use uuid::Uuid;

/// Version of the Bulk Data Access IG that `$export` follows.
///
/// STU 4 removes parts of STU 3 rather than adding to it, so one endpoint cannot
/// be exact for both: GET kick-off, comma-delimited values and the `request`
/// manifest field are gone, `error` became `outcome`, and `includeAssociatedData`
/// became a Coding. `$bulk-submit` only adds operations and is independent of this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BulkSpecVersion {
    /// Published STU 3 (3.0.0): GET and POST kick-off, `error` in the manifest.
    #[default]
    Stu3,
    /// STU 4 (4.0.0-ballot): POST kick-off only, `outcome` in the manifest.
    Stu4,
}

impl BulkSpecVersion {
    /// Version of the OperationDefinitions this mode implements.
    pub fn ig_version(self) -> &'static str {
        match self {
            Self::Stu3 => "3.0.0",
            Self::Stu4 => "4.0.0-ballot",
        }
    }
}

/// Remembers when each job was last polled, for the IG's advice to answer too frequent
/// status requests with 429. State per instance: a stricter limit than needed is the
/// worst a replica can cause, and a client that honours `Retry-After` never sees it.
#[derive(Default)]
pub struct PollGate(DashMap<Uuid, Instant>);

/// Jobs remembered before finished ones are forgotten.
const POLL_GATE_CAPACITY: usize = 4096;

impl PollGate {
    /// Records a poll. Returns the seconds to wait when it comes too soon.
    pub fn check(&self, job: Uuid, interval_ms: u64) -> Option<u64> {
        if interval_ms == 0 {
            return None;
        }
        let interval = Duration::from_millis(interval_ms);
        let now = Instant::now();
        if self.0.len() >= POLL_GATE_CAPACITY {
            self.0
                .retain(|_, polled| now.duration_since(*polled) < interval);
        }
        match self.0.entry(job) {
            Entry::Occupied(mut entry) => {
                if now.duration_since(*entry.get()) < interval {
                    return Some(interval.as_secs().max(1));
                }
                entry.insert(now);
                None
            }
            Entry::Vacant(entry) => {
                entry.insert(now);
                None
            }
        }
    }
}

/// NDJSON content type as per Bulk Data specification
pub const NDJSON_CONTENT_TYPE: &str = "application/fhir+ndjson";

/// Default output format
pub const DEFAULT_OUTPUT_FORMAT: &str = "application/fhir+ndjson";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polls_inside_the_interval_are_refused_per_job() {
        let gate = PollGate::default();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(gate.check(first, 60_000), None);
        assert_eq!(gate.check(first, 60_000), Some(60));
        assert_eq!(gate.check(second, 60_000), None);
        assert_eq!(gate.check(first, 0), None, "0 turns the check off");
    }
}
