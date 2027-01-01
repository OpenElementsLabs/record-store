//! Settling multipart uploads: each is completed once or aborted, never both.
//!
//! Two things keep that true. The catalog lets only the attempt that currently
//! claims an upload publish it, and every attempt claims a payload of its own, so
//! no two attempts can ever publish the same file. That holds whoever is asking.
//! [`UploadLocks`] adds the order clients see: a second completion, or an abort,
//! waits for the one in progress and then finds out how it ended.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use md5::Md5;
use record_store_core::{
    BucketId, Checksum, CoreError, DurabilityProfile, ETag, MultipartUpload, ObjectId, ObjectKey,
    ObjectMetadata, PartNumber, PayloadFormat, Timestamp, UploadId, UploadedPart, VersionId,
};
use record_store_metadata::{MetadataError, MetadataRepository};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;

use crate::*;

/// Makes the operations that settle one multipart upload take turns.
#[derive(Clone, Default)]
pub struct UploadLocks(Arc<Mutex<HashMap<UploadId, Weak<tokio::sync::Mutex<()>>>>>);

impl UploadLocks {
    /// Waits for whoever is settling the upload, then holds it until dropped.
    pub async fn acquire(&self, id: UploadId) -> Result<OwnedMutexGuard<()>, StorageError> {
        let lock = {
            let mut locks = self.0.lock().map_err(|_| StorageError::Coordination)?;
            match locks.get(&id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    locks.retain(|_, lock| lock.strong_count() > 0);
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(id, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        Ok(lock.lock_owned().await)
    }
}

/// How a completion request goes on once the catalog has been asked.
pub enum CompletionStart {
    /// The upload was completed before. This is what that completion answered.
    Completed(PutObjectResult),
    /// The upload is claimed and its object has yet to be assembled.
    Claimed(ClaimedCompletion),
}

/// A completion attempt that holds the claim on its upload.
///
/// Only [`claim_completion`] makes one, so the payload identifier in it is always
/// one the catalog has reserved for this attempt alone.
#[non_exhaustive]
pub struct ClaimedCompletion {
    /// The upload being completed.
    pub upload: MultipartUpload,
    /// The parts to assemble, in order.
    pub parts: Vec<UploadedPart>,
    /// The payload this attempt publishes.
    pub object_id: ObjectId,
    /// Digest of the part list, saved with the result.
    pub manifest: Checksum,
    etag: ETag,
}

impl ClaimedCompletion {
    /// Describes the assembled object as a new version.
    #[must_use]
    pub fn object(
        &self,
        size: u64,
        checksum: Checksum,
        payload_format: PayloadFormat,
        durability: DurabilityProfile,
    ) -> ObjectMetadata {
        let now = Timestamp::now();
        ObjectMetadata {
            id: self.object_id,
            bucket_id: self.upload.bucket_id,
            key: self.upload.key.clone(),
            version_id: VersionId::new(),
            size,
            checksum,
            payload_format,
            durability,
            etag: self.etag.clone(),
            content_type: self.upload.content_type.clone(),
            custom_metadata: self.upload.custom_metadata.clone(),
            created_at: now,
            modified_at: now,
        }
    }
}

/// Claims an upload for a new completion attempt, or returns the saved result if
/// the upload has been completed.
///
/// The caller holds the upload's lock. An earlier attempt that still has the
/// claim in the catalog has therefore failed or been cancelled, and loses it.
pub async fn claim_completion(
    metadata: &dyn MetadataRepository,
    request: CompleteMultipartRequest,
) -> Result<CompletionStart, StorageError> {
    let CompleteMultipartRequest { upload, parts } = request;
    if parts.is_empty() {
        return Err(StorageError::InvalidRequest(CoreError::InvalidPartNumber(
            "completion manifest must not be empty".into(),
        )));
    }
    let etag = multipart_etag(&parts)?;
    let manifest = manifest_digest(parts.iter().map(|part| (part.number, &part.etag)));
    let object_id = ObjectId::new();
    let claimed = match metadata.get_multipart_upload(upload.id).await? {
        Some(stored) if stored.bucket_id != upload.bucket_id || stored.key != upload.key => {
            return Err(StorageError::Metadata(
                MetadataError::MultipartUploadNotFound,
            ));
        }
        Some(_) => {
            metadata
                .claim_multipart_completion(upload.id, object_id)
                .await
        }
        None => Err(MetadataError::MultipartUploadNotFound),
    };
    match claimed {
        Ok(upload) => Ok(CompletionStart::Claimed(ClaimedCompletion {
            upload,
            parts,
            object_id,
            manifest,
            etag,
        })),
        Err(MetadataError::MultipartUploadNotFound) => completed_multipart(
            metadata,
            upload.bucket_id,
            &upload.key,
            upload.id,
            &manifest,
        )
        .await
        .map(CompletionStart::Completed),
        Err(error) => Err(StorageError::Metadata(error)),
    }
}

/// Returns what completing an upload answered, to a client that asks again.
///
/// The result is given only for the part list it was completed with. Any other
/// list is [`StorageError::InvalidPart`]: its parts are gone, and the object that
/// exists is not the one the client is describing.
pub async fn completed_multipart(
    metadata: &dyn MetadataRepository,
    bucket_id: BucketId,
    key: &ObjectKey,
    id: UploadId,
    manifest: &Checksum,
) -> Result<PutObjectResult, StorageError> {
    let completion = metadata
        .get_multipart_completion(id)
        .await?
        .filter(|completion| {
            completion.metadata.bucket_id == bucket_id
                && completion.metadata.key == *key
                && !completion.expired_at(Timestamp::now())
        })
        .ok_or(StorageError::Metadata(
            MetadataError::MultipartUploadNotFound,
        ))?;
    if completion.manifest != *manifest {
        return Err(StorageError::InvalidPart);
    }
    Ok(PutObjectResult {
        metadata: completion.metadata,
    })
}

/// Identifies a part list, so that two requests can be told to ask for the same
/// object without keeping up to ten thousand entries around.
pub fn manifest_digest<'a>(parts: impl IntoIterator<Item = (PartNumber, &'a ETag)>) -> Checksum {
    let mut digest = Sha256::new();
    for (number, etag) in parts {
        let etag = etag.as_str().as_bytes();
        digest.update(number.get().to_be_bytes());
        // The length keeps one entry from running into the next.
        digest.update((etag.len() as u64).to_be_bytes());
        digest.update(etag);
    }
    Checksum::sha256(digest.finalize().into())
}

/// Derives the ETag S3 gives an object assembled from parts.
fn multipart_etag(parts: &[UploadedPart]) -> Result<ETag, StorageError> {
    let mut digest = Md5::new();
    for part in parts {
        let part = hex::decode(part.etag.as_str())
            .ok()
            .filter(|digest| digest.len() == 16)
            .ok_or_else(|| {
                StorageError::InvalidRequest(CoreError::InvalidETag(
                    "multipart part ETag is not an MD5 digest".into(),
                ))
            })?;
        digest.update(part);
    }
    Ok(ETag::new(format!(
        "{}-{}",
        hex::encode(digest.finalize()),
        parts.len()
    ))?)
}

#[cfg(test)]
mod tests {
    use futures_util::{TryStreamExt, poll};
    use record_store_core::{MultipartUploadState, SignedDuration, VersioningState};
    use record_store_metadata::{
        ListObjectVersionsRequest, MULTIPART_COMPLETION_RETENTION, RedbMetadataRepository,
    };
    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::publish::PublicationStep;
    use crate::test_support::{Pause, bucket, part_request, payloads, put, records};

    const KEY: &str = "big.bin";

    /// A store with an upload whose two parts are stored.
    struct Fixture {
        directory: TempDir,
        catalog: RedbMetadataRepository,
        store: LocalFilesystemStore,
        bucket: record_store_core::Bucket,
        upload: MultipartUpload,
        parts: Vec<UploadedPart>,
    }

    impl Fixture {
        async fn new(versioning: VersioningState) -> Self {
            let directory = tempfile::tempdir().expect("temporary directory");
            let catalog = RedbMetadataRepository::open(directory.path().join("metadata.redb"))
                .await
                .expect("catalog");
            let mut bucket = bucket("payloads");
            bucket.versioning = versioning;
            catalog.create_bucket(&bucket).await.expect("bucket");
            let store = open(&directory, &catalog).await;
            let upload = MultipartUpload {
                id: UploadId::new(),
                bucket_id: bucket.id,
                key: ObjectKey::new(KEY).expect("key"),
                content_type: None,
                custom_metadata: Default::default(),
                object_lock: None,
                initiated_at: Timestamp::now(),
                state: MultipartUploadState::Active,
            };
            catalog
                .create_multipart_upload(&upload)
                .await
                .expect("create upload");
            let mut parts = Vec::new();
            for (number, body) in [(1, b"first, ".as_slice()), (2, b"second".as_slice())] {
                parts.push(
                    store
                        .put_multipart_part(part_request(upload.id, number, body))
                        .await
                        .expect("put part"),
                );
            }
            Self {
                directory,
                catalog,
                store,
                bucket,
                upload,
                parts,
            }
        }

        fn request(&self) -> CompleteMultipartRequest {
            CompleteMultipartRequest {
                upload: self.upload.clone(),
                parts: self.parts.clone(),
            }
        }

        /// Completes the upload in a task of its own, as a request would.
        fn complete(&self) -> JoinHandle<Result<PutObjectResult, StorageError>> {
            let store = self.store.clone();
            let request = self.request();
            tokio::spawn(async move { store.complete_multipart(request).await })
        }

        /// Starts a completion and holds it at `step`.
        async fn complete_until(
            &self,
            step: PublicationStep,
        ) -> (JoinHandle<Result<PutObjectResult, StorageError>>, Pause) {
            let pause = self.store.publication_faults.pause(step);
            let completion = self.complete();
            pause.reached().await;
            (completion, pause)
        }

        /// Closes the store and opens it again, which runs start-up recovery.
        async fn restart(mut self) -> Self {
            self.store = open(&self.directory, &self.catalog).await;
            self
        }

        fn payloads(&self) -> Vec<ObjectId> {
            payloads(self.directory.path())
        }

        async fn read(&self, version_id: VersionId) -> Vec<u8> {
            self.store
                .get_version(GetObjectVersionRequest {
                    bucket_id: self.bucket.id,
                    key: self.upload.key.clone(),
                    version_id,
                    range: None,
                })
                .await
                .expect("open version")
                .body
                .try_fold(Vec::new(), |mut buffer, chunk| async move {
                    buffer.extend_from_slice(&chunk);
                    Ok(buffer)
                })
                .await
                .expect("read version")
        }

        async fn current(&self) -> ObjectMetadata {
            self.store
                .head(HeadObjectRequest {
                    bucket_id: self.bucket.id,
                    key: self.upload.key.clone(),
                })
                .await
                .expect("current version")
        }

        async fn versions(&self) -> Vec<VersionId> {
            self.catalog
                .list_object_versions(ListObjectVersionsRequest {
                    bucket_id: self.bucket.id,
                    prefix: String::new(),
                    key_marker: None,
                    version_id_marker: None,
                    limit: 100,
                })
                .await
                .expect("list versions")
                .versions
                .iter()
                .map(|version| version.record.version_id())
                .collect()
        }

        /// The upload ended in exactly one readable object and nothing else.
        async fn assert_completed_once(&self, result: &PutObjectResult) {
            assert_eq!(self.current().await, result.metadata);
            assert_eq!(self.versions().await, [result.metadata.version_id]);
            assert_eq!(
                self.read(result.metadata.version_id).await,
                b"first, second"
            );
            assert_eq!(
                self.catalog
                    .get_multipart_upload(self.upload.id)
                    .await
                    .expect("read upload"),
                None
            );
            assert!(
                self.catalog
                    .pending_cleanup(10)
                    .await
                    .expect("read cleanup")
                    .is_empty(),
                "no file is left to remove, least of all the object's"
            );
            assert_eq!(self.payloads(), [result.metadata.id]);
        }
    }

    async fn open(directory: &TempDir, catalog: &RedbMetadataRepository) -> LocalFilesystemStore {
        LocalFilesystemStore::open(
            directory.path(),
            directory.path().join("tmp"),
            Arc::new(catalog.clone()),
        )
        .await
        .expect("store")
    }

    fn not_found<T>(result: &Result<T, StorageError>) -> bool {
        matches!(
            result,
            Err(StorageError::Metadata(
                MetadataError::MultipartUploadNotFound
            ))
        )
    }

    /// The reported data loss: both requests published one file, and the second
    /// commit replaced the first version and queued that file for deletion.
    #[tokio::test]
    async fn an_overlapping_completion_waits_and_gets_the_same_result() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let (first, pause) = fixture
            .complete_until(PublicationStep::DirectorySynchronized)
            .await;
        let on_disk = fixture.payloads();
        assert_eq!(on_disk.len(), 3, "two parts and the assembled object");

        let mut second = Box::pin(fixture.store.complete_multipart(fixture.request()));
        assert!(poll!(&mut second).is_pending());
        assert_eq!(fixture.payloads(), on_disk, "it publishes nothing");

        pause.release();
        let first = first.await.expect("task").expect("first completion");
        let second = second.await.expect("second completion");
        assert_eq!(second, first);
        fixture.assert_completed_once(&first).await;
    }

    /// Waiting must not tie a request to the fate of the one it waits for.
    #[tokio::test]
    async fn a_waiting_completion_takes_over_when_the_first_one_fails() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let (first, pause) = fixture.complete_until(PublicationStep::RecordWritten).await;
        let mut second = Box::pin(fixture.store.complete_multipart(fixture.request()));
        assert!(poll!(&mut second).is_pending());

        fixture
            .store
            .publication_faults
            .fail(PublicationStep::PayloadRenamed);
        pause.release();
        first
            .await
            .expect("task")
            .expect_err("the directory sync failed");
        let second = second.await.expect("second completion");
        fixture.assert_completed_once(&second).await;
    }

    /// A client that gives up cancels its request. The retry starts over with a
    /// file of its own, and the abandoned one goes at the next start.
    #[tokio::test]
    async fn a_cancelled_completion_leaves_the_upload_to_the_retry() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let (first, _pause) = fixture
            .complete_until(PublicationStep::DirectorySynchronized)
            .await;
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());

        let retried = fixture.complete().await.expect("task").expect("retry");
        assert_eq!(fixture.payloads().len(), 2, "the retry and the leftover");
        let fixture = fixture.restart().await;
        fixture.assert_completed_once(&retried).await;
        assert_eq!(records(fixture.directory.path()), 0);
    }

    /// A commit that was submitted lands even if its request is cancelled, and
    /// then it is the completion. The retry must not publish a second version.
    #[tokio::test]
    async fn a_commit_that_outlives_its_request_is_what_the_retry_gets() {
        let fixture = Fixture::new(VersioningState::Enabled).await;
        let pause = fixture
            .store
            .publication_faults
            .pause(PublicationStep::DirectorySynchronized);
        let mut first = Box::pin(fixture.store.complete_multipart(fixture.request()));
        tokio::select! {
            () = pause.reached() => {}
            _ = &mut first => panic!("the completion is held"),
        }
        // While this transaction is open, a submitted commit cannot happen.
        let database = fixture.catalog.database();
        let blocked = database.begin_write().expect("hold the catalog");
        pause.release();
        assert!(poll!(&mut first).is_pending(), "submitted, not committed");
        drop(first);
        drop(blocked);

        let retried = fixture.complete().await.expect("task").expect("retry");
        let fixture = fixture.restart().await;
        fixture.assert_completed_once(&retried).await;
    }

    /// The response to a completion is lost, somebody overwrites the key, and
    /// then the client asks again. It is told what happened back then, and
    /// nothing that happened since is undone.
    #[tokio::test]
    async fn a_retry_after_an_overwrite_gets_the_saved_result_and_changes_nothing() {
        for versioning in [VersioningState::Enabled, VersioningState::Disabled] {
            for restarted in [false, true] {
                let case = format!("{versioning:?}, restarted: {restarted}");
                let mut fixture = Fixture::new(versioning).await;
                let (completion, _pause) = fixture
                    .complete_until(PublicationStep::MetadataCommitted)
                    .await;
                completion.abort();
                assert!(completion.await.expect_err("aborted").is_cancelled());
                let completed = fixture.current().await;

                let overwrite = put(&fixture.store, &fixture.bucket, KEY, b"overwrite")
                    .await
                    .metadata;
                if restarted {
                    fixture = fixture.restart().await;
                }
                let versions = fixture.versions().await;
                let on_disk = fixture.payloads();

                let retried = fixture
                    .store
                    .complete_multipart(fixture.request())
                    .await
                    .expect("same parts");
                assert_eq!(retried.metadata, completed, "{case}");

                let mut other_parts = fixture.request();
                other_parts.parts.truncate(1);
                assert!(
                    matches!(
                        fixture.store.complete_multipart(other_parts).await,
                        Err(StorageError::InvalidPart)
                    ),
                    "{case}"
                );

                assert_eq!(fixture.current().await, overwrite, "{case}");
                assert_eq!(fixture.read(overwrite.version_id).await, b"overwrite");
                assert_eq!(fixture.versions().await, versions, "{case}");
                assert_eq!(fixture.payloads(), on_disk, "{case}");
                if versioning == VersioningState::Enabled {
                    assert_eq!(versions, [overwrite.version_id, completed.version_id]);
                    assert_eq!(
                        fixture.read(completed.version_id).await,
                        b"first, second",
                        "{case}"
                    );
                } else {
                    assert_eq!(versions, [overwrite.version_id]);
                }
            }
        }
    }

    /// The completion wins over an abort that arrives while it is running, here
    /// before it has asked the catalog to commit.
    #[tokio::test]
    async fn an_abort_waits_for_a_completion_that_has_not_been_submitted() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let (completion, pause) = fixture
            .complete_until(PublicationStep::DirectorySynchronized)
            .await;
        let mut abort = Box::pin(fixture.store.abort_multipart(fixture.upload.id));
        assert!(poll!(&mut abort).is_pending());

        pause.release();
        let completed = completion.await.expect("task").expect("completion");
        assert!(not_found(&abort.await), "there is no upload left to abort");
        fixture.assert_completed_once(&completed).await;
    }

    /// The same, with the commit already submitted and not yet decided.
    #[tokio::test]
    async fn an_abort_waits_for_a_completion_that_is_being_committed() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let pause = fixture
            .store
            .publication_faults
            .pause(PublicationStep::DirectorySynchronized);
        let mut completion = Box::pin(fixture.store.complete_multipart(fixture.request()));
        tokio::select! {
            () = pause.reached() => {}
            _ = &mut completion => panic!("the completion is held"),
        }
        let database = fixture.catalog.database();
        let blocked = database.begin_write().expect("hold the catalog");
        pause.release();
        assert!(poll!(&mut completion).is_pending(), "submitted");
        let mut abort = Box::pin(fixture.store.abort_multipart(fixture.upload.id));
        assert!(poll!(&mut abort).is_pending());

        drop(blocked);
        let (completed, aborted) = tokio::join!(completion, abort);
        assert!(not_found(&aborted), "there is no upload left to abort");
        fixture
            .assert_completed_once(&completed.expect("completion"))
            .await;
    }

    /// An abort that waited for a completion that then failed still does its job.
    #[tokio::test]
    async fn an_abort_goes_through_when_the_completion_it_waited_for_fails() {
        let fixture = Fixture::new(VersioningState::Disabled).await;
        let (completion, pause) = fixture.complete_until(PublicationStep::RecordWritten).await;
        let mut abort = Box::pin(fixture.store.abort_multipart(fixture.upload.id));
        assert!(poll!(&mut abort).is_pending());

        fixture
            .store
            .publication_faults
            .fail(PublicationStep::PayloadRenamed);
        pause.release();
        completion
            .await
            .expect("task")
            .expect_err("the directory sync failed");
        abort.await.expect("abort");
        assert!(fixture.versions().await.is_empty());
        assert!(not_found(
            &fixture.store.complete_multipart(fixture.request()).await
        ));
        let fixture = fixture.restart().await;
        assert!(fixture.payloads().is_empty(), "parts and object are gone");
    }

    /// A result is kept for a day. After that the upload is simply unknown.
    #[tokio::test]
    async fn an_expired_result_is_no_longer_given_out() {
        for (age, kept) in [
            (
                MULTIPART_COMPLETION_RETENTION - SignedDuration::from_mins(5),
                true,
            ),
            (MULTIPART_COMPLETION_RETENTION, false),
        ] {
            let fixture = Fixture::new(VersioningState::Disabled).await;
            let claim = match claim_completion(&fixture.catalog, fixture.request())
                .await
                .expect("claim")
            {
                CompletionStart::Claimed(claim) => claim,
                CompletionStart::Completed(_) => panic!("nothing was completed"),
            };
            let mut object = claim.object(
                13,
                Checksum::sha256([1; 32]),
                PayloadFormat::Plaintext,
                DurabilityProfile::Single,
            );
            object.created_at = Timestamp::now().checked_sub(age).expect("timestamp");
            fixture
                .catalog
                .complete_multipart_upload(fixture.upload.id, &object, &claim.manifest)
                .await
                .expect("complete");

            let retried = fixture.store.complete_multipart(fixture.request()).await;
            if kept {
                assert_eq!(retried.expect("still kept").metadata, object);
            } else {
                assert!(not_found(&retried));
            }
        }
    }

    /// The digest stands in for the part list, so lists that differ in any way
    /// must not share one.
    #[test]
    fn different_part_lists_have_different_digests() {
        let number = |value| PartNumber::new(value).expect("part number");
        let etag = |byte| ETag::from_md5([byte; 16]);
        let (a, b) = (etag(1), etag(2));
        let lists: [&[(PartNumber, &ETag)]; 6] = [
            &[],
            &[(number(1), &a)],
            &[(number(2), &a)],
            &[(number(1), &b)],
            &[(number(1), &a), (number(2), &b)],
            &[(number(1), &b), (number(2), &a)],
        ];
        let digests: std::collections::BTreeSet<String> = lists
            .iter()
            .map(|list| manifest_digest(list.iter().copied()).to_string())
            .collect();
        assert_eq!(digests.len(), lists.len());
    }
}
