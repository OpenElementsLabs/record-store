//! Streaming object storage boundary and local filesystem implementation.

use std::{
    io,
    path::{Path, PathBuf},
};

use record_store_core::ObjectId;
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
};
use tracing::warn;
use uuid::Uuid;

use crate::layout::{
    PublicationRecord, STORAGE_FORMAT_VERSION, StorageFormatRecord, StorageLayout,
};
use crate::publish::PayloadState;
use crate::*;

/// Compares the catalog with the payload files, and lists the files that nothing
/// refers to.
///
/// Uploads may run meanwhile. The listed files are safe to delete all the same,
/// because an upload that is not settled is never among them.
pub(crate) async fn inspect_consistency(
    store: &LocalFilesystemStore,
    maximum_entries: usize,
) -> Result<(StorageInspection, Vec<ObjectId>), StorageError> {
    if maximum_entries == 0 || maximum_entries > 1_000_000 {
        return Err(StorageError::Filesystem {
            operation: "validate storage inspection bound",
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "maximum_entries must be between 1 and 1000000",
            ),
        });
    }
    let mut report = StorageInspection::default();
    let mut cursor = None;
    loop {
        let remaining = maximum_entries.saturating_sub(report.metadata_payloads_scanned as usize);
        if remaining == 0 {
            report.truncated = true;
            break;
        }
        let page = store
            .metadata
            .list_payload_references(cursor, remaining.min(1_000))
            .await?;
        for object_id in page.object_ids {
            report.metadata_payloads_scanned = report.metadata_payloads_scanned.saturating_add(1);
            if !fs::try_exists(store.layout.payload_path(object_id))
                .await
                .map_err(|source| filesystem("inspect referenced payload", source))?
            {
                report.metadata_without_data = report.metadata_without_data.saturating_add(1);
                if report.missing_payload_samples.len() < 100 {
                    report.missing_payload_samples.push(object_id);
                }
            }
        }
        cursor = page.next_object_id;
        if cursor.is_none() {
            break;
        }
    }

    let mut orphan_payloads = Vec::new();
    let mut first_level = fs::read_dir(&store.layout.objects)
        .await
        .map_err(|source| filesystem("scan object data", source))?;
    'outer: while let Some(first) = first_level
        .next_entry()
        .await
        .map_err(|source| filesystem("read object data directory", source))?
    {
        if !first
            .file_type()
            .await
            .map_err(|source| filesystem("inspect object data directory", source))?
            .is_dir()
        {
            report.unknown_data_entries = report.unknown_data_entries.saturating_add(1);
            continue;
        }
        let mut second_level = fs::read_dir(first.path())
            .await
            .map_err(|source| filesystem("scan object data shard", source))?;
        while let Some(second) = second_level
            .next_entry()
            .await
            .map_err(|source| filesystem("read object data shard", source))?
        {
            if !second
                .file_type()
                .await
                .map_err(|source| filesystem("inspect object data shard", source))?
                .is_dir()
            {
                report.unknown_data_entries = report.unknown_data_entries.saturating_add(1);
                continue;
            }
            let mut payloads = fs::read_dir(second.path())
                .await
                .map_err(|source| filesystem("scan payload shard", source))?;
            while let Some(payload) = payloads
                .next_entry()
                .await
                .map_err(|source| filesystem("read payload shard", source))?
            {
                if report.data_payloads_scanned as usize >= maximum_entries {
                    report.truncated = true;
                    break 'outer;
                }
                let name = payload.file_name();
                let Some(name) = name.to_str() else {
                    report.unknown_data_entries = report.unknown_data_entries.saturating_add(1);
                    continue;
                };
                let Ok(uuid) = Uuid::parse_str(name) else {
                    report.unknown_data_entries = report.unknown_data_entries.saturating_add(1);
                    continue;
                };
                let object_id = ObjectId::from_uuid(uuid);
                if payload.path() != store.layout.payload_path(object_id)
                    || !payload
                        .file_type()
                        .await
                        .map_err(|source| filesystem("inspect payload", source))?
                        .is_file()
                {
                    report.unknown_data_entries = report.unknown_data_entries.saturating_add(1);
                    continue;
                }
                report.data_payloads_scanned = report.data_payloads_scanned.saturating_add(1);
                match store.payload_state(object_id).await? {
                    PayloadState::Referenced => {}
                    PayloadState::Unsettled => {
                        report.unsettled_payloads = report.unsettled_payloads.saturating_add(1);
                    }
                    PayloadState::Orphaned => {
                        report.data_without_metadata =
                            report.data_without_metadata.saturating_add(1);
                        if report.orphan_payload_samples.len() < 100 {
                            report.orphan_payload_samples.push(object_id);
                        }
                        orphan_payloads.push(object_id);
                    }
                }
            }
        }
    }

    let mut temporary = fs::read_dir(&store.layout.temporary)
        .await
        .map_err(|source| filesystem("scan temporary state", source))?;
    while let Some(entry) = temporary
        .next_entry()
        .await
        .map_err(|source| filesystem("read temporary state", source))?
    {
        let name = entry.file_name();
        let recognized = name.to_str().is_some_and(|name| {
            is_recognized_upload_name(name)
                || name
                    .strip_suffix(".publish")
                    .is_some_and(|id| Uuid::parse_str(id).is_ok())
        });
        if recognized {
            report.recognized_temporary_entries =
                report.recognized_temporary_entries.saturating_add(1);
        } else {
            report.unknown_temporary_entries = report.unknown_temporary_entries.saturating_add(1);
        }
    }
    Ok((report, orphan_payloads))
}

pub(crate) async fn initialize_storage_format(layout: &StorageLayout) -> Result<(), StorageError> {
    let path = layout.system.join("storage-format.json");
    match fs::read(&path).await {
        Ok(encoded) => {
            if encoded.len() > 4_096 {
                return Err(filesystem(
                    "read storage format",
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "storage format record is oversized",
                    ),
                ));
            }
            let record: StorageFormatRecord = serde_json::from_slice(&encoded)?;
            if record.storage_format_version != STORAGE_FORMAT_VERSION {
                return Err(filesystem(
                    "check storage format",
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "storage format {} is unsupported by format {}",
                            record.storage_format_version, STORAGE_FORMAT_VERSION
                        ),
                    ),
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let encoded = serde_json::to_vec(&StorageFormatRecord {
                storage_format_version: STORAGE_FORMAT_VERSION,
            })?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .map_err(|source| filesystem("create storage format", source))?;
            file.write_all(&encoded)
                .await
                .map_err(|source| filesystem("write storage format", source))?;
            file.sync_all()
                .await
                .map_err(|source| filesystem("synchronize storage format", source))?;
            sync_directory(layout.system.clone()).await
        }
        Err(source) => Err(filesystem("read storage format", source)),
    }
}

pub(crate) struct TemporaryFileGuard {
    path: PathBuf,
    active: bool,
}

impl TemporaryFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(crate) async fn cleanup_file(path: &Path) -> bool {
    match fs::remove_file(path).await {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            warn!(error = %error, "failed to clean up storage file");
            false
        }
    }
}

/// Suffix of a publication record that is still being written.
///
/// A record only ever appears under its `.publish` name complete: it is written
/// here, synchronized, and renamed into place. A crash before the rename leaves
/// this file behind, which start-up discards like any abandoned upload.
pub(crate) const PARTIAL_PUBLICATION_SUFFIX: &str = ".publish.partial";

pub(crate) async fn write_publication_record(
    path: &Path,
    record: &PublicationRecord,
) -> Result<(), StorageError> {
    let encoded = serde_json::to_vec(record)?;
    let mut partial_name = path.as_os_str().to_owned();
    partial_name.push(".partial");
    let partial = std::path::PathBuf::from(partial_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .await
        .map_err(|source| filesystem("create publication record", source))?;
    // Ours from here until the rename. A write or sync that fails must not
    // leave it behind: a replica transfer retries under the same object id,
    // and the leftover would refuse every retry until the next restart.
    let mut partial_cleanup = TemporaryFileGuard::new(partial.clone());
    file.write_all(&encoded)
        .await
        .map_err(|source| filesystem("write publication record", source))?;
    file.sync_all()
        .await
        .map_err(|source| filesystem("synchronize publication record", source))?;
    drop(file);
    fs::rename(&partial, path)
        .await
        .map_err(|source| filesystem("publish publication record", source))?;
    partial_cleanup.disarm();
    let parent = path.parent().ok_or_else(|| {
        filesystem(
            "resolve publication directory",
            io::Error::other("publication path has no parent"),
        )
    })?;
    sync_directory(parent.to_path_buf()).await
}

pub(crate) async fn sync_directory(path: PathBuf) -> Result<(), StorageError> {
    tokio::task::spawn_blocking(move || {
        let directory = std::fs::File::open(path)
            .map_err(|source| filesystem("open payload directory", source))?;
        directory
            .sync_all()
            .map_err(|source| filesystem("synchronize payload directory", source))
    })
    .await?
}

pub(crate) fn filesystem(operation: &'static str, source: io::Error) -> StorageError {
    StorageError::Filesystem { operation, source }
}

pub(crate) fn is_recognized_upload_name(name: &str) -> bool {
    if let Some(id) = name.strip_suffix(".upload") {
        return Uuid::parse_str(id).is_ok();
    }
    // A publication record interrupted before it was renamed into place: the
    // payload it would have guarded was never moved, so it is only residue.
    if let Some(id) = name.strip_suffix(PARTIAL_PUBLICATION_SUFFIX) {
        return Uuid::parse_str(id).is_ok();
    }
    // An abandoned replica transfer is recognized so that a restart cleans it up
    // instead of leaking staged bytes.
    name.strip_suffix(".replica")
        .and_then(|scoped| scoped.split_once('-'))
        .is_some_and(|(id, scope)| {
            Uuid::parse_str(id).is_ok()
                && scope.len() == 16
                && scope.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

#[cfg(test)]
mod tests {

    use record_store_core::{
        Bucket, BucketId, BucketName, BucketQuota, ObjectId, ObjectKey, OrganizationId, Timestamp,
        VersioningState,
    };
    use record_store_metadata::{MetadataRepository, RedbMetadataRepository};
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::layout::PublicationRecord;

    /// A record that could not be published leaves nothing under its partial
    /// name, so a retry under the same object id -- a replica transfer keeps the
    /// one it was given -- is not refused as already existing.
    #[tokio::test]
    async fn a_failed_publication_record_leaves_no_partial_behind() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("object.publish");
        let record = PublicationRecord {
            object_id: ObjectId::new(),
            bucket_id: None,
            key: None,
        };
        // A non-empty directory where the record belongs makes the final
        // rename fail after the partial was written and synchronized.
        fs::create_dir_all(path.join("obstacle"))
            .await
            .expect("obstacle");
        write_publication_record(&path, &record)
            .await
            .expect_err("the rename cannot succeed");
        let mut partial = path.as_os_str().to_owned();
        partial.push(".partial");
        assert!(
            !std::path::Path::new(&partial).exists(),
            "the partial record was left behind"
        );

        fs::remove_dir_all(&path).await.expect("clear the obstacle");
        write_publication_record(&path, &record)
            .await
            .expect("a retry succeeds");
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn startup_publication_journal_removes_an_uncommitted_payload() {
        let directory = tempdir().expect("temporary directory");
        let metadata = Arc::new(
            RedbMetadataRepository::open(directory.path().join("metadata.redb"))
                .await
                .expect("metadata repository"),
        );
        let bucket = Bucket {
            id: BucketId::new(),
            organization_id: OrganizationId::new(),
            name: BucketName::new("journal-bucket").expect("bucket"),
            created_at: Timestamp::now(),
            versioning: VersioningState::Disabled,
            quota: BucketQuota::default(),
            storage_class: None,
            durability_policy: None,
            object_lock: None,
            cors: None,
        };
        metadata
            .create_bucket(&bucket)
            .await
            .expect("create bucket");
        let repository: Arc<dyn MetadataRepository> = metadata;
        let store = LocalFilesystemStore::open(
            directory.path(),
            directory.path().join("tmp"),
            Arc::clone(&repository),
        )
        .await
        .expect("store");
        let object_id = ObjectId::new();
        let payload = store.layout.payload_path(object_id);
        fs::create_dir_all(payload.parent().expect("payload parent"))
            .await
            .expect("payload parent directory");
        fs::write(&payload, b"unpublished")
            .await
            .expect("unpublished payload");
        let publication = store.layout.publication_path(object_id);
        write_publication_record(
            &publication,
            &PublicationRecord {
                object_id,
                bucket_id: Some(bucket.id),
                key: Some(ObjectKey::new("never-visible").expect("key")),
            },
        )
        .await
        .expect("publication record");
        drop(store);

        LocalFilesystemStore::open(directory.path(), directory.path().join("tmp"), repository)
            .await
            .expect("recover store");
        assert!(!payload.exists());
        assert!(!publication.exists());
    }

    /// A store over a fresh catalog with one bucket, for the recovery tests.
    async fn recovery_fixture(
        directory: &std::path::Path,
    ) -> (LocalFilesystemStore, Arc<dyn MetadataRepository>) {
        let metadata = Arc::new(
            RedbMetadataRepository::open(directory.join("metadata.redb"))
                .await
                .expect("metadata repository"),
        );
        let repository: Arc<dyn MetadataRepository> = metadata;
        let store =
            LocalFilesystemStore::open(directory, directory.join("tmp"), Arc::clone(&repository))
                .await
                .expect("store");
        (store, repository)
    }

    /// A crash between creating a publication record and writing it used to
    /// leave an empty record that stopped every later start-up. The
    /// payload it guards is only moved into place after the record is complete,
    /// so recovery by the record's file name is exact, and start-up proceeds.
    #[tokio::test]
    async fn a_torn_publication_record_is_recovered_by_its_file_name() {
        for torn in [&b""[..], &b"{\"object_id\":"[..], &b"\x00\x00\x00"[..]] {
            let directory = tempdir().expect("temporary directory");
            let (store, repository) = recovery_fixture(directory.path()).await;
            let object_id = ObjectId::new();
            let payload = store.layout.payload_path(object_id);
            fs::create_dir_all(payload.parent().expect("payload parent"))
                .await
                .expect("payload parent directory");
            fs::write(&payload, b"never committed")
                .await
                .expect("orphan payload");
            let publication = store.layout.publication_path(object_id);
            fs::write(&publication, torn).await.expect("torn record");
            drop(store);

            LocalFilesystemStore::open(directory.path(), directory.path().join("tmp"), repository)
                .await
                .expect("a torn publication record must not prevent start-up");
            assert!(!publication.exists(), "the torn record is removed");
            assert!(
                !payload.exists(),
                "the uncommitted payload it named is removed"
            );
        }
    }

    /// The record is written under a partial name and renamed into place, so a
    /// crash mid-write leaves only the partial file, which start-up discards.
    #[tokio::test]
    async fn an_interrupted_record_write_leaves_only_residue_that_start_up_discards() {
        let directory = tempdir().expect("temporary directory");
        let (store, repository) = recovery_fixture(directory.path()).await;
        let object_id = ObjectId::new();
        let mut partial = store.layout.publication_path(object_id).into_os_string();
        partial.push(".partial");
        let partial = std::path::PathBuf::from(partial);
        fs::write(&partial, b"{\"obj")
            .await
            .expect("partial record");
        drop(store);

        LocalFilesystemStore::open(directory.path(), directory.path().join("tmp"), repository)
            .await
            .expect("start-up");
        assert!(!partial.exists());
    }

    /// Writing a record leaves no partial file behind, and the record decodes.
    #[tokio::test]
    async fn a_written_publication_record_is_complete_under_its_final_name() {
        let directory = tempdir().expect("temporary directory");
        std::fs::create_dir_all(directory.path().join("tmp")).expect("tmp");
        let object_id = ObjectId::new();
        let path = directory
            .path()
            .join("tmp")
            .join(format!("{}.publish", object_id.as_uuid().simple()));
        write_publication_record(
            &path,
            &PublicationRecord {
                object_id,
                bucket_id: None,
                key: None,
            },
        )
        .await
        .expect("write");
        let names: Vec<_> = std::fs::read_dir(directory.path().join("tmp"))
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf-8")
            })
            .collect();
        assert_eq!(
            names,
            vec![format!("{}.publish", object_id.as_uuid().simple())]
        );
        let decoded: PublicationRecord =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("decodes");
        assert_eq!(decoded.object_id, object_id);
    }

    #[tokio::test]
    async fn inspection_and_explicit_repair_handle_only_owned_orphan_payloads() {
        let directory = tempdir().expect("temporary directory");
        let metadata = Arc::new(
            RedbMetadataRepository::open(directory.path().join("catalog.redb"))
                .await
                .expect("metadata"),
        );
        let metadata_dependency: Arc<dyn MetadataRepository> = metadata;
        let store = LocalFilesystemStore::open(
            directory.path().join("data"),
            directory.path().join("tmp"),
            metadata_dependency,
        )
        .await
        .expect("store");
        let orphan = ObjectId::new();
        let path = store.layout.payload_path(orphan);
        fs::create_dir_all(path.parent().expect("payload parent"))
            .await
            .expect("payload directory");
        fs::write(&path, b"orphan").await.expect("orphan payload");

        let inspection = store.inspect(100).await.expect("inspection");
        assert_eq!(inspection.data_without_metadata, 1);
        assert_eq!(inspection.orphan_payload_samples, vec![orphan]);

        let dry_run = store
            .repair(StorageRepairRequest {
                maximum_entries: 100,
                dry_run: true,
            })
            .await
            .expect("dry run");
        assert_eq!(dry_run.removed_orphan_payloads, 0);
        assert!(fs::try_exists(&path).await.expect("exists"));

        let repaired = store
            .repair(StorageRepairRequest {
                maximum_entries: 100,
                dry_run: false,
            })
            .await
            .expect("repair");
        assert_eq!(repaired.removed_orphan_payloads, 1);
        assert!(!fs::try_exists(path).await.expect("removed"));
    }
}

#[cfg(test)]
mod consistency_tests {
    use futures_util::TryStreamExt;
    use record_store_core::{
        Bucket, Checksum, MultipartUpload, MultipartUploadState, ObjectId, ObjectKey,
        PayloadFormat, Timestamp, UploadId, WriteOrigin,
    };
    use sha2::{Digest, Sha256};
    use tokio::task::JoinHandle;

    use crate::publish::PublicationStep;
    use crate::test_support::{metadata_of, part_request, payloads, put, records, store};
    use crate::{
        CompleteMultipartRequest, LocalFilesystemStore, ObjectStore, PutObjectRequest,
        ReadReplicaRequest, ReplicaStore, StorageError, StorageRepairRequest, StorageRepairResult,
        WriteReplicaRequest, upload_stream,
    };

    fn commitment(body: &[u8]) -> (u64, Checksum) {
        let digest: [u8; 32] = Sha256::digest(body).into();
        (body.len() as u64, Checksum::sha256(digest))
    }

    fn stream(body: &[u8]) -> crate::UploadStream {
        let owned = bytes::Bytes::copy_from_slice(body);
        upload_stream(futures_util::stream::once(async move { Ok(owned) }))
    }

    /// Inspection is what an operator runs to find storage the catalog no longer
    /// references. On a consistent store it must report nothing, or every run
    /// would propose deleting live data.
    #[tokio::test]
    async fn inspection_of_a_consistent_store_finds_nothing() {
        let (_directory, store, bucket) = store().await;
        put(&store, &bucket, "a.txt", b"hello").await;

        let report = store.inspect(100).await.expect("inspect");
        assert_eq!(report.data_without_metadata, 0, "{report:?}");
        assert_eq!(report.metadata_without_data, 0, "{report:?}");
        assert!(report.orphan_payload_samples.is_empty(), "{report:?}");
        assert!(report.data_payloads_scanned >= 1, "{report:?}");
    }

    async fn repair(store: &LocalFilesystemStore, dry_run: bool) -> StorageRepairResult {
        store
            .repair(StorageRepairRequest {
                maximum_entries: 100,
                dry_run,
            })
            .await
            .expect("repair")
    }

    /// Puts a file in place that nothing tracks, as releases before the recovery
    /// records could leave behind.
    fn abandon_file(store: &LocalFilesystemStore) -> ObjectId {
        let object_id = ObjectId::new();
        let path = store.layout.payload_path(object_id);
        std::fs::create_dir_all(path.parent().expect("shard")).expect("create shard");
        std::fs::write(path, b"abandoned").expect("write file");
        object_id
    }

    const BODY: &[u8] = b"acknowledged bytes";

    /// The requests that put a file in place before the catalog knows about it.
    #[derive(Debug, Clone, Copy)]
    enum Upload {
        Object,
        Part,
        Completion,
    }

    /// What a finished upload says it has stored.
    struct Stored {
        object_id: ObjectId,
        size: u64,
        checksum: Checksum,
    }

    impl Upload {
        /// Starts the upload in a task of its own and holds it at `step`.
        async fn start_until(
            self,
            step: PublicationStep,
            store: &LocalFilesystemStore,
            bucket: &Bucket,
        ) -> (
            JoinHandle<Result<Stored, StorageError>>,
            crate::test_support::Pause,
        ) {
            let upload = MultipartUpload {
                id: UploadId::new(),
                bucket_id: bucket.id,
                key: ObjectKey::new("big.bin").expect("key"),
                content_type: None,
                custom_metadata: Default::default(),
                object_lock: None,
                initiated_at: Timestamp::now(),
                state: MultipartUploadState::Active,
            };
            if !matches!(self, Self::Object) {
                metadata_of(store)
                    .create_multipart_upload(&upload)
                    .await
                    .expect("create upload");
            }
            let mut parts = Vec::new();
            if matches!(self, Self::Completion) {
                let (first, second) = BODY.split_at(7);
                for (number, body) in [(1, first), (2, second)] {
                    let request = part_request(upload.id, number, body);
                    parts.push(store.put_multipart_part(request).await.expect("part"));
                }
            }

            let pause = store.publication_faults.pause(step);
            let bucket_id = bucket.id;
            let store = store.clone();
            let running = tokio::spawn(async move {
                let metadata = match self {
                    Self::Part => {
                        let part = store
                            .put_multipart_part(part_request(upload.id, 1, BODY))
                            .await?;
                        return Ok(Stored {
                            object_id: part.object_id,
                            size: part.size,
                            checksum: part.checksum,
                        });
                    }
                    Self::Object => {
                        let request = PutObjectRequest {
                            bucket_id,
                            key: upload.key,
                            content_type: None,
                            custom_metadata: Default::default(),
                            expected_checksum: None,
                            object_lock: None,
                            origin: WriteOrigin::Direct,
                            body: stream(BODY),
                        };
                        store.put(request).await?.metadata
                    }
                    Self::Completion => {
                        let request = CompleteMultipartRequest { upload, parts };
                        store.complete_multipart(request).await?.metadata
                    }
                };
                Ok(Stored {
                    object_id: metadata.id,
                    size: metadata.size,
                    checksum: metadata.checksum,
                })
            });
            pause.reached().await;
            (running, pause)
        }
    }

    async fn read(store: &LocalFilesystemStore, stored: Stored) -> Vec<u8> {
        store
            .read_replica(ReadReplicaRequest {
                object_id: stored.object_id,
                size: stored.size,
                payload_format: PayloadFormat::Plaintext,
                range: None,
                expected_checksum: Some(stored.checksum),
            })
            .await
            .expect("open what was acknowledged")
            .body
            .try_fold(Vec::new(), |mut buffer, chunk| async move {
                buffer.extend_from_slice(&chunk);
                Ok(buffer)
            })
            .await
            .expect("read what was acknowledged")
    }

    /// The reported data loss: repair took the file of an upload that had not
    /// committed yet for an abandoned one, and the upload then succeeded without
    /// its bytes.
    #[tokio::test]
    async fn repair_skips_the_file_of_an_upload_that_is_still_running() {
        for upload in [Upload::Object, Upload::Part, Upload::Completion] {
            for step in [
                PublicationStep::PayloadRenamed,
                PublicationStep::DirectorySynchronized,
                PublicationStep::MetadataCommitted,
            ] {
                let case = format!("{upload:?} at {step:?}");
                let (directory, store, bucket) = store().await;
                let (running, pause) = upload.start_until(step, &store, &bucket).await;
                let abandoned = abandon_file(&store);

                let before = payloads(directory.path());
                let preview = repair(&store, true).await;
                assert_eq!(payloads(directory.path()), before, "{case}: dry run");
                let repaired = repair(&store, false).await;
                assert_eq!(repaired.inspection, preview.inspection, "{case}");
                assert_eq!(repaired.inspection.unsettled_payloads, 1, "{case}");
                assert!(!payloads(directory.path()).contains(&abandoned), "{case}");

                pause.release();
                let stored = running.await.expect("task").expect("upload");
                assert_eq!(read(&store, stored).await, BODY, "{case}");
                let after = store.inspect(100).await.expect("inspect");
                assert_eq!(after.unsettled_payloads, 0, "{case}");
                assert_eq!(after.data_without_metadata, 0, "{case}");
                assert_eq!(after.metadata_without_data, 0, "{case}");
            }
        }
    }

    /// Repair asks two questions about a file, and an upload can commit between
    /// them. Asked in the wrong order, both answers would say that the file is
    /// abandoned.
    #[tokio::test]
    async fn an_upload_that_commits_while_repair_looks_at_its_file_keeps_it() {
        // A completion goes through the same code, but its parts are in place as
        // well and repair might look at one of those first.
        for upload in [Upload::Object, Upload::Part] {
            let (directory, store, bucket) = store().await;
            let (running, pause) = upload
                .start_until(PublicationStep::DirectorySynchronized, &store, &bucket)
                .await;
            let lookup = store
                .publication_faults
                .pause(PublicationStep::RecordLookedUp);
            let repairing = tokio::spawn({
                let store = store.clone();
                async move { repair(&store, false).await }
            });
            lookup.reached().await;
            pause.release();
            let stored = running.await.expect("task").expect("upload");
            assert_eq!(records(directory.path()), 0, "{upload:?}: settled");
            lookup.release();

            let repaired = repairing.await.expect("task");
            assert_eq!(repaired.removed_orphan_payloads, 0, "{upload:?}");
            assert_eq!(read(&store, stored).await, BODY, "{upload:?}");
        }
    }

    /// A file whose upload was cut off may belong to a commit nobody waited for.
    /// Repair leaves it to the next start, which asks the catalog.
    #[tokio::test]
    async fn an_interrupted_upload_is_left_to_the_next_start() {
        let (directory, store, bucket) = store().await;
        let (running, _pause) = Upload::Object
            .start_until(PublicationStep::DirectorySynchronized, &store, &bucket)
            .await;
        running.abort();
        assert!(running.await.is_err_and(|error| error.is_cancelled()));

        let repaired = repair(&store, false).await;
        assert_eq!(repaired.removed_orphan_payloads, 0);
        assert_eq!(repaired.inspection.unsettled_payloads, 1);
        assert_eq!(payloads(directory.path()).len(), 1);

        let metadata = metadata_of(&store);
        drop(store);
        LocalFilesystemStore::open(directory.path(), directory.path().join("tmp"), metadata)
            .await
            .expect("restart");
        assert!(payloads(directory.path()).is_empty());
        assert_eq!(records(directory.path()), 0);
    }

    /// A replica is in place before the cluster has committed where it belongs,
    /// so until then it is not an orphan either.
    #[tokio::test]
    async fn a_replica_that_is_not_settled_is_not_reported_as_an_orphan() {
        let (_directory, store, _bucket) = store().await;
        let object_id = ObjectId::new();
        let body = b"orphaned bytes";
        let (size, checksum) = commitment(body);

        store
            .write_replica(WriteReplicaRequest::known(
                "op-1",
                object_id,
                size,
                checksum,
                stream(body),
            ))
            .await
            .expect("write replica");

        let repaired = repair(&store, false).await;
        assert_eq!(repaired.inspection.unsettled_payloads, 1);
        assert_eq!(repaired.inspection.data_without_metadata, 0);
        assert_eq!(repaired.removed_orphan_payloads, 0);
        assert!(store.stat_replica(object_id).await.expect("stat").is_some());
    }

    /// Repair must never touch a payload the catalog still references, which is
    /// the difference between reclaiming space and destroying data.
    #[tokio::test]
    async fn repair_never_removes_a_referenced_payload() {
        let (_directory, store, bucket) = store().await;
        let committed = put(&store, &bucket, "a.txt", b"live bytes").await;

        store
            .repair(StorageRepairRequest {
                maximum_entries: 100,
                dry_run: false,
            })
            .await
            .expect("repair");

        let read = store
            .read_replica(ReadReplicaRequest {
                object_id: committed.metadata.id,
                size: committed.metadata.size,
                payload_format: committed.metadata.payload_format,
                range: None,
                expected_checksum: Some(committed.metadata.checksum),
            })
            .await;
        assert!(read.is_ok(), "a referenced payload must survive repair");
    }

    /// A replica is only published once its bytes match what the writer
    /// promised, so a mismatched commitment must leave nothing behind.
    #[tokio::test]
    async fn a_replica_whose_bytes_break_the_promise_is_not_published() {
        let (_directory, store, _bucket) = store().await;
        let object_id = ObjectId::new();
        let (size, _) = commitment(b"actual bytes");

        let result = store
            .write_replica(WriteReplicaRequest::known(
                "op-1",
                object_id,
                size,
                Checksum::sha256([0_u8; 32]),
                stream(b"actual bytes"),
            ))
            .await;
        assert!(result.is_err(), "a broken promise must not publish");

        assert!(
            store.stat_replica(object_id).await.expect("stat").is_none(),
            "nothing may remain on disk"
        );
    }

    /// A replica that is written, read back, verified, and deleted is the whole
    /// peer-facing contract; each step has to agree about what is stored.
    #[tokio::test]
    async fn a_replica_round_trips_and_can_be_verified_then_deleted() {
        let (_directory, store, _bucket) = store().await;
        let object_id = ObjectId::new();
        let body = b"replicated bytes";
        let (size, checksum) = commitment(body);

        let written = store
            .write_replica(WriteReplicaRequest::known(
                "op-1",
                object_id,
                size,
                checksum.clone(),
                stream(body),
            ))
            .await
            .expect("write replica");
        assert_eq!(written.size, size);

        let stat = store
            .stat_replica(object_id)
            .await
            .expect("stat")
            .expect("present");
        assert!(stat.physical_bytes >= size, "{stat:?}");

        let verified = store
            .verify_replica(
                object_id,
                size,
                record_store_core::PayloadFormat::Plaintext,
                checksum,
            )
            .await
            .expect("verify");
        assert!(verified.present && verified.matches, "{verified:?}");

        let payloads = store
            .list_local_payloads(None, 10)
            .await
            .expect("list payloads");
        assert!(payloads.contains(&object_id), "{payloads:?}");

        store
            .delete_replica(object_id)
            .await
            .expect("delete replica");
        assert!(store.stat_replica(object_id).await.expect("stat").is_none());
    }

    /// Reading a replica that is not held must report absence rather than
    /// failing in a way a caller would read as a transport error.
    #[tokio::test]
    async fn reading_a_replica_this_node_does_not_hold_reports_absence() {
        let (_directory, store, _bucket) = store().await;
        let object_id = ObjectId::new();
        assert!(store.stat_replica(object_id).await.expect("stat").is_none());
        assert!(
            store
                .read_replica(ReadReplicaRequest {
                    object_id,
                    size: 10,
                    payload_format: record_store_core::PayloadFormat::Plaintext,
                    range: None,
                    expected_checksum: None,
                })
                .await
                .is_err()
        );
    }

    /// Local capacity is what a heartbeat reports, so it has to describe the
    /// real filesystem rather than a placeholder.
    #[tokio::test]
    async fn local_capacity_describes_the_real_filesystem() {
        let (_directory, store, _bucket) = store().await;
        let capacity = store.local_capacity().await.expect("capacity");
        assert!(capacity.capacity_bytes > 0, "{capacity:?}");
        assert!(
            capacity.available_bytes <= capacity.capacity_bytes,
            "{capacity:?}"
        );
    }
}
