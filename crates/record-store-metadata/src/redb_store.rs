//! Durable single-node metadata catalog.

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use record_store_core::{
    Bucket, BucketId, BucketName, BucketQuota, Checksum, CorsConfiguration, DEFAULT_CACHE_BYTES,
    LifecycleRule, LifecycleRuleId, MultipartUpload, MutationEvent, ObjectId, ObjectKey,
    ObjectLockConfiguration, ObjectLockState, ObjectMetadata, ObjectVersionRecord, PartNumber,
    StorageUsage, Timestamp, UploadId, UploadedPart, VersionId, VersioningState, WriteOrigin,
    open_database_with_cache,
};
use redb::{Database, ReadableDatabase, ReadableTable};

use crate::error::backend;
use crate::keys::{
    bucket_key, lock_key, multipart_order_key, object_key, object_prefix, part_key,
    prefix_successor, version_order_key,
};
use crate::schema::{
    BUCKET_COUNT, BUCKET_NAMES, BUCKET_USAGE, BUCKETS, CLEANUP, COUNTERS, LIFECYCLE_RULES,
    LOGICAL_BYTES, MULTIPART, MULTIPART_BYTES, MULTIPART_COMPLETIONS, MULTIPART_ORDER,
    MUTATION_EVENTS, NULL_VERSIONS, OBJECT_COUNT, OBJECT_LOCKS, OBJECTS, PARTS, PHYSICAL_BYTES,
    VERSION_BYTES, VERSION_COUNT, VERSION_ORDER, VERSIONS, initialize_schema,
};
use crate::tx::{
    current_version_read, decode_optional, read_counter, read_encoded, record_matches,
};
use crate::types::BucketUsage;
use crate::*;

/// Redb-backed durable catalog for a standalone Record Store node.
#[derive(Clone)]
pub struct RedbMetadataRepository {
    database: Arc<Database>,
    /// The one thread that commits commands, shared by every clone.
    writer: Arc<Writer>,
}

/// Owns the writer thread. Dropping the last repository handle closes the
/// queue and waits for the thread, so the database is closed -- and can be
/// reopened -- as soon as the repository is.
struct Writer {
    queue: Option<std::sync::mpsc::Sender<PendingCommand>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Transactions committed, so a test can tell batching from one-per-command.
    commits: Arc<std::sync::atomic::AtomicU64>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.queue.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A command waiting to be committed, and where to report its durable outcome.
type PendingCommand = (
    MetadataCommand,
    tokio::sync::oneshot::Sender<Result<MetadataOutcome, MetadataError>>,
);

/// Commands committed by one transaction at most.
const MAXIMUM_BATCH: usize = 128;

/// Starts the thread that commits every command.
///
/// redb admits one write transaction at a time and each commit is durable, so
/// one command per transaction meant concurrent writers queued behind each
/// other's fsync and small-write throughput stopped at one commit per sync
/// however many clients were writing (RSG-005). The writer takes whatever has
/// queued, applies it in arrival order inside one transaction -- exactly the
/// order the transactions would have run in -- commits once, and only then
/// answers each caller. A caller is still told its change is durable only
/// after it is.
fn start_writer(database: Arc<Database>) -> Result<Writer, MetadataError> {
    let (sender, receiver) = std::sync::mpsc::channel::<PendingCommand>();
    let commits = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counted = Arc::clone(&commits);
    let thread = std::thread::Builder::new()
        .name("metadata-writer".into())
        .spawn(move || {
            while let Ok(first) = receiver.recv() {
                let mut batch = vec![first];
                while batch.len() < MAXIMUM_BATCH {
                    match receiver.try_recv() {
                        Ok(pending) => batch.push(pending),
                        Err(_) => break,
                    }
                }
                commit_batch(&database, batch, &counted);
            }
        })
        .map_err(|error| backend("start metadata writer", error))?;
    Ok(Writer {
        queue: Some(sender),
        thread: Some(thread),
        commits,
    })
}

/// Applies and commits one command in a transaction of its own.
fn commit_one(
    database: &Database,
    command: MetadataCommand,
) -> Result<MetadataOutcome, MetadataError> {
    let write = database
        .begin_write()
        .map_err(|error| backend("begin metadata command", error))?;
    let outcome = apply_command_tx(&write, command)?;
    write
        .commit()
        .map_err(|error| backend("commit metadata command", error))?;
    Ok(outcome)
}

/// Commits a batch in one transaction. A command that fails -- a refused
/// precondition, a lock, a missing bucket -- abandons the batch, and every
/// command in it is then applied in a transaction of its own, in the same
/// order: one refusal never fails its neighbours, never lands half a batch, and
/// is decided against exactly the state it would have met on its own.
fn commit_batch(
    database: &Database,
    batch: Vec<PendingCommand>,
    commits: &std::sync::atomic::AtomicU64,
) {
    use std::sync::atomic::Ordering;
    if batch.len() == 1 {
        if let Some((command, reply)) = batch.into_iter().next() {
            commits.fetch_add(1, Ordering::Relaxed);
            let _ = reply.send(commit_one(database, command));
        }
        return;
    }
    let together = (|| {
        let write = database
            .begin_write()
            .map_err(|error| backend("begin metadata batch", error))?;
        let mut outcomes = Vec::with_capacity(batch.len());
        for (command, _) in &batch {
            outcomes.push(apply_command_tx(&write, command.clone())?);
        }
        write
            .commit()
            .map_err(|error| backend("commit metadata batch", error))?;
        Ok::<_, MetadataError>(outcomes)
    })();
    match together {
        Ok(outcomes) => {
            commits.fetch_add(1, Ordering::Relaxed);
            for ((_, reply), outcome) in batch.into_iter().zip(outcomes) {
                let _ = reply.send(Ok(outcome));
            }
        }
        Err(_) => {
            for (command, reply) in batch {
                commits.fetch_add(1, Ordering::Relaxed);
                let _ = reply.send(commit_one(database, command));
            }
        }
    }
}

impl RedbMetadataRepository {
    /// Opens the catalog and applies ordered non-destructive migrations.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, MetadataError> {
        Self::open_with_cache(path, DEFAULT_CACHE_BYTES).await
    }

    /// Opens the catalog with at most `cache_bytes` of page cache.
    pub async fn open_with_cache(
        path: impl AsRef<Path>,
        cache_bytes: usize,
    ) -> Result<Self, MetadataError> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(MetadataError::Directory)?;
            }
            let database = open_database_with_cache(path, cache_bytes)
                .map_err(|error| backend("open", error))?;
            initialize_schema(&database)?;
            let database = Arc::new(database);
            let writer = Arc::new(start_writer(Arc::clone(&database))?);
            Ok(Self { database, writer })
        })
        .await?
    }

    /// Opens a catalog that shares a database with other durable Record Store state.
    ///
    /// Sharing one database is what allows a consensus state machine to commit
    /// object metadata, cluster metadata, and the applied log position in a
    /// single transaction.
    pub fn from_database(database: Arc<Database>) -> Result<Self, MetadataError> {
        initialize_schema(&database)?;
        let writer = Arc::new(start_writer(Arc::clone(&database))?);
        Ok(Self { database, writer })
    }

    /// Write transactions committed since the catalog was opened. Against the
    /// number of changes made, it says how many each commit carried.
    #[must_use]
    pub fn transactions_committed(&self) -> u64 {
        self.writer
            .commits
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the shared database handle.
    #[must_use]
    pub fn database(&self) -> Arc<Database> {
        Arc::clone(&self.database)
    }

    /// Applies one command and returns once it is durable.
    ///
    /// Commands from concurrent callers are group-committed by the writer
    /// thread; the outcome is the same as applying each in a transaction of its
    /// own, in arrival order. Cluster mode routes the same commands through
    /// consensus instead; this entry point serves standalone deployments and
    /// tests.
    pub async fn command(
        &self,
        command: MetadataCommand,
    ) -> Result<MetadataOutcome, MetadataError> {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        self.writer
            .queue
            .as_ref()
            .ok_or_else(|| backend("metadata command", "the metadata writer has stopped"))?
            .send((command, reply))
            .map_err(|_| backend("metadata command", "the metadata writer has stopped"))?;
        outcome.await.map_err(|_| {
            backend(
                "metadata command",
                "the metadata writer stopped before answering",
            )
        })?
    }
}

#[async_trait]
impl MetadataRepository for RedbMetadataRepository {
    async fn create_bucket(&self, bucket: &Bucket) -> Result<(), MetadataError> {
        self.command(MetadataCommand::CreateBucket {
            bucket: Box::new(bucket.clone()),
        })
        .await
        .map(|_| ())
    }

    async fn get_bucket(&self, id: BucketId) -> Result<Option<Bucket>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            read_encoded(&db, BUCKETS, &bucket_key(id), "read bucket")
        })
        .await?
    }

    async fn get_bucket_by_name(&self, name: &BucketName) -> Result<Option<Bucket>, MetadataError> {
        let db = Arc::clone(&self.database);
        let name = name.to_string();
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin read bucket", e))?;
            let table = read
                .open_table(BUCKET_NAMES)
                .map_err(|e| backend("open bucket names", e))?;
            decode_optional(
                table
                    .get(name.as_str())
                    .map_err(|e| backend("read bucket name", e))?
                    .map(|v| v.value().to_vec()),
            )
        })
        .await?
    }

    async fn list_buckets(&self) -> Result<Vec<Bucket>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin list buckets", e))?;
            let table = read
                .open_table(BUCKET_NAMES)
                .map_err(|e| backend("open bucket names", e))?;
            let mut out = Vec::new();
            for entry in table.iter().map_err(|e| backend("iterate buckets", e))? {
                let (_, value) = entry.map_err(|e| backend("read bucket", e))?;
                out.push(serde_json::from_slice(value.value())?);
            }
            Ok(out)
        })
        .await?
    }

    async fn set_bucket_versioning(
        &self,
        id: BucketId,
        state: VersioningState,
    ) -> Result<Bucket, MetadataError> {
        self.command(MetadataCommand::SetBucketVersioning {
            bucket_id: id,
            state,
        })
        .await?
        .into_bucket()
    }

    async fn set_bucket_quota(
        &self,
        id: BucketId,
        quota: BucketQuota,
    ) -> Result<Bucket, MetadataError> {
        self.command(MetadataCommand::SetBucketQuota {
            bucket_id: id,
            quota,
        })
        .await?
        .into_bucket()
    }

    async fn set_bucket_cors(
        &self,
        id: BucketId,
        configuration: Option<CorsConfiguration>,
    ) -> Result<Bucket, MetadataError> {
        self.command(MetadataCommand::SetBucketCors {
            bucket_id: id,
            configuration,
        })
        .await?
        .into_bucket()
    }

    async fn set_bucket_object_lock(
        &self,
        id: BucketId,
        configuration: ObjectLockConfiguration,
    ) -> Result<Bucket, MetadataError> {
        self.command(MetadataCommand::SetBucketObjectLock {
            bucket_id: id,
            configuration,
        })
        .await?
        .into_bucket()
    }

    async fn delete_bucket(&self, name: &BucketName) -> Result<Bucket, MetadataError> {
        self.command(MetadataCommand::DeleteBucket {
            name: name.clone(),
            at: Timestamp::now(),
        })
        .await?
        .into_bucket()
    }

    async fn put_object(
        &self,
        metadata: &ObjectMetadata,
        object_lock: Option<ObjectLockState>,
        origin: WriteOrigin,
    ) -> Result<ObjectCommitResult, MetadataError> {
        self.command(MetadataCommand::PutObject {
            metadata: Box::new(metadata.clone()),
            object_lock,
            origin,
        })
        .await?
        .into_object_commit()
    }

    async fn pending_mutation_events(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<MutationEvent>, MetadataError> {
        let db = Arc::clone(&self.database);
        let limit = limit.clamp(1, 10_000);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin read mutation events", e))?;
            let table = read
                .open_table(MUTATION_EVENTS)
                .map_err(|e| backend("open mutation events", e))?;
            let mut out = Vec::new();
            for entry in table
                .range(after.saturating_add(1)..)
                .map_err(|e| backend("range mutation events", e))?
            {
                let (_, value) = entry.map_err(|e| backend("read mutation event", e))?;
                out.push(serde_json::from_slice(value.value())?);
                if out.len() >= limit {
                    break;
                }
            }
            Ok(out)
        })
        .await?
    }

    async fn prune_mutation_events(&self, through_sequence: u64) -> Result<(), MetadataError> {
        self.command(MetadataCommand::PruneMutationEvents { through_sequence })
            .await
            .map(|_| ())
    }

    async fn get_object(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
    ) -> Result<Option<ObjectMetadata>, MetadataError> {
        let db = Arc::clone(&self.database);
        let key = object_key(bucket, key);
        tokio::task::spawn_blocking(move || read_encoded(&db, OBJECTS, &key, "read object")).await?
    }

    async fn get_object_version(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
        version: VersionId,
    ) -> Result<Option<ObjectVersionRecord>, MetadataError> {
        let db = Arc::clone(&self.database);
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let record: Option<ObjectVersionRecord> = read_encoded(
                &db,
                VERSIONS,
                version.as_uuid().as_bytes().as_slice(),
                "read version",
            )?;
            Ok(record.filter(|record| record_matches(record, bucket, &key)))
        })
        .await?
    }

    async fn get_null_version(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
    ) -> Result<Option<ObjectVersionRecord>, MetadataError> {
        let db = Arc::clone(&self.database);
        let key = object_key(bucket, key);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin null lookup", e))?;
            let nulls = read
                .open_table(NULL_VERSIONS)
                .map_err(|e| backend("open null versions", e))?;
            let Some(id) = nulls
                .get(key.as_slice())
                .map_err(|e| backend("read null version", e))?
                .map(|v| v.value().to_vec())
            else {
                return Ok(None);
            };
            let versions = read
                .open_table(VERSIONS)
                .map_err(|e| backend("open versions", e))?;
            decode_optional(
                versions
                    .get(id.as_slice())
                    .map_err(|e| backend("resolve null version", e))?
                    .map(|v| v.value().to_vec()),
            )
        })
        .await?
    }

    async fn delete_object(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
        marker: NewDeleteMarker,
    ) -> Result<DeleteObjectResult, MetadataError> {
        self.command(MetadataCommand::DeleteObject {
            bucket_id: bucket,
            key: key.clone(),
            marker,
        })
        .await?
        .into_delete_object()
    }

    async fn delete_object_version(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
        version: VersionId,
        release: LockRelease,
    ) -> Result<Option<DeleteVersionResult>, MetadataError> {
        self.command(MetadataCommand::DeleteObjectVersion {
            bucket_id: bucket,
            key: key.clone(),
            version_id: version,
            release,
        })
        .await?
        .into_delete_version()
    }

    async fn get_object_lock(&self, version: VersionId) -> Result<ObjectLockState, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            Ok(
                read_encoded(&db, OBJECT_LOCKS, &lock_key(version), "read object lock")?
                    .unwrap_or_default(),
            )
        })
        .await?
    }

    async fn put_object_lock(
        &self,
        bucket: BucketId,
        key: &ObjectKey,
        version: VersionId,
        requested: ObjectLockState,
        release: LockRelease,
    ) -> Result<ObjectLockState, MetadataError> {
        self.command(MetadataCommand::PutObjectLock {
            bucket_id: bucket,
            key: key.clone(),
            version_id: version,
            requested,
            release,
        })
        .await?
        .into_object_lock()
    }

    async fn observe_clock(&self, release: LockRelease) -> Result<(), MetadataError> {
        self.command(MetadataCommand::ObserveClock { release })
            .await
            .map(|_| ())
    }

    async fn list_objects(
        &self,
        request: ListObjectsRequest,
    ) -> Result<ObjectMetadataPage, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            if request.limit == 0 {
                return Ok(ObjectMetadataPage {
                    objects: Vec::new(),
                    next_key: None,
                });
            }
            let read = db
                .begin_read()
                .map_err(|e| backend("begin object list", e))?;
            let table = read
                .open_table(OBJECTS)
                .map_err(|e| backend("open objects", e))?;
            let prefix = object_prefix(request.bucket_id, &request.prefix);
            let mut start = request.start_after.as_ref().map_or_else(
                || prefix.clone(),
                |value| object_prefix(request.bucket_id, value),
            );
            if request.start_after.is_some() {
                start.push(0);
            }
            let end = prefix_successor(&prefix);
            let mut objects = Vec::with_capacity(request.limit.min(1_000) + 1);
            for entry in table
                .range(start.as_slice()..end.as_slice())
                .map_err(|e| backend("range objects", e))?
                .take(request.limit + 1)
            {
                let (_, value) = entry.map_err(|e| backend("read object", e))?;
                objects.push(serde_json::from_slice(value.value())?);
            }
            let next_key = if objects.len() > request.limit {
                objects.pop();
                objects.last().map(|m: &ObjectMetadata| m.key.to_string())
            } else {
                None
            };
            Ok(ObjectMetadataPage { objects, next_key })
        })
        .await?
    }

    async fn list_object_versions(
        &self,
        request: ListObjectVersionsRequest,
    ) -> Result<ObjectVersionPage, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            if request.key_marker.is_some() != request.version_id_marker.is_some() {
                return Err(MetadataError::Database {
                    operation: "list versions",
                    reason: "both markers are required".into(),
                });
            }
            if request.limit == 0 {
                return Ok(ObjectVersionPage {
                    versions: Vec::new(),
                    next_key_marker: None,
                    next_version_id_marker: None,
                });
            }
            let read = db
                .begin_read()
                .map_err(|e| backend("begin version list", e))?;
            let order = read
                .open_table(VERSION_ORDER)
                .map_err(|e| backend("open version order", e))?;
            let versions = read
                .open_table(VERSIONS)
                .map_err(|e| backend("open versions", e))?;
            let prefix = object_prefix(request.bucket_id, &request.prefix);
            let mut start = prefix.clone();
            if let (Some(marker_key), Some(marker_id)) =
                (&request.key_marker, request.version_id_marker)
            {
                let bytes = versions
                    .get(marker_id.as_uuid().as_bytes().as_slice())
                    .map_err(|e| backend("read version marker", e))?
                    .map(|v| v.value().to_vec())
                    .ok_or_else(|| MetadataError::Database {
                        operation: "list versions",
                        reason: "unknown marker".into(),
                    })?;
                let record: ObjectVersionRecord = serde_json::from_slice(&bytes)?;
                if record.key().as_str() != marker_key
                    || !record_matches(&record, request.bucket_id, record.key())
                {
                    return Err(MetadataError::Database {
                        operation: "list versions",
                        reason: "mismatched marker".into(),
                    });
                }
                start = version_order_key(&record);
                start.push(0);
            }
            let end = prefix_successor(&prefix);
            let mut out = Vec::with_capacity(request.limit.min(1_000) + 1);
            for entry in order
                .range(start.as_slice()..end.as_slice())
                .map_err(|e| backend("range versions", e))?
                .take(request.limit + 1)
            {
                let (_, id) = entry.map_err(|e| backend("read version index", e))?;
                let bytes = versions
                    .get(id.value())
                    .map_err(|e| backend("resolve version", e))?
                    .map(|v| v.value().to_vec())
                    .ok_or_else(|| MetadataError::Database {
                        operation: "list versions",
                        reason: "inconsistent index".into(),
                    })?;
                let record: ObjectVersionRecord = serde_json::from_slice(&bytes)?;
                let latest =
                    current_version_read(&read, &object_key(request.bucket_id, record.key()))?
                        == Some(record.version_id());
                out.push(ListedObjectVersion {
                    record,
                    is_latest: latest,
                });
            }
            let truncated = out.len() > request.limit;
            if truncated {
                out.pop();
            }
            let (next_key_marker, next_version_id_marker) = if truncated {
                out.last().map_or((None, None), |item| {
                    (
                        Some(item.record.key().to_string()),
                        Some(item.record.version_id()),
                    )
                })
            } else {
                (None, None)
            };
            Ok(ObjectVersionPage {
                versions: out,
                next_key_marker,
                next_version_id_marker,
            })
        })
        .await?
    }

    async fn create_multipart_upload(&self, upload: &MultipartUpload) -> Result<(), MetadataError> {
        self.command(MetadataCommand::CreateMultipartUpload {
            upload: Box::new(upload.clone()),
        })
        .await
        .map(|_| ())
    }

    async fn get_multipart_upload(
        &self,
        id: UploadId,
    ) -> Result<Option<MultipartUpload>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            read_encoded(
                &db,
                MULTIPART,
                id.as_uuid().as_bytes().as_slice(),
                "read multipart",
            )
        })
        .await?
    }

    async fn put_multipart_part(
        &self,
        part: &UploadedPart,
    ) -> Result<Option<UploadedPart>, MetadataError> {
        self.command(MetadataCommand::PutMultipartPart {
            part: Box::new(part.clone()),
        })
        .await?
        .into_replaced_part()
    }

    async fn list_multipart_parts(
        &self,
        id: UploadId,
        after: Option<PartNumber>,
        limit: usize,
    ) -> Result<Vec<UploadedPart>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(|e| backend("begin part list", e))?;
            let uploads = read
                .open_table(MULTIPART)
                .map_err(|e| backend("open multipart", e))?;
            if uploads
                .get(id.as_uuid().as_bytes().as_slice())
                .map_err(|e| backend("read multipart", e))?
                .is_none()
            {
                return Err(MetadataError::MultipartUploadNotFound);
            }
            let table = read
                .open_table(PARTS)
                .map_err(|e| backend("open parts", e))?;
            let prefix = id.as_uuid().as_bytes().as_slice().to_vec();
            let mut start = after.map_or_else(|| prefix.clone(), |number| part_key(id, number));
            if after.is_some() {
                start.push(0);
            }
            let end = prefix_successor(&prefix);
            let mut out = Vec::with_capacity(limit.min(1_000));
            for entry in table
                .range(start.as_slice()..end.as_slice())
                .map_err(|e| backend("range parts", e))?
                .take(limit)
            {
                let (_, value) = entry.map_err(|e| backend("read part", e))?;
                out.push(serde_json::from_slice(value.value())?);
            }
            Ok(out)
        })
        .await?
    }

    async fn list_multipart_uploads(
        &self,
        request: ListMultipartUploadsRequest,
    ) -> Result<MultipartUploadPage, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            if request.limit == 0 {
                return Ok(MultipartUploadPage {
                    uploads: Vec::new(),
                    next_upload_id_marker: None,
                });
            }
            let read = db
                .begin_read()
                .map_err(|e| backend("begin multipart list", e))?;
            let uploads = read
                .open_table(MULTIPART)
                .map_err(|e| backend("open multipart", e))?;
            let order = read
                .open_table(MULTIPART_ORDER)
                .map_err(|e| backend("open multipart order", e))?;
            let prefix = object_prefix(request.bucket_id, &request.prefix);
            let marker = match request.upload_id_marker {
                Some(id) => uploads
                    .get(id.as_uuid().as_bytes().as_slice())
                    .map_err(|e| backend("read multipart marker", e))?
                    .map(|v| serde_json::from_slice::<MultipartUpload>(v.value()))
                    .transpose()?
                    .filter(|upload| upload.bucket_id == request.bucket_id),
                None => None,
            };
            // Uploads are ordered by key, then by initiation. A resume point is
            // just past the marker upload, or past every upload of the marker
            // key. When the marker upload has since completed or been aborted,
            // the page restarts at the marker key's first upload: a client may
            // see that key's remaining uploads twice, but never misses one.
            let resume = match (
                request.key_marker.as_deref(),
                marker,
                request.upload_id_marker,
            ) {
                (Some(key), Some(upload), Some(_)) if upload.key.as_str() == key => {
                    let mut after = multipart_order_key(&upload);
                    after.push(0);
                    Some(after)
                }
                (Some(key), _, Some(_)) => {
                    let mut at = object_prefix(request.bucket_id, key);
                    at.push(0);
                    Some(at)
                }
                (Some(key), _, None) => {
                    let mut after = object_prefix(request.bucket_id, key);
                    after.push(1);
                    Some(after)
                }
                // An upload id without a key marker is not how S3 pages, but
                // earlier releases resumed from it, so it still does.
                (None, Some(upload), Some(_)) => {
                    let mut after = multipart_order_key(&upload);
                    after.push(0);
                    Some(after)
                }
                (None, None, Some(_)) => return Err(MetadataError::MultipartUploadNotFound),
                (None, _, None) => None,
            };
            // Never before the prefix: a marker outside it must not widen the
            // listing to keys the prefix excludes.
            let start = resume.map_or_else(|| prefix.clone(), |resume| resume.max(prefix.clone()));
            let end = prefix_successor(&prefix);
            if start >= end {
                return Ok(MultipartUploadPage {
                    uploads: Vec::new(),
                    next_upload_id_marker: None,
                });
            }
            let mut out = Vec::with_capacity(request.limit.min(1_000) + 1);
            for entry in order
                .range(start.as_slice()..end.as_slice())
                .map_err(|e| backend("range multipart", e))?
                .take(request.limit + 1)
            {
                let (_, id) = entry.map_err(|e| backend("read multipart index", e))?;
                let bytes = uploads
                    .get(id.value())
                    .map_err(|e| backend("resolve multipart", e))?
                    .map(|v| v.value().to_vec())
                    .ok_or_else(|| MetadataError::Database {
                        operation: "list multipart",
                        reason: "inconsistent index".into(),
                    })?;
                out.push(serde_json::from_slice::<MultipartUpload>(&bytes)?);
            }
            let next_upload_id_marker = if out.len() > request.limit {
                out.pop();
                out.last().map(|upload| upload.id)
            } else {
                None
            };
            Ok(MultipartUploadPage {
                uploads: out,
                next_upload_id_marker,
            })
        })
        .await?
    }

    async fn claim_multipart_completion(
        &self,
        id: UploadId,
        object_id: ObjectId,
    ) -> Result<MultipartUpload, MetadataError> {
        self.command(MetadataCommand::ClaimMultipartCompletion {
            upload_id: id,
            object_id,
        })
        .await?
        .into_multipart_upload()
    }

    async fn complete_multipart_upload(
        &self,
        id: UploadId,
        metadata: &ObjectMetadata,
        manifest: &Checksum,
    ) -> Result<MultipartCommitResult, MetadataError> {
        self.command(MetadataCommand::CompleteMultipartUpload {
            upload_id: id,
            metadata: Box::new(metadata.clone()),
            manifest: manifest.clone(),
        })
        .await?
        .into_multipart_commit()
    }

    async fn get_multipart_completion(
        &self,
        id: UploadId,
    ) -> Result<Option<MultipartCompletion>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            read_encoded(
                &db,
                MULTIPART_COMPLETIONS,
                id.as_uuid().as_bytes().as_slice(),
                "read multipart completion",
            )
        })
        .await?
    }

    async fn abort_multipart_upload(
        &self,
        id: UploadId,
    ) -> Result<MultipartCleanupResult, MetadataError> {
        self.command(MetadataCommand::AbortMultipartUpload {
            upload_id: id,
            at: Timestamp::now(),
        })
        .await?
        .into_multipart_cleanup()
    }

    /// Reconciles crash-interrupted completion state before readiness.
    async fn recover_multipart_completions(&self) -> Result<MultipartCleanupResult, MetadataError> {
        self.command(MetadataCommand::RecoverMultipartCompletions)
            .await?
            .into_multipart_cleanup()
    }

    async fn put_lifecycle_rule(&self, rule: &LifecycleRule) -> Result<(), MetadataError> {
        self.command(MetadataCommand::PutLifecycleRule {
            rule: Box::new(rule.clone()),
        })
        .await
        .map(|_| ())
    }

    async fn list_lifecycle_rules(
        &self,
        bucket: Option<BucketId>,
    ) -> Result<Vec<LifecycleRule>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin lifecycle rule list", e))?;
            let table = read
                .open_table(LIFECYCLE_RULES)
                .map_err(|e| backend("open lifecycle rules", e))?;
            let mut rules = Vec::new();
            for item in table
                .iter()
                .map_err(|e| backend("iterate lifecycle rules", e))?
            {
                let (_, value) = item.map_err(|e| backend("read lifecycle rule", e))?;
                let rule: LifecycleRule = serde_json::from_slice(value.value())?;
                if bucket.is_none_or(|bucket| rule.bucket_id == bucket) {
                    rules.push(rule);
                }
            }
            Ok(rules)
        })
        .await?
    }

    async fn delete_lifecycle_rule(&self, id: LifecycleRuleId) -> Result<(), MetadataError> {
        self.command(MetadataCommand::DeleteLifecycleRule { rule_id: id })
            .await
            .map(|_| ())
    }

    async fn storage_usage(&self) -> Result<StorageUsage, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(|e| backend("begin usage", e))?;
            let table = read
                .open_table(COUNTERS)
                .map_err(|e| backend("open counters", e))?;
            Ok(StorageUsage {
                object_count: read_counter(&table, OBJECT_COUNT)?,
                bytes_used: read_counter(&table, LOGICAL_BYTES)?,
                bucket_count: read_counter(&table, BUCKET_COUNT)?,
                version_count: read_counter(&table, VERSION_COUNT)?,
                version_bytes: read_counter(&table, VERSION_BYTES)?,
                physical_bytes: read_counter(&table, PHYSICAL_BYTES)?,
                temporary_multipart_bytes: read_counter(&table, MULTIPART_BYTES)?,
            })
        })
        .await?
    }

    async fn bucket_usage(
        &self,
    ) -> Result<std::collections::BTreeMap<BucketId, BucketUsageSummary>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin bucket usage", e))?;
            let table = read
                .open_table(BUCKET_USAGE)
                .map_err(|e| backend("open bucket usage", e))?;
            let mut out = std::collections::BTreeMap::new();
            for entry in table
                .iter()
                .map_err(|e| backend("iterate bucket usage", e))?
            {
                let (key, value) = entry.map_err(|e| backend("read bucket usage", e))?;
                let bytes: [u8; 16] =
                    key.value()
                        .try_into()
                        .map_err(|_| MetadataError::Database {
                            operation: "decode bucket usage key",
                            reason: "bucket identifier is malformed".into(),
                        })?;
                let usage: BucketUsage = serde_json::from_slice(value.value())?;
                out.insert(
                    BucketId::from_uuid(uuid::Uuid::from_bytes(bytes)),
                    BucketUsageSummary::from(usage),
                );
            }
            Ok(out)
        })
        .await?
    }

    async fn pending_cleanup(&self, limit: usize) -> Result<Vec<ObjectId>, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin cleanup list", e))?;
            let table = read
                .open_table(CLEANUP)
                .map_err(|e| backend("open cleanup", e))?;
            let mut out = Vec::with_capacity(limit.min(1_000));
            for entry in table
                .iter()
                .map_err(|e| backend("iterate cleanup", e))?
                .take(limit)
            {
                let (key, _) = entry.map_err(|e| backend("read cleanup", e))?;
                let bytes: [u8; 16] =
                    key.value()
                        .try_into()
                        .map_err(|_| MetadataError::Database {
                            operation: "decode cleanup",
                            reason: "invalid identifier".into(),
                        })?;
                out.push(ObjectId::from_uuid(uuid::Uuid::from_bytes(bytes)));
            }
            Ok(out)
        })
        .await?
    }

    async fn complete_cleanup(&self, id: ObjectId) -> Result<(), MetadataError> {
        self.command(MetadataCommand::CompleteCleanup { object_id: id })
            .await
            .map(|_| ())
    }

    async fn payload_referenced(&self, id: ObjectId) -> Result<bool, MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(|e| backend("begin payload reference check", e))?;
            let versions = read.open_table(VERSIONS).map_err(|e| backend("open versions", e))?;
            for entry in versions.iter().map_err(|e| backend("iterate versions", e))? {
                let (_, value) = entry.map_err(|e| backend("read version", e))?;
                if matches!(serde_json::from_slice::<ObjectVersionRecord>(value.value())?, ObjectVersionRecord::Object { metadata, .. } if metadata.id == id) { return Ok(true); }
            }
            let parts = read.open_table(PARTS).map_err(|e| backend("open parts", e))?;
            for entry in parts.iter().map_err(|e| backend("iterate parts", e))? {
                let (_, value) = entry.map_err(|e| backend("read part", e))?;
                if serde_json::from_slice::<UploadedPart>(value.value())?.object_id == id { return Ok(true); }
            }
            Ok(false)
        }).await?
    }

    async fn list_object_locks(
        &self,
        after: Option<VersionId>,
        limit: usize,
    ) -> Result<LockedVersionPage, MetadataError> {
        if limit == 0 || limit > 1_000 {
            return Err(MetadataError::Database {
                operation: "list object locks",
                reason: "limit must be between 1 and 1000".into(),
            });
        }
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin object lock list", e))?;
            let locks = read
                .open_table(OBJECT_LOCKS)
                .map_err(|e| backend("open object locks", e))?;
            let versions = read
                .open_table(VERSIONS)
                .map_err(|e| backend("open versions", e))?;
            // The cursor is the previous page's last key, so the scan resumes
            // immediately after it rather than re-reading it.
            let start = after.map_or_else(Vec::new, |id| {
                let mut key = lock_key(id);
                key.push(0);
                key
            });
            let mut page = LockedVersionPage::default();
            for entry in locks
                .range(start.as_slice()..)
                .map_err(|e| backend("range object locks", e))?
            {
                let (key, value) = entry.map_err(|e| backend("read object lock", e))?;
                if page.versions.len() == limit {
                    page.next = page.versions.last().map(|locked| locked.version_id);
                    break;
                }
                let state: ObjectLockState = serde_json::from_slice(value.value())?;
                // The lock table stores state only, so identity is recovered
                // from the version record it annotates. Keeping bucket and key
                // in one place stops the two tables from disagreeing about
                // which object a lock belongs to.
                let Some(record) = versions
                    .get(key.value())
                    .map_err(|e| backend("resolve locked version", e))?
                    .map(|value| serde_json::from_slice::<ObjectVersionRecord>(value.value()))
                    .transpose()?
                else {
                    continue;
                };
                let (bucket_id, object_key) = match &record {
                    ObjectVersionRecord::Object { metadata, .. } => {
                        (metadata.bucket_id, metadata.key.clone())
                    }
                    ObjectVersionRecord::DeleteMarker { marker, .. } => {
                        (marker.bucket_id, marker.key.clone())
                    }
                };
                page.versions.push(LockedVersion {
                    bucket_id,
                    key: object_key,
                    version_id: record.version_id(),
                    state,
                });
            }
            Ok(page)
        })
        .await?
    }

    async fn list_payload_references(
        &self,
        after: Option<ObjectId>,
        limit: usize,
    ) -> Result<PayloadReferencePage, MetadataError> {
        if limit == 0 || limit > 1_000 {
            return Err(MetadataError::Database {
                operation: "list payload references",
                reason: "limit must be between 1 and 1000".into(),
            });
        }
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db
                .begin_read()
                .map_err(|e| backend("begin payload reference list", e))?;
            let mut identifiers = std::collections::BTreeSet::new();
            let mut insert = |id: ObjectId| {
                if after.is_none_or(|after| id > after) {
                    identifiers.insert(id);
                    if identifiers.len() > limit + 1 {
                        identifiers.pop_last();
                    }
                }
            };
            let versions = read
                .open_table(VERSIONS)
                .map_err(|e| backend("open versions", e))?;
            for item in versions
                .iter()
                .map_err(|e| backend("iterate versions", e))?
            {
                let (_, value) = item.map_err(|e| backend("read version", e))?;
                if let ObjectVersionRecord::Object { metadata, .. } =
                    serde_json::from_slice(value.value())?
                {
                    insert(metadata.id);
                }
            }
            let parts = read
                .open_table(PARTS)
                .map_err(|e| backend("open parts", e))?;
            for item in parts.iter().map_err(|e| backend("iterate parts", e))? {
                let (_, value) = item.map_err(|e| backend("read part", e))?;
                insert(serde_json::from_slice::<UploadedPart>(value.value())?.object_id);
            }
            let truncated = identifiers.len() > limit;
            if truncated {
                identifiers.pop_last();
            }
            let object_ids: Vec<_> = identifiers.into_iter().collect();
            let next_object_id = if truncated {
                object_ids.last().copied()
            } else {
                None
            };
            Ok(PayloadReferencePage {
                object_ids,
                next_object_id,
            })
        })
        .await?
    }

    async fn check_ready(&self) -> Result<(), MetadataError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(|e| backend("readiness", e))?;
            {
                write
                    .open_table(OBJECTS)
                    .map_err(|e| backend("readiness table", e))?;
            }
            write.commit().map_err(|e| backend("commit readiness", e))
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use record_store_core::{
        Checksum, ETag, MultipartUploadState, ObjectKey, ObjectVersionRecord, PartNumber,
        SignedDuration, UploadId, VersioningState,
    };
    use tempfile::tempdir;

    use super::*;
    use crate::commands::NewDeleteMarker;
    use crate::test_support::*;
    use crate::types::{
        ListMultipartUploadsRequest, ListObjectVersionsRequest, ListObjectsRequest,
    };
    use crate::{MetadataRepository, RedbMetadataRepository};
    use record_store_core::{
        BucketQuota, ByteQuota, ExpirationDays, LifecycleRule, LifecycleRuleId, ObjectCountQuota,
    };

    #[tokio::test]
    async fn versions_markers_and_restart_are_durable() {
        let dir = tempdir().expect("temp");
        let path = dir.path().join("catalog.redb");
        let repo = RedbMetadataRepository::open(&path).await.expect("repo");
        let bucket = bucket("version-bucket");
        repo.create_bucket(&bucket).await.expect("bucket");
        repo.set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let first = object(bucket.id, "report", 10);
        let second = object(bucket.id, "report", 20);
        repo.put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("first");
        repo.put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("second");
        repo.delete_object(bucket.id, &first.key, NewDeleteMarker::generate())
            .await
            .expect("delete");
        drop(repo);
        let repo = RedbMetadataRepository::open(&path).await.expect("reopen");
        assert!(
            repo.get_object(bucket.id, &first.key)
                .await
                .expect("current")
                .is_none()
        );
        assert!(matches!(
            repo.get_object_version(bucket.id, &first.key, first.version_id)
                .await
                .expect("version"),
            Some(ObjectVersionRecord::Object { .. })
        ));
        assert_eq!(repo.storage_usage().await.expect("usage").version_count, 3);
    }

    #[tokio::test]
    async fn bucket_cors_configuration_survives_restart_and_can_be_removed() {
        let dir = tempdir().expect("temp");
        let path = dir.path().join("catalog.redb");
        let bucket = bucket("cors-bucket");
        let configuration = cors_configuration();
        {
            let repo = RedbMetadataRepository::open(&path).await.expect("repo");
            repo.create_bucket(&bucket).await.expect("bucket");
            let updated = repo
                .set_bucket_cors(bucket.id, Some(configuration.clone()))
                .await
                .expect("set CORS");
            assert_eq!(updated.cors.as_ref(), Some(&configuration));
        }

        let repo = RedbMetadataRepository::open(&path).await.expect("reopen");
        let restored = repo
            .get_bucket_by_name(&bucket.name)
            .await
            .expect("read bucket")
            .expect("bucket exists");
        assert_eq!(restored.cors.as_ref(), Some(&configuration));
        let updated = repo
            .set_bucket_cors(bucket.id, None)
            .await
            .expect("remove CORS");
        assert!(updated.cors.is_none());
    }

    #[tokio::test]
    async fn multipart_state_survives_restart() {
        let dir = tempdir().expect("temp");
        let path = dir.path().join("catalog.redb");
        let bucket = bucket("multipart-bucket");
        let upload = MultipartUpload {
            id: UploadId::new(),
            bucket_id: bucket.id,
            key: ObjectKey::new("large").expect("key"),
            content_type: None,
            custom_metadata: BTreeMap::new(),
            object_lock: None,
            initiated_at: Timestamp::now(),
            state: MultipartUploadState::Active,
        };
        let part = UploadedPart {
            upload_id: upload.id,
            number: PartNumber::new(1).expect("part"),
            object_id: ObjectId::new(),
            size: 12,
            checksum: Checksum::sha256([3; 32]),
            payload_format: record_store_core::PayloadFormat::Plaintext,
            etag: ETag::from_md5([4; 16]),
            modified_at: Timestamp::now(),
        };
        {
            let repo = RedbMetadataRepository::open(&path).await.expect("repo");
            repo.create_bucket(&bucket).await.expect("bucket");
            repo.create_multipart_upload(&upload).await.expect("upload");
            repo.put_multipart_part(&part).await.expect("part");
        }
        let repo = RedbMetadataRepository::open(&path).await.expect("reopen");
        assert_eq!(
            repo.list_multipart_parts(upload.id, None, 10)
                .await
                .expect("parts"),
            vec![part]
        );
        assert_eq!(
            repo.storage_usage()
                .await
                .expect("usage")
                .temporary_multipart_bytes,
            12
        );
    }

    /// Buckets are addressable by identifier and by name, and both views must
    /// agree; a name index that drifts from the record is how a deleted bucket
    /// becomes un-recreatable.
    #[tokio::test]
    async fn buckets_are_reachable_by_identifier_and_by_name() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;

        let by_id = catalog.get_bucket(bucket.id).await.expect("lookup");
        let by_name = catalog
            .get_bucket_by_name(&bucket.name)
            .await
            .expect("lookup");
        assert_eq!(by_id, Some(bucket.clone()));
        assert_eq!(by_name, Some(bucket.clone()));

        assert_eq!(catalog.list_buckets().await.expect("list"), vec![bucket]);
    }

    #[tokio::test]
    async fn a_duplicate_bucket_name_is_refused() {
        let (_directory, catalog, _bucket) = catalog_with_bucket("photos").await;
        let clash = super::super::test_support::bucket("photos");
        assert!(matches!(
            catalog.create_bucket(&clash).await,
            Err(MetadataError::BucketAlreadyExists)
        ));
    }

    #[tokio::test]
    async fn an_absent_bucket_reads_as_absent_rather_than_failing() {
        let (_directory, catalog) = catalog().await;
        assert!(
            catalog
                .get_bucket(BucketId::new())
                .await
                .expect("lookup")
                .is_none()
        );
        assert!(
            catalog
                .get_bucket_by_name(&BucketName::new("missing").expect("name"))
                .await
                .expect("lookup")
                .is_none()
        );
        assert!(catalog.list_buckets().await.expect("list").is_empty());
    }

    /// Deleting a bucket that still holds objects would orphan their payloads,
    /// so the catalog refuses until it is empty.
    #[tokio::test]
    async fn a_bucket_holding_objects_cannot_be_deleted() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        catalog
            .put_object(&object(bucket.id, "a.txt", 10), None, WriteOrigin::Direct)
            .await
            .expect("put");

        assert!(matches!(
            catalog.delete_bucket(&bucket.name).await,
            Err(MetadataError::BucketNotEmpty)
        ));

        catalog
            .delete_object(
                bucket.id,
                &ObjectKey::new("a.txt").expect("key"),
                NewDeleteMarker::generate(),
            )
            .await
            .expect("delete object");
        catalog
            .delete_bucket(&bucket.name)
            .await
            .expect("delete bucket");
        assert!(
            catalog
                .get_bucket(bucket.id)
                .await
                .expect("lookup")
                .is_none()
        );
    }

    #[tokio::test]
    async fn bucket_quota_and_versioning_changes_are_durable() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;

        catalog
            .set_bucket_quota(
                bucket.id,
                BucketQuota {
                    bytes: ByteQuota::Limit(4_096),
                    objects: ObjectCountQuota::Limit(10),
                },
            )
            .await
            .expect("quota");
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("versioning");

        let stored = catalog
            .get_bucket(bucket.id)
            .await
            .expect("lookup")
            .expect("bucket");
        assert_eq!(stored.quota.bytes, ByteQuota::Limit(4_096));
        assert_eq!(stored.quota.objects, ObjectCountQuota::Limit(10));
        assert_eq!(stored.versioning, VersioningState::Enabled);
    }

    /// Listing is the paging contract the S3 layer depends on: a prefix must not
    /// leak neighbouring keys, and the page boundary must be lossless.
    #[tokio::test]
    async fn object_listing_respects_prefix_limit_and_start_after() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        for key in ["a/1", "a/2", "a/3", "b/1"] {
            catalog
                .put_object(&object(bucket.id, key, 1), None, WriteOrigin::Direct)
                .await
                .expect("put");
        }

        let page = catalog
            .list_objects(ListObjectsRequest {
                bucket_id: bucket.id,
                prefix: "a/".to_owned(),
                start_after: None,
                limit: 2,
            })
            .await
            .expect("list");
        assert_eq!(
            page.objects
                .iter()
                .map(|object| object.key.as_str())
                .collect::<Vec<_>>(),
            vec!["a/1", "a/2"]
        );

        let rest = catalog
            .list_objects(ListObjectsRequest {
                bucket_id: bucket.id,
                prefix: "a/".to_owned(),
                start_after: Some("a/2".to_owned()),
                limit: 10,
            })
            .await
            .expect("list");
        assert_eq!(
            rest.objects
                .iter()
                .map(|object| object.key.as_str())
                .collect::<Vec<_>>(),
            vec!["a/3"],
            "the prefix must not spill into the neighbouring key space"
        );
    }

    /// Usage counters back quota enforcement, so they have to follow writes and
    /// deletions rather than only ever growing.
    #[tokio::test]
    async fn usage_counters_track_writes_and_deletions() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        let initial = catalog.bucket_usage().await.expect("usage");
        let summary = initial
            .get(&bucket.id)
            .expect("an empty bucket still needs a row so a table can render it");
        assert_eq!(summary.object_count, 0);
        assert_eq!(summary.logical_bytes, 0);

        catalog
            .put_object(&object(bucket.id, "a.txt", 512), None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&object(bucket.id, "b.txt", 512), None, WriteOrigin::Direct)
            .await
            .expect("put");

        let usage = catalog.bucket_usage().await.expect("usage");
        let summary = usage.get(&bucket.id).expect("bucket usage");
        assert_eq!(summary.object_count, 2);
        assert_eq!(summary.logical_bytes, 1_024);

        catalog
            .delete_object(
                bucket.id,
                &ObjectKey::new("a.txt").expect("key"),
                NewDeleteMarker::generate(),
            )
            .await
            .expect("delete");
        let after = catalog.bucket_usage().await.expect("usage");
        let summary = after.get(&bucket.id).expect("bucket usage");
        assert_eq!(summary.object_count, 1);
        assert_eq!(summary.logical_bytes, 512);

        let total = catalog.storage_usage().await.expect("usage");
        assert_eq!(total.object_count, 1);
        assert_eq!(total.bucket_count, 1);
    }

    /// A lifecycle rule is durable configuration; losing one silently would stop
    /// expiring data an operator believes is being cleaned up.
    #[tokio::test]
    async fn lifecycle_rules_round_trip_and_can_be_removed() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        let rule = LifecycleRule {
            id: LifecycleRuleId::new(),
            bucket_id: bucket.id,
            prefix: "logs/".to_owned(),
            enabled: true,
            expiration: Some(ExpirationDays::new(30).expect("days")),
            noncurrent_version_expiration: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        catalog.put_lifecycle_rule(&rule).await.expect("put rule");

        let listed = catalog
            .list_lifecycle_rules(Some(bucket.id))
            .await
            .expect("list rules");
        assert_eq!(listed, vec![rule.clone()]);

        catalog
            .delete_lifecycle_rule(rule.id)
            .await
            .expect("delete rule");
        assert!(
            catalog
                .list_lifecycle_rules(Some(bucket.id))
                .await
                .expect("list rules")
                .is_empty()
        );
        assert!(matches!(
            catalog.delete_lifecycle_rule(rule.id).await,
            Err(MetadataError::LifecycleRuleNotFound)
        ));
    }

    /// Multipart state has to survive listing and part enumeration, because an
    /// upload that cannot be found again can never be completed or aborted.
    #[tokio::test]
    async fn multipart_uploads_and_their_parts_are_enumerable() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create upload");
        for number in 1..=3 {
            catalog
                .put_multipart_part(&part(upload.id, number, 1_024))
                .await
                .expect("put part");
        }

        let uploads = catalog
            .list_multipart_uploads(ListMultipartUploadsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: None,
                upload_id_marker: None,
                limit: 10,
            })
            .await
            .expect("list uploads");
        assert_eq!(uploads.uploads.len(), 1);

        let parts = catalog
            .list_multipart_parts(upload.id, None, 10)
            .await
            .expect("list parts");
        assert_eq!(
            parts
                .iter()
                .map(|part| part.number.get())
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "parts must enumerate in ascending order"
        );

        catalog
            .abort_multipart_upload(upload.id)
            .await
            .expect("abort");
        assert!(
            catalog
                .get_multipart_upload(upload.id)
                .await
                .expect("lookup")
                .is_none()
        );
    }

    /// Concurrent writers are group-committed. Whatever lands in one batch, the
    /// outcome must be what one transaction per command would have given:
    /// every success durable, and every refusal refused alone, without taking
    /// the commands beside it down or leaving any of its own writes behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_commands_commit_together_and_refusals_stay_alone() {
        use crate::MetadataRepository;
        use record_store_core::WriteOrigin;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("catalog.redb");
        let catalog = RedbMetadataRepository::open(&path).await.expect("catalog");
        let bucket = crate::test_support::bucket("group-commit");
        catalog.create_bucket(&bucket).await.expect("bucket");

        let mut tasks = Vec::new();
        for index in 0..400_u32 {
            let catalog = catalog.clone();
            let bucket = bucket.clone();
            tasks.push(tokio::spawn(async move {
                if index % 10 == 0 {
                    // A second bucket under a taken name: always refused.
                    let mut duplicate = crate::test_support::bucket("group-commit");
                    duplicate.id = record_store_core::BucketId::new();
                    (index, catalog.create_bucket(&duplicate).await.map(|_| ()))
                } else {
                    let object =
                        crate::test_support::object(bucket.id, &format!("k/{index:04}"), 1);
                    (
                        index,
                        catalog
                            .put_object(&object, None, WriteOrigin::Direct)
                            .await
                            .map(|_| ()),
                    )
                }
            }));
        }
        let mut refused = 0;
        for task in tasks {
            let (index, result) = task.await.expect("join");
            if index % 10 == 0 {
                assert!(
                    matches!(result, Err(MetadataError::BucketAlreadyExists)),
                    "{index}: {result:?}"
                );
                refused += 1;
            } else {
                result.unwrap_or_else(|error| panic!("{index} failed beside a refusal: {error}"));
            }
        }
        assert_eq!(refused, 40);
        drop(catalog);

        // Only puts this time, so no refusal splits a batch: writers that
        // arrive together share a commit instead of queueing for one each.
        let catalog = RedbMetadataRepository::open(directory.path().join("puts.redb"))
            .await
            .expect("catalog");
        catalog.create_bucket(&bucket).await.expect("bucket");
        let before = catalog.transactions_committed();
        let puts: Vec<_> = (0..400_u32)
            .map(|index| {
                let catalog = catalog.clone();
                let object = crate::test_support::object(bucket.id, &format!("p/{index:04}"), 1);
                tokio::spawn(
                    async move { catalog.put_object(&object, None, WriteOrigin::Direct).await },
                )
            })
            .collect();
        for put in puts {
            put.await.expect("join").expect("put");
        }
        let transactions = catalog.transactions_committed() - before;
        assert!(
            transactions < 200,
            "400 concurrent writes took {transactions} transactions: they are not being batched"
        );
        drop(catalog);

        // Durable, and nothing of a refused command committed.
        let reopened = RedbMetadataRepository::open(&path).await.expect("reopen");
        for index in (0..400_u32).filter(|index| index % 10 != 0) {
            let key = ObjectKey::new(format!("k/{index:04}")).expect("key");
            assert!(
                reopened
                    .get_object(bucket.id, &key)
                    .await
                    .expect("read")
                    .is_some(),
                "k/{index:04} was acknowledged and lost"
            );
        }
        assert_eq!(reopened.list_buckets().await.expect("buckets").len(), 1);
    }

    /// S3 pages uploads by the pair (key-marker, upload-id-marker), and a client
    /// that follows the specification sends a key marker, sometimes alone.
    /// Every such walk must return every upload exactly once.
    #[tokio::test]
    async fn multipart_uploads_page_by_key_marker_and_upload_id_marker() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        let mut expected = Vec::new();
        // Three uploads of one key, so a page can end in the middle of a key.
        for key in ["a", "b", "b", "b", "c", "d/1", "d/2"] {
            let mut upload = upload(bucket.id, key);
            upload.initiated_at += SignedDuration::from_micros(expected.len() as i64);
            catalog
                .create_multipart_upload(&upload)
                .await
                .expect("create upload");
            expected.push((key.to_owned(), upload.id));
        }
        let list = |prefix: &str, key_marker: Option<&str>, upload_id_marker, limit| {
            catalog.list_multipart_uploads(ListMultipartUploadsRequest {
                bucket_id: bucket.id,
                prefix: prefix.to_owned(),
                key_marker: key_marker.map(str::to_owned),
                upload_id_marker,
                limit,
            })
        };

        for limit in 1..=8 {
            let (mut seen, mut markers) = (Vec::new(), (None::<String>, None));
            loop {
                let page = list("", markers.0.as_deref(), markers.1, limit)
                    .await
                    .expect("page");
                seen.extend(page.uploads.iter().map(|u| (u.key.to_string(), u.id)));
                let Some(next) = page.next_upload_id_marker else {
                    break;
                };
                let last = page.uploads.last().expect("a truncated page is not empty");
                assert_eq!(last.id, next, "the next marker is the last upload returned");
                markers = (Some(last.key.to_string()), Some(next));
                assert!(seen.len() <= expected.len(), "paging must terminate");
            }
            assert_eq!(seen, expected, "limit {limit}: every upload once, in order");
        }

        // A key marker alone resumes after every upload of that key.
        let after_b = list("", Some("b"), None, 10).await.expect("key marker");
        let keys: Vec<_> = after_b.uploads.iter().map(|u| u.key.to_string()).collect();
        assert_eq!(keys, ["c", "d/1", "d/2"]);

        // A marker upload that has since been aborted restarts at its key:
        // repeated, never skipped.
        let (_, gone) = expected[2].clone();
        catalog.abort_multipart_upload(gone).await.expect("abort");
        let resumed = list("", Some("b"), Some(gone), 10).await.expect("resume");
        let ids: Vec<_> = resumed.uploads.iter().map(|u| u.id).collect();
        assert_eq!(ids[..2], [expected[1].1, expected[3].1]);
        assert_eq!(resumed.uploads.len(), 5);

        // A marker before the prefix never widens the listing past it.
        let within = list("d/", Some("a"), Some(expected[0].1), 10)
            .await
            .expect("prefix");
        let keys: Vec<_> = within.uploads.iter().map(|u| u.key.to_string()).collect();
        assert_eq!(keys, ["d/1", "d/2"]);
        let beyond = list("a", Some("z"), None, 10).await.expect("beyond");
        assert!(beyond.uploads.is_empty() && beyond.next_upload_id_marker.is_none());
    }

    #[tokio::test]
    async fn an_unknown_multipart_upload_is_reported_as_missing() {
        let (_directory, catalog) = catalog().await;
        assert!(
            catalog
                .get_multipart_upload(UploadId::new())
                .await
                .expect("lookup")
                .is_none()
        );
        assert!(matches!(
            catalog.abort_multipart_upload(UploadId::new()).await,
            Err(MetadataError::MultipartUploadNotFound)
        ));
    }

    /// Payload cleanup is what stops deleted objects leaking disk. A payload
    /// still referenced by any version must never be queued for removal.
    #[tokio::test]
    async fn deleted_payloads_are_queued_for_cleanup_once_unreferenced() {
        let (_directory, catalog, bucket) = catalog_with_bucket("photos").await;
        let stored = object(bucket.id, "a.txt", 64);
        catalog
            .put_object(&stored, None, WriteOrigin::Direct)
            .await
            .expect("put");
        assert!(
            catalog
                .payload_referenced(stored.id)
                .await
                .expect("referenced")
        );

        catalog
            .delete_object(bucket.id, &stored.key, NewDeleteMarker::generate())
            .await
            .expect("delete");
        let queued = catalog.pending_cleanup(10).await.expect("pending");
        assert!(queued.contains(&stored.id), "{queued:?}");

        catalog
            .complete_cleanup(stored.id)
            .await
            .expect("complete cleanup");
        assert!(
            catalog
                .pending_cleanup(10)
                .await
                .expect("pending")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_fresh_catalog_reports_itself_ready() {
        let (_directory, catalog) = catalog().await;
        catalog.check_ready().await.expect("ready");
    }

    /// With versioning on, a write keeps the previous version addressable and a
    /// delete hides the object behind a marker rather than destroying history.
    #[tokio::test]
    async fn versioned_writes_keep_history_and_deletes_leave_a_marker() {
        let (_directory, catalog, bucket) = catalog_with_bucket("versioned").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable versioning");

        let key = ObjectKey::new("note.txt").expect("key");
        let first = object(bucket.id, "note.txt", 3);
        let second = object(bucket.id, "note.txt", 5);
        catalog
            .put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("put");

        assert_eq!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .expect("current")
                .version_id,
            second.version_id,
            "the newest write is current"
        );
        assert!(
            catalog
                .get_object_version(bucket.id, &key, first.version_id)
                .await
                .expect("read")
                .is_some(),
            "the older version stays addressable"
        );

        catalog
            .delete_object(bucket.id, &key, NewDeleteMarker::generate())
            .await
            .expect("delete");
        assert!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .is_none(),
            "a delete marker hides the object"
        );

        let page = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: None,
                version_id_marker: None,
                limit: 10,
            })
            .await
            .expect("list versions");
        assert_eq!(
            page.versions.len(),
            3,
            "two writes and one marker remain listed: {:?}",
            page.versions
        );
    }

    /// Deleting one version must not disturb the others, and deleting a version
    /// that was never stored has to be reported as absent rather than as success.
    #[tokio::test]
    async fn a_single_version_can_be_removed_without_touching_the_rest() {
        let (_directory, catalog, bucket) = catalog_with_bucket("versioned").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable versioning");
        let key = ObjectKey::new("note.txt").expect("key");
        let first = object(bucket.id, "note.txt", 3);
        let second = object(bucket.id, "note.txt", 5);
        catalog
            .put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("put");

        let removed = catalog
            .delete_object_version(
                bucket.id,
                &key,
                first.version_id,
                LockRelease::new(Timestamp::now(), 5),
            )
            .await
            .expect("delete version");
        assert!(removed.is_some());
        assert!(
            catalog
                .get_object_version(bucket.id, &key, first.version_id)
                .await
                .expect("read")
                .is_none()
        );
        assert!(
            catalog
                .get_object_version(bucket.id, &key, second.version_id)
                .await
                .expect("read")
                .is_some(),
            "the surviving version is untouched"
        );

        assert!(
            catalog
                .delete_object_version(
                    bucket.id,
                    &key,
                    VersionId::new(),
                    LockRelease::new(Timestamp::now(), 5),
                )
                .await
                .expect("delete version")
                .is_none(),
            "removing a version that was never stored reports absence"
        );
    }

    /// Suspended versioning writes to the null version, replacing it in place
    /// while leaving the versions written before suspension intact.
    #[tokio::test]
    async fn a_suspended_bucket_replaces_its_null_version_in_place() {
        let (_directory, catalog, bucket) = catalog_with_bucket("suspended").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let key = ObjectKey::new("note.txt").expect("key");
        let versioned = object(bucket.id, "note.txt", 3);
        catalog
            .put_object(&versioned, None, WriteOrigin::Direct)
            .await
            .expect("put");

        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Suspended)
            .await
            .expect("suspend");
        let first_null = object(bucket.id, "note.txt", 5);
        let second_null = object(bucket.id, "note.txt", 7);
        catalog
            .put_object(&first_null, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second_null, None, WriteOrigin::Direct)
            .await
            .expect("put");

        assert!(
            catalog
                .get_object_version(bucket.id, &key, versioned.version_id)
                .await
                .expect("read")
                .is_some(),
            "history from before suspension survives"
        );
        assert!(
            catalog
                .get_null_version(bucket.id, &key)
                .await
                .expect("read")
                .is_some()
        );
    }

    /// Version listing pages like object listing does, and the marker pair has
    /// to resume exactly where the previous page stopped.
    #[tokio::test]
    async fn version_listing_resumes_from_its_marker() {
        let (_directory, catalog, bucket) = catalog_with_bucket("versioned").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        for _ in 0..3 {
            catalog
                .put_object(&object(bucket.id, "note.txt", 1), None, WriteOrigin::Direct)
                .await
                .expect("put");
        }

        let first = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: None,
                version_id_marker: None,
                limit: 2,
            })
            .await
            .expect("list");
        assert_eq!(first.versions.len(), 2);

        let last = &first.versions.last().expect("entry").record;
        let rest = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: Some(last.key().as_str().to_owned()),
                version_id_marker: Some(last.version_id()),
                limit: 10,
            })
            .await
            .expect("list");
        assert_eq!(rest.versions.len(), 1, "the last page holds the remainder");
    }

    /// Payload references are what garbage collection consults. A payload owned
    /// by any surviving version must never be reported as collectable.
    #[tokio::test]
    async fn payload_references_follow_the_versions_that_own_them() {
        let (_directory, catalog, bucket) = catalog_with_bucket("payloads").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let key = ObjectKey::new("note.txt").expect("key");
        let first = object(bucket.id, "note.txt", 3);
        let second = object(bucket.id, "note.txt", 5);
        catalog
            .put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("put");

        assert!(catalog.payload_referenced(first.id).await.expect("read"));
        assert!(catalog.payload_referenced(second.id).await.expect("read"));

        let page = catalog
            .list_payload_references(None, 10)
            .await
            .expect("list references");
        assert!(page.object_ids.contains(&first.id), "{page:?}");
        assert!(page.object_ids.contains(&second.id), "{page:?}");

        catalog
            .delete_object_version(
                bucket.id,
                &key,
                first.version_id,
                LockRelease::new(Timestamp::now(), 5),
            )
            .await
            .expect("delete version");
        assert!(
            !catalog.payload_referenced(first.id).await.expect("read"),
            "a removed version releases its payload"
        );
        assert!(
            catalog.payload_referenced(second.id).await.expect("read"),
            "the surviving version keeps its own"
        );
    }

    #[tokio::test]
    async fn a_payload_nobody_ever_stored_is_not_referenced() {
        let (_directory, catalog) = catalog().await;
        assert!(
            !catalog
                .payload_referenced(record_store_core::ObjectId::new())
                .await
                .expect("read")
        );
    }

    /// A part still held by an open multipart upload owns its payload, so
    /// collection must not reclaim it mid-upload.
    #[tokio::test]
    async fn an_open_multipart_part_keeps_its_payload_referenced() {
        let (_directory, catalog, bucket) = catalog_with_bucket("multipart").await;
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create upload");
        let stored = part(upload.id, 1, 1_024);
        catalog.put_multipart_part(&stored).await.expect("put part");

        assert!(
            catalog
                .payload_referenced(stored.object_id)
                .await
                .expect("read"),
            "an in-flight part owns its payload"
        );

        catalog
            .abort_multipart_upload(upload.id)
            .await
            .expect("abort");
        assert!(
            !catalog
                .payload_referenced(stored.object_id)
                .await
                .expect("read"),
            "aborting releases it"
        );
    }

    #[tokio::test]
    async fn reads_against_an_absent_object_report_absence_rather_than_failing() {
        let (_directory, catalog, bucket) = catalog_with_bucket("empty").await;
        let key = ObjectKey::new("absent.txt").expect("key");
        assert!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .is_none()
        );
        assert!(
            catalog
                .get_object_version(bucket.id, &key, VersionId::new())
                .await
                .expect("read")
                .is_none()
        );
        assert!(
            catalog
                .get_null_version(bucket.id, &key)
                .await
                .expect("read")
                .is_none()
        );
    }

    /// Enabling versioning is reversible only as far as suspension. Going back
    /// to disabled would strand the versions already written, so the transition
    /// is refused outright rather than silently dropping history.
    #[tokio::test]
    async fn versioning_cannot_be_switched_back_off_once_enabled() {
        let (_directory, catalog, bucket) = catalog_with_bucket("versioned").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");

        assert!(matches!(
            catalog
                .set_bucket_versioning(bucket.id, VersioningState::Disabled)
                .await,
            Err(MetadataError::InvalidVersioningTransition)
        ));

        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Suspended)
            .await
            .expect("suspending is allowed");
        // Suspending first does permit a return to disabled. The guard only
        // blocks the direct Enabled -> Disabled jump, which is the transition
        // that would strand history without the operator having said so twice.
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Disabled)
            .await
            .expect("disabling from suspended is permitted");
    }

    /// A quota is enforced at publication, which is the only place it can be
    /// enforced transactionally. Accepting a write past the limit would make the
    /// quota advisory rather than real.
    #[tokio::test]
    async fn a_byte_quota_refuses_the_write_that_would_exceed_it() {
        let (_directory, catalog, bucket) = catalog_with_bucket("bounded").await;
        catalog
            .set_bucket_quota(
                bucket.id,
                BucketQuota {
                    bytes: ByteQuota::Limit(100),
                    objects: ObjectCountQuota::Unlimited,
                },
            )
            .await
            .expect("set quota");

        catalog
            .put_object(
                &object(bucket.id, "small.txt", 60),
                None,
                WriteOrigin::Direct,
            )
            .await
            .expect("a write inside the budget is accepted");
        assert!(matches!(
            catalog
                .put_object(
                    &object(bucket.id, "large.txt", 60),
                    None,
                    WriteOrigin::Direct
                )
                .await,
            Err(MetadataError::QuotaExceeded)
        ));
    }

    #[tokio::test]
    async fn an_object_count_quota_refuses_the_object_that_would_exceed_it() {
        let (_directory, catalog, bucket) = catalog_with_bucket("counted").await;
        catalog
            .set_bucket_quota(
                bucket.id,
                BucketQuota {
                    bytes: ByteQuota::Unlimited,
                    objects: ObjectCountQuota::Limit(1),
                },
            )
            .await
            .expect("set quota");

        catalog
            .put_object(
                &object(bucket.id, "first.txt", 1),
                None,
                WriteOrigin::Direct,
            )
            .await
            .expect("first");
        assert!(matches!(
            catalog
                .put_object(
                    &object(bucket.id, "second.txt", 1),
                    None,
                    WriteOrigin::Direct
                )
                .await,
            Err(MetadataError::QuotaExceeded)
        ));
    }

    /// Setting a quota below what is already stored would leave the bucket
    /// permanently over its limit, so it is refused rather than applied.
    #[tokio::test]
    async fn a_quota_below_current_usage_is_refused() {
        let (_directory, catalog, bucket) = catalog_with_bucket("occupied").await;
        catalog
            .put_object(&object(bucket.id, "a.txt", 500), None, WriteOrigin::Direct)
            .await
            .expect("put");

        assert!(matches!(
            catalog
                .set_bucket_quota(
                    bucket.id,
                    BucketQuota {
                        bytes: ByteQuota::Limit(100),
                        objects: ObjectCountQuota::Unlimited,
                    },
                )
                .await,
            Err(MetadataError::QuotaExceeded)
        ));
    }

    /// A multipart upload is a state machine. Uploading into a completed one, or
    /// completing it twice, has to be refused or two writers could both believe
    /// they own the object.
    #[tokio::test]
    async fn a_multipart_upload_refuses_conflicting_state_changes() {
        let (_directory, catalog, bucket) = catalog_with_bucket("multipart").await;
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create");
        catalog
            .put_multipart_part(&part(upload.id, 1, 8))
            .await
            .expect("put part");

        let committed = object(bucket.id, "big.bin", 8);
        catalog
            .claim_multipart_completion(upload.id, committed.id)
            .await
            .expect("begin completion");

        assert!(
            matches!(
                catalog.put_multipart_part(&part(upload.id, 2, 8)).await,
                Err(MetadataError::MultipartStateConflict)
            ),
            "parts cannot be added once completion has begun"
        );
    }

    /// A catalog with an upload of two parts, and the object they assemble.
    async fn with_upload(
        versioning: VersioningState,
    ) -> (
        tempfile::TempDir,
        RedbMetadataRepository,
        MultipartUpload,
        ObjectMetadata,
    ) {
        let (directory, catalog, bucket) = catalog_with_bucket("multipart").await;
        if versioning != VersioningState::Disabled {
            catalog
                .set_bucket_versioning(bucket.id, versioning)
                .await
                .expect("versioning");
        }
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create");
        for number in [1, 2] {
            catalog
                .put_multipart_part(&part(upload.id, number, 8))
                .await
                .expect("put part");
        }
        let assembled = object(bucket.id, "big.bin", 16);
        (directory, catalog, upload, assembled)
    }

    fn manifest() -> Checksum {
        Checksum::sha256([7; 32])
    }

    /// Everything a completion changes is visible after one commit: the version,
    /// the upload being gone, its parts awaiting cleanup, and the saved result.
    #[tokio::test]
    async fn a_completion_settles_the_upload_in_the_commit_that_publishes_it() {
        let (_directory, catalog, upload, assembled) = with_upload(VersioningState::Disabled).await;
        let parts = catalog
            .list_multipart_parts(upload.id, None, 10)
            .await
            .expect("parts");
        catalog
            .claim_multipart_completion(upload.id, assembled.id)
            .await
            .expect("claim");

        let before = catalog.transactions_committed();
        let commit = catalog
            .complete_multipart_upload(upload.id, &assembled, &manifest())
            .await
            .expect("complete");
        assert_eq!(catalog.transactions_committed() - before, 1);

        assert_eq!(commit.parts, parts);
        assert!(commit.replaced.is_empty());
        assert_eq!(
            catalog
                .get_object(upload.bucket_id, &upload.key)
                .await
                .expect("read"),
            Some(assembled.clone())
        );
        assert_eq!(
            catalog.get_multipart_upload(upload.id).await.expect("read"),
            None
        );
        let mut queued = catalog.pending_cleanup(10).await.expect("cleanup");
        queued.sort_unstable();
        let mut expected: Vec<_> = parts.iter().map(|part| part.object_id).collect();
        expected.sort_unstable();
        assert_eq!(queued, expected, "the parts and nothing else");
        let usage = catalog.storage_usage().await.expect("usage");
        assert_eq!((usage.object_count, usage.bytes_used), (1, 16));
        assert_eq!(
            catalog.bucket_usage().await.expect("usage")[&upload.bucket_id].multipart_bytes,
            0
        );
        assert_eq!(
            catalog
                .get_multipart_completion(upload.id)
                .await
                .expect("read"),
            Some(MultipartCompletion {
                upload_id: upload.id,
                manifest: manifest(),
                metadata: assembled,
            })
        );
    }

    /// Only the attempt that holds the claim can publish. One that was replaced
    /// must change nothing, however late its commit arrives.
    #[tokio::test]
    async fn only_the_attempt_that_holds_the_claim_can_publish() {
        let (_directory, catalog, upload, first) = with_upload(VersioningState::Disabled).await;
        let refused = |result| matches!(result, Err(MetadataError::MultipartStateConflict));

        assert!(
            refused(
                catalog
                    .complete_multipart_upload(upload.id, &first, &manifest())
                    .await
            ),
            "nothing was claimed"
        );

        catalog
            .claim_multipart_completion(upload.id, first.id)
            .await
            .expect("first claim");
        let second = object(upload.bucket_id, "big.bin", 16);
        catalog
            .claim_multipart_completion(upload.id, second.id)
            .await
            .expect("second claim replaces the first");
        assert!(refused(
            catalog
                .complete_multipart_upload(upload.id, &first, &manifest())
                .await
        ));
        assert_eq!(
            catalog
                .get_object(upload.bucket_id, &upload.key)
                .await
                .expect("read"),
            None
        );

        let mut elsewhere = second.clone();
        elsewhere.key = ObjectKey::new("other.bin").expect("key");
        assert!(
            refused(
                catalog
                    .complete_multipart_upload(upload.id, &elsewhere, &manifest())
                    .await
            ),
            "the claim is for the key the upload was created for"
        );

        catalog
            .complete_multipart_upload(upload.id, &second, &manifest())
            .await
            .expect("the current claim publishes");
        assert!(
            matches!(
                catalog
                    .complete_multipart_upload(upload.id, &second, &manifest())
                    .await,
                Err(MetadataError::MultipartUploadNotFound)
            ),
            "and only once"
        );
    }

    /// A refusal halfway through must not leave the upload half settled.
    #[tokio::test]
    async fn a_completion_over_quota_leaves_the_upload_as_it_was() {
        let (_directory, catalog, upload, assembled) = with_upload(VersioningState::Disabled).await;
        catalog
            .set_bucket_quota(
                upload.bucket_id,
                BucketQuota {
                    bytes: ByteQuota::Limit(20),
                    objects: ObjectCountQuota::Unlimited,
                },
            )
            .await
            .expect("quota");
        catalog
            .claim_multipart_completion(upload.id, assembled.id)
            .await
            .expect("claim");
        assert!(matches!(
            catalog
                .complete_multipart_upload(upload.id, &assembled, &manifest())
                .await,
            Err(MetadataError::QuotaExceeded)
        ));
        assert_eq!(
            catalog
                .list_multipart_parts(upload.id, None, 10)
                .await
                .expect("the upload still has its parts")
                .len(),
            2
        );
        assert!(catalog.pending_cleanup(10).await.expect("read").is_empty());
        assert_eq!(
            catalog
                .get_multipart_completion(upload.id)
                .await
                .expect("read"),
            None
        );
    }

    /// Results are dropped once they are older than the retention, by the
    /// completions that come after them.
    #[tokio::test]
    async fn a_later_completion_drops_expired_results() {
        let (_directory, catalog, bucket) = catalog_with_bucket("multipart").await;
        let start = Timestamp::from_unix_seconds(1_700_000_000).expect("timestamp");
        let after = |duration| start.checked_add(duration).expect("timestamp");
        let hour = record_store_core::SignedDuration::from_hours(1);
        let mut uploads = Vec::new();
        for completed_at in [
            start,
            after(hour),
            after(MULTIPART_COMPLETION_RETENTION + hour),
        ] {
            let upload = upload(bucket.id, "big.bin");
            catalog
                .create_multipart_upload(&upload)
                .await
                .expect("create");
            let mut assembled = object(bucket.id, "big.bin", 0);
            assembled.created_at = completed_at;
            catalog
                .claim_multipart_completion(upload.id, assembled.id)
                .await
                .expect("claim");
            catalog
                .complete_multipart_upload(upload.id, &assembled, &manifest())
                .await
                .expect("complete");
            uploads.push(upload.id);
        }

        let mut kept = Vec::new();
        for id in uploads {
            kept.push(catalog.get_multipart_completion(id).await.expect("read"));
        }
        assert!(kept[0].is_none(), "a day and an hour old");
        let second = kept[1].as_ref().expect("exactly a day old");
        assert!(second.expired_at(after(MULTIPART_COMPLETION_RETENTION + hour)));
        assert!(!second.expired_at(after(MULTIPART_COMPLETION_RETENTION)));
        assert!(kept[2].is_some());
    }

    /// An upload whose completion was cut off before the commit goes back to
    /// being active, parts and all, so that it can be completed again.
    #[tokio::test]
    async fn an_interrupted_completion_is_recoverable() {
        let (_directory, catalog, upload, assembled) = with_upload(VersioningState::Disabled).await;
        catalog
            .claim_multipart_completion(upload.id, assembled.id)
            .await
            .expect("claim");

        let recovered = catalog
            .recover_multipart_completions()
            .await
            .expect("recover");
        assert!(recovered.parts.is_empty(), "{recovered:?}");
        assert_eq!(
            catalog
                .get_multipart_upload(upload.id)
                .await
                .expect("read")
                .expect("the upload is still there")
                .state,
            MultipartUploadState::Active
        );
    }

    /// Releases that published the object and removed the upload in two commits
    /// could stop in between. If the key was then overwritten, the object is no
    /// longer current, and resetting the upload would let it be completed again.
    #[tokio::test]
    async fn recovery_finishes_an_upload_whose_object_is_no_longer_current() {
        let (_directory, catalog, upload, assembled) = with_upload(VersioningState::Enabled).await;
        catalog
            .command(MetadataCommand::BeginMultipartCompletion {
                upload_id: upload.id,
                object_id: assembled.id,
            })
            .await
            .expect("begin");
        catalog
            .put_object(&assembled, None, WriteOrigin::MultipartCompletion)
            .await
            .expect("publish");
        catalog
            .put_object(
                &object(upload.bucket_id, "big.bin", 3),
                None,
                WriteOrigin::Direct,
            )
            .await
            .expect("overwrite");

        let recovered = catalog
            .recover_multipart_completions()
            .await
            .expect("recover");
        assert_eq!(recovered.parts.len(), 2);
        assert_eq!(
            catalog.get_multipart_upload(upload.id).await.expect("read"),
            None
        );
    }

    /// A bucket's CORS policy decides which websites may read its objects, so it
    /// has to survive a round trip exactly and be removable.
    #[tokio::test]
    async fn a_cors_policy_round_trips_and_can_be_cleared() {
        let (_directory, catalog, bucket) = catalog_with_bucket("cors").await;
        catalog
            .set_bucket_cors(bucket.id, Some(cors_configuration()))
            .await
            .expect("set cors");
        assert!(
            catalog
                .get_bucket(bucket.id)
                .await
                .expect("read")
                .expect("bucket")
                .cors
                .is_some()
        );

        catalog
            .set_bucket_cors(bucket.id, None)
            .await
            .expect("clear cors");
        assert!(
            catalog
                .get_bucket(bucket.id)
                .await
                .expect("read")
                .expect("bucket")
                .cors
                .is_none()
        );
    }

    /// A delete marker can itself be the current version, and writing again has
    /// to make the new object current without disturbing the marker's place in
    /// history. Getting this wrong makes a deleted object reappear or stay gone.
    #[tokio::test]
    async fn a_write_after_a_delete_marker_becomes_current_again() {
        let (_directory, catalog, bucket) = catalog_with_bucket("resurrect").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let key = ObjectKey::new("note.txt").expect("key");

        catalog
            .put_object(&object(bucket.id, "note.txt", 3), None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .delete_object(bucket.id, &key, NewDeleteMarker::generate())
            .await
            .expect("delete");
        assert!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .is_none()
        );

        let revived = object(bucket.id, "note.txt", 7);
        catalog
            .put_object(&revived, None, WriteOrigin::Direct)
            .await
            .expect("put");
        assert_eq!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .expect("current")
                .version_id,
            revived.version_id
        );

        let page = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: None,
                version_id_marker: None,
                limit: 10,
            })
            .await
            .expect("list versions");
        assert_eq!(page.versions.len(), 3, "the marker stays in history");
        assert!(
            page.versions.first().expect("newest").is_latest,
            "the newest entry is the current one"
        );
    }

    /// Removing the current version has to promote the next one rather than
    /// leaving the key with no current version at all.
    #[tokio::test]
    async fn deleting_the_current_version_promotes_the_previous_one() {
        let (_directory, catalog, bucket) = catalog_with_bucket("promote").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let key = ObjectKey::new("note.txt").expect("key");
        let first = object(bucket.id, "note.txt", 3);
        let second = object(bucket.id, "note.txt", 5);
        catalog
            .put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("put");

        catalog
            .delete_object_version(
                bucket.id,
                &key,
                second.version_id,
                LockRelease::new(Timestamp::now(), 5),
            )
            .await
            .expect("delete current");

        assert_eq!(
            catalog
                .get_object(bucket.id, &key)
                .await
                .expect("read")
                .expect("current")
                .version_id,
            first.version_id,
            "the older version must become current"
        );
    }

    /// Usage counters have to follow version deletion too, or a versioned bucket
    /// would drift permanently over its quota as history is pruned.
    #[tokio::test]
    async fn usage_follows_version_deletion_in_a_versioned_bucket() {
        let (_directory, catalog, bucket) = catalog_with_bucket("counted").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        let key = ObjectKey::new("note.txt").expect("key");
        let first = object(bucket.id, "note.txt", 100);
        let second = object(bucket.id, "note.txt", 200);
        catalog
            .put_object(&first, None, WriteOrigin::Direct)
            .await
            .expect("put");
        catalog
            .put_object(&second, None, WriteOrigin::Direct)
            .await
            .expect("put");

        let usage = catalog.bucket_usage().await.expect("usage");
        let before = usage.get(&bucket.id).expect("summary");
        assert_eq!(before.version_count, 2);
        assert_eq!(before.version_bytes, 300);

        catalog
            .delete_object_version(
                bucket.id,
                &key,
                first.version_id,
                LockRelease::new(Timestamp::now(), 5),
            )
            .await
            .expect("delete version");

        let usage = catalog.bucket_usage().await.expect("usage");
        let after = usage.get(&bucket.id).expect("summary");
        assert_eq!(after.version_count, 1);
        assert_eq!(after.version_bytes, 200);
    }

    /// Listing has to page across keys as well as within one, so a marker naming
    /// the last key of a page resumes at the next key rather than repeating it.
    #[tokio::test]
    async fn version_listing_pages_across_keys() {
        let (_directory, catalog, bucket) = catalog_with_bucket("paged").await;
        catalog
            .set_bucket_versioning(bucket.id, VersioningState::Enabled)
            .await
            .expect("enable");
        for key in ["a", "b", "c"] {
            catalog
                .put_object(&object(bucket.id, key, 1), None, WriteOrigin::Direct)
                .await
                .expect("put");
        }

        let first = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: None,
                version_id_marker: None,
                limit: 2,
            })
            .await
            .expect("list");
        assert_eq!(first.versions.len(), 2);

        let last = &first.versions.last().expect("entry").record;
        let rest = catalog
            .list_object_versions(ListObjectVersionsRequest {
                bucket_id: bucket.id,
                prefix: String::new(),
                key_marker: Some(last.key().as_str().to_owned()),
                version_id_marker: Some(last.version_id()),
                limit: 10,
            })
            .await
            .expect("list");
        assert_eq!(rest.versions.len(), 1);
        assert_ne!(
            rest.versions[0].record.key().as_str(),
            last.key().as_str(),
            "the marker's own key must not repeat"
        );
    }

    /// Multipart parts count towards the bucket's footprint while they are in
    /// flight, so a stalled upload is visible rather than invisible storage.
    #[tokio::test]
    async fn in_flight_multipart_parts_are_counted_against_the_bucket() {
        let (_directory, catalog, bucket) = catalog_with_bucket("inflight").await;
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create");
        catalog
            .put_multipart_part(&part(upload.id, 1, 4_096))
            .await
            .expect("put part");

        let usage = catalog.bucket_usage().await.expect("usage");
        let summary = usage.get(&bucket.id).expect("summary");
        assert_eq!(summary.multipart_bytes, 4_096, "{summary:?}");

        catalog
            .abort_multipart_upload(upload.id)
            .await
            .expect("abort");
        let usage = catalog.bucket_usage().await.expect("usage");
        assert_eq!(
            usage.get(&bucket.id).expect("summary").multipart_bytes,
            0,
            "aborting releases the reservation"
        );
    }

    /// Parts enumerate from a marker so a client can resume listing a large
    /// upload without re-reading what it already has.
    #[tokio::test]
    async fn multipart_parts_page_from_a_marker() {
        let (_directory, catalog, bucket) = catalog_with_bucket("paged-parts").await;
        let upload = upload(bucket.id, "big.bin");
        catalog
            .create_multipart_upload(&upload)
            .await
            .expect("create");
        for number in 1..=3 {
            catalog
                .put_multipart_part(&part(upload.id, number, 8))
                .await
                .expect("put part");
        }

        let first = catalog
            .list_multipart_parts(upload.id, None, 2)
            .await
            .expect("list");
        assert_eq!(
            first
                .iter()
                .map(|part| part.number.get())
                .collect::<Vec<_>>(),
            vec![1, 2]
        );

        let rest = catalog
            .list_multipart_parts(upload.id, Some(first[1].number), 10)
            .await
            .expect("list");
        assert_eq!(
            rest.iter()
                .map(|part| part.number.get())
                .collect::<Vec<_>>(),
            vec![3],
            "the marker part must not repeat"
        );
    }
}
