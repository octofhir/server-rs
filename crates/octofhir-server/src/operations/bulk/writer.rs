//! NDJSON file writer for bulk export
//!
//! Provides streaming NDJSON file writing with automatic file splitting
//! when resource limits are reached.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use thiserror::Error;
use tokio::fs::{self, File};
use tokio::io::{AsyncWriteExt, BufWriter};
use uuid::Uuid;

use super::s3::{ExportBucket, ObjectUpload};

/// Errors that can occur during NDJSON writing
#[derive(Debug, Error)]
pub enum NdjsonWriterError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Invalid export path: {0}")]
    InvalidPath(String),

    #[error("S3 export: {0}")]
    Upload(String),
}

/// NDJSON file writer with automatic file management
pub struct NdjsonWriter {
    /// Base directory for export files
    base_path: PathBuf,

    /// Job ID (used for directory naming)
    job_id: Uuid,
    /// Distinct attempts cannot overwrite or append to a stale worker's files.
    file_prefix: String,

    /// Maximum resources per file before splitting
    max_resources_per_file: usize,

    bucket: Option<Arc<ExportBucket>>,

    /// Current file writers by resource type
    writers: std::collections::HashMap<String, TypeWriter>,
}

/// A finished output file.
#[derive(Debug, Clone)]
pub(crate) struct ClosedFile {
    /// The name the file was written under: a resource type, or a section such as `outcome`.
    pub key: String,
    pub path: PathBuf,
    pub count: usize,
    pub bytes: u64,
}

/// Writer state for a specific resource type
struct TypeWriter {
    /// Resource type name
    resource_type: String,
    file_prefix: String,

    /// Current file index (for splitting)
    file_index: usize,

    /// Resources written to current file
    current_count: usize,

    /// Total resources written across all files
    total_count: usize,

    /// Bytes written to each file of `files`
    sizes: Vec<u64>,

    /// Files already handed out by [`NdjsonWriter::take_closed`]
    reported: usize,

    /// Current buffered file writer
    writer: Option<Output>,
    destination: Option<(Arc<ExportBucket>, Uuid)>,

    /// List of generated file paths
    files: Vec<(PathBuf, usize)>,

    /// Maximum resources per file
    max_per_file: usize,

    /// Job directory path
    job_dir: PathBuf,
}

enum Output {
    File(BufWriter<File>),
    S3(Box<ObjectUpload>),
}

impl Output {
    async fn write_all(&mut self, bytes: &[u8]) -> Result<(), NdjsonWriterError> {
        match self {
            Self::File(file) => Ok(file.write_all(bytes).await?),
            Self::S3(upload) => upload
                .write_all(bytes)
                .await
                .map_err(NdjsonWriterError::Upload),
        }
    }

    async fn finish(self) -> Result<(), NdjsonWriterError> {
        match self {
            Self::File(mut file) => Ok(file.flush().await?),
            Self::S3(upload) => upload.finish().await.map_err(NdjsonWriterError::Upload),
        }
    }
}

impl TypeWriter {
    fn new(
        resource_type: &str,
        job_dir: PathBuf,
        max_per_file: usize,
        file_prefix: String,
        destination: Option<(Arc<ExportBucket>, Uuid)>,
    ) -> Self {
        Self {
            resource_type: resource_type.to_string(),
            file_prefix,
            file_index: 0,
            current_count: 0,
            total_count: 0,
            sizes: Vec::new(),
            reported: 0,
            writer: None,
            destination,
            files: Vec::new(),
            max_per_file,
            job_dir,
        }
    }

    /// Get or create a writer for the current file
    async fn get_writer(&mut self) -> Result<&mut Output, NdjsonWriterError> {
        if self.writer.is_none() || self.current_count >= self.max_per_file {
            // Close current writer if exists
            if let Some(w) = self.writer.take() {
                w.finish().await?;
            }

            // Increment file index if we're splitting
            if self.current_count >= self.max_per_file {
                self.file_index += 1;
                self.current_count = 0;
            }

            // Create new file
            let filename = if self.file_index == 0 {
                format!("{}{}.ndjson", self.file_prefix, self.resource_type)
            } else {
                format!(
                    "{}{}.{}.ndjson",
                    self.file_prefix, self.resource_type, self.file_index
                )
            };

            let file_path = self.job_dir.join(&filename);
            let output = match &self.destination {
                Some((bucket, job_id)) => {
                    let url = bucket
                        .object_url(*job_id, &filename)
                        .map_err(NdjsonWriterError::Upload)?;
                    Output::S3(Box::new(ObjectUpload::new(bucket.clone(), url)))
                }
                None => Output::File(BufWriter::new(File::create(&file_path).await?)),
            };
            self.files.push((file_path, 0));
            self.sizes.push(0);
            self.writer = Some(output);
        }

        Ok(self.writer.as_mut().unwrap())
    }

    /// Write a resource to the NDJSON file
    async fn write_resource(&mut self, resource: &Value) -> Result<(), NdjsonWriterError> {
        self.get_writer().await?;
        self.append(resource).await
    }

    /// Write a line to the open file, past its limit if need be: a resource block
    /// stays in one file.
    async fn append(&mut self, resource: &Value) -> Result<(), NdjsonWriterError> {
        // Serialize to JSON and write as a single line
        let mut line = serde_json::to_vec(resource)?;
        line.push(b'\n');
        self.writer
            .as_mut()
            .expect("opened output file")
            .write_all(&line)
            .await?;

        self.current_count += 1;
        self.total_count += 1;
        self.files.last_mut().expect("opened output file").1 += 1;
        *self.sizes.last_mut().expect("opened output file") += line.len() as u64;

        Ok(())
    }

    /// Write a resource already serialized as one line of JSON.
    async fn write_raw(&mut self, json: &str) -> Result<(), NdjsonWriterError> {
        let writer = self.get_writer().await?;
        writer.write_all(json.as_bytes()).await?;
        writer.write_all(b"\n").await?;

        self.current_count += 1;
        self.total_count += 1;
        self.files.last_mut().expect("opened output file").1 += 1;
        *self.sizes.last_mut().expect("opened output file") += json.len() as u64 + 1;
        Ok(())
    }

    /// Flush and close the writer
    async fn finish(&mut self) -> Result<(), NdjsonWriterError> {
        if let Some(w) = self.writer.take() {
            w.finish().await?;
        }
        Ok(())
    }

    /// Files that will not change any more and were not handed out yet.
    fn take_closed(&mut self) -> Vec<ClosedFile> {
        let open = usize::from(self.writer.is_some());
        let end = self.files.len() - open;
        let closed = (self.reported..end)
            .map(|index| ClosedFile {
                key: self.resource_type.clone(),
                path: self.files[index].0.clone(),
                count: self.files[index].1,
                bytes: self.sizes[index],
            })
            .collect();
        self.reported = end;
        closed
    }

    /// Get list of generated files with their resource counts
    fn get_files(&self) -> Vec<(PathBuf, usize)> {
        self.files.clone()
    }
}

impl NdjsonWriter {
    /// Create a new NDJSON writer for a bulk export job
    pub async fn new(
        base_path: impl AsRef<Path>,
        job_id: Uuid,
        max_resources_per_file: usize,
    ) -> Result<Self, NdjsonWriterError> {
        Self::for_destination(base_path, job_id, max_resources_per_file, None).await
    }

    pub(super) async fn for_destination(
        base_path: impl AsRef<Path>,
        job_id: Uuid,
        max_resources_per_file: usize,
        bucket: Option<ExportBucket>,
    ) -> Result<Self, NdjsonWriterError> {
        let base_path = base_path.as_ref().to_path_buf();
        if max_resources_per_file == 0 {
            return Err(NdjsonWriterError::InvalidPath(
                "Export file resource limit must be positive".into(),
            ));
        }

        if bucket.is_none() {
            fs::create_dir_all(base_path.join(job_id.to_string())).await?;
        }

        Ok(Self {
            base_path,
            job_id,
            file_prefix: crate::async_jobs::current_execution_claim()
                .filter(|claim| claim.job_id == job_id)
                .map(|claim| format!("{}-", claim.execution_id))
                .unwrap_or_default(),
            max_resources_per_file,
            writers: std::collections::HashMap::new(),
            bucket: bucket.map(Arc::new),
        })
    }

    /// Disjoint resource types share the attempt prefix and S3 upload budget,
    /// but never share an open file or rotation counters.
    pub(super) fn for_independent_type(&self) -> Self {
        Self {
            base_path: self.base_path.clone(),
            job_id: self.job_id,
            file_prefix: self.file_prefix.clone(),
            max_resources_per_file: self.max_resources_per_file,
            bucket: self.bucket.clone(),
            writers: Default::default(),
        }
    }

    fn type_writer(&mut self, key: &str) -> &mut TypeWriter {
        // The common case is repeated writes of the same type. Only build a path
        // and clone the destination when a type is first encountered.
        if !self.writers.contains_key(key) {
            let writer = TypeWriter::new(
                key,
                self.job_dir(),
                self.max_resources_per_file,
                self.file_prefix.clone(),
                self.bucket.clone().map(|b| (b, self.job_id)),
            );
            self.writers.insert(key.to_owned(), writer);
        }
        self.writers.get_mut(key).expect("initialized type writer")
    }

    /// Write `lines` as one unit under `key`. A full file is rotated before the
    /// unit starts, never inside it.
    pub(crate) async fn write_block(
        &mut self,
        key: &str,
        lines: &[Value],
    ) -> Result<(), NdjsonWriterError> {
        let writer = self.type_writer(key);
        writer.get_writer().await?;
        for line in lines {
            writer.append(line).await?;
        }
        Ok(())
    }

    /// Close the open file under `key`; a later write starts a new one.
    pub(crate) async fn close(&mut self, key: &str) -> Result<(), NdjsonWriterError> {
        if let Some(writer) = self.writers.get_mut(key)
            && writer.writer.is_some()
        {
            writer.finish().await?;
            writer.file_index += 1;
            writer.current_count = 0;
        }
        Ok(())
    }

    /// Write JSON text as it came from the database, without parsing it: the export of
    /// a FHIR resource type holds no credentials, and nothing needs to change in it.
    pub(crate) async fn write_raw(
        &mut self,
        resource_type: &str,
        json: &str,
    ) -> Result<(), NdjsonWriterError> {
        self.type_writer(resource_type).write_raw(json).await
    }

    /// Close every open file.
    pub(crate) async fn close_all(&mut self) -> Result<(), NdjsonWriterError> {
        for writer in self.writers.values_mut() {
            writer.finish().await?;
        }
        Ok(())
    }

    /// Files finished since the last call, flushed and safe to hand to a client.
    pub(crate) fn take_closed(&mut self) -> Vec<ClosedFile> {
        let mut closed: Vec<_> = self
            .writers
            .values_mut()
            .flat_map(TypeWriter::take_closed)
            .collect();
        closed.sort_by(|left, right| left.path.cmp(&right.path));
        closed
    }

    /// Get the job directory path
    pub fn job_dir(&self) -> PathBuf {
        self.base_path.join(self.job_id.to_string())
    }

    /// Write a resource to the appropriate NDJSON file based on its type
    pub async fn write_resource(
        &mut self,
        resource_type: &str,
        resource: &Value,
    ) -> Result<(), NdjsonWriterError> {
        if resource_type.is_empty()
            || !resource_type
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(NdjsonWriterError::InvalidPath(
                "Invalid export resource type".into(),
            ));
        }
        let writer = self.type_writer(resource_type);

        // Exported files leave the server: credential hashes must not go with them.
        if crate::secrets::has_secrets(resource_type) {
            let mut scrubbed = resource.clone();
            crate::secrets::scrub(&mut scrubbed);
            return writer.write_resource(&scrubbed).await;
        }
        writer.write_resource(resource).await
    }

    /// Write multiple resources of the same type
    pub async fn write_resources(
        &mut self,
        resource_type: &str,
        resources: &[Value],
    ) -> Result<usize, NdjsonWriterError> {
        let mut count = 0;
        for resource in resources {
            self.write_resource(resource_type, resource).await?;
            count += 1;
        }
        Ok(count)
    }

    /// Finish writing and return file information
    ///
    /// Returns a map of resource type -> list of (file_path, count)
    pub async fn finish(
        mut self,
    ) -> Result<std::collections::HashMap<String, Vec<(PathBuf, usize)>>, NdjsonWriterError> {
        let mut result = std::collections::HashMap::new();

        for (resource_type, mut writer) in self.writers.drain() {
            writer.finish().await?;
            let files = writer.get_files();
            if !files.is_empty() {
                result.insert(resource_type, files);
            }
        }

        Ok(result)
    }

    /// Get current statistics
    pub fn stats(&self) -> NdjsonWriterStats {
        let mut total_resources = 0;
        let mut total_files = 0;
        let mut types_count = 0;

        for writer in self.writers.values() {
            total_resources += writer.total_count;
            total_files += writer.files.len();
            if writer.total_count > 0 {
                types_count += 1;
            }
        }

        NdjsonWriterStats {
            total_resources,
            total_files,
            resource_types: types_count,
        }
    }
}

/// Statistics about written NDJSON files
#[derive(Debug, Clone)]
pub struct NdjsonWriterStats {
    /// Total resources written
    pub total_resources: usize,
    /// Total files created
    pub total_files: usize,
    /// Number of distinct resource types
    pub resource_types: usize,
}

/// Clean up expired export directories
pub async fn cleanup_expired_exports(
    base_path: impl AsRef<Path>,
    max_age_hours: u64,
) -> std::io::Result<usize> {
    let base_path = base_path.as_ref();
    let mut cleaned = 0;

    if let Err(err) = tokio::fs::metadata(base_path).await {
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(0);
        }
        return Err(err);
    }

    let max_age = std::time::Duration::from_secs(max_age_hours * 3600);
    let now = std::time::SystemTime::now();

    let mut entries = fs::read_dir(base_path).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();

        if entry.file_type().await?.is_dir() {
            // Check directory modification time
            if let Ok(metadata) = entry.metadata().await
                && let Ok(modified) = metadata.modified()
                && let Ok(age) = now.duration_since(modified)
                && age > max_age
            {
                tracing::info!(
                    path = %path.display(),
                    age_hours = age.as_secs() / 3600,
                    "Cleaning up expired export directory"
                );
                fs::remove_dir_all(&path).await?;
                cleaned += 1;
            }
        }
    }

    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn manifest_counts_match_each_split_file_and_preserve_json() {
        let temp = tempdir().unwrap();
        let mut writer = NdjsonWriter::new(temp.path(), Uuid::new_v4(), 2)
            .await
            .unwrap();
        let resources: Vec<_> = (0..5).map(|id| serde_json::json!({"resourceType":"Patient","id":id.to_string(),"name":[{"family":"Иванов"}],"meta":{"versionId":"9007199254740993"}})).collect();
        writer.write_resources("Patient", &resources).await.unwrap();
        let files = writer.finish().await.unwrap();
        let counts: Vec<_> = files["Patient"].iter().map(|(_, count)| *count).collect();
        assert_eq!(counts, vec![2, 2, 1]);
        let mut saved = Vec::new();
        for (path, count) in &files["Patient"] {
            let contents = fs::read_to_string(path).await.unwrap();
            assert!(contents.ends_with('\n'));
            let rows: Vec<Value> = contents
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), *count);
            saved.extend(rows);
        }
        assert_eq!(saved, resources);
    }

    #[tokio::test]
    async fn test_write_single_resource() {
        let dir = tempdir().unwrap();
        let job_id = Uuid::new_v4();
        let mut writer = NdjsonWriter::new(dir.path(), job_id, 1000).await.unwrap();

        let resource = serde_json::json!({
            "resourceType": "Patient",
            "id": "123",
            "name": [{"family": "Test"}]
        });

        writer.write_resource("Patient", &resource).await.unwrap();

        let files = writer.finish().await.unwrap();
        assert!(files.contains_key("Patient"));
        assert_eq!(files["Patient"].len(), 1);
    }

    #[tokio::test]
    async fn test_file_splitting() {
        let dir = tempdir().unwrap();
        let job_id = Uuid::new_v4();
        let mut writer = NdjsonWriter::new(dir.path(), job_id, 2).await.unwrap(); // Split after 2 resources

        for i in 0..5 {
            let resource = serde_json::json!({
                "resourceType": "Patient",
                "id": format!("{}", i)
            });
            writer.write_resource("Patient", &resource).await.unwrap();
        }

        let files = writer.finish().await.unwrap();
        // With max 2 per file and 5 resources, we should have 3 files
        assert_eq!(files["Patient"].len(), 3);
    }

    #[tokio::test]
    async fn test_multiple_resource_types() {
        let dir = tempdir().unwrap();
        let job_id = Uuid::new_v4();
        let mut writer = NdjsonWriter::new(dir.path(), job_id, 1000).await.unwrap();

        writer
            .write_resource(
                "Patient",
                &serde_json::json!({"resourceType": "Patient", "id": "1"}),
            )
            .await
            .unwrap();
        writer
            .write_resource(
                "Observation",
                &serde_json::json!({"resourceType": "Observation", "id": "1"}),
            )
            .await
            .unwrap();

        let files = writer.finish().await.unwrap();
        assert!(files.contains_key("Patient"));
        assert!(files.contains_key("Observation"));
    }
}
