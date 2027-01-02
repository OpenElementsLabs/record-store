//! Moving a staged payload into place without ever losing track of it.
//!
//! A payload reaches its final location before the catalog knows about it. From
//! the rename until the metadata outcome, nothing but the recovery record beside
//! the staging files says that the file may belong to nobody. Objects and
//! multipart parts are published here so that both follow the same rule: the
//! record is durable before the payload moves, and it goes only once the payload
//! is either committed or removed.
//!
//! That rule is also what lets repair delete files while uploads are running. See
//! [`LocalFilesystemStore::payload_state`].

use std::{io, path::PathBuf};

use record_store_core::ObjectId;
use record_store_metadata::MetadataError;
use tokio::fs;
use tracing::warn;

use crate::layout::PublicationRecord;
use crate::maintenance::{
    TemporaryFileGuard, cleanup_file, filesystem, sync_directory, write_publication_record,
};
use crate::*;

/// The points of a publication at which it can be interrupted.
///
/// Each names a different state on disk, and recovery has to be right in all of
/// them. Tests stop or fail a publication here; a shipped build does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PublicationStep {
    /// The recovery record is durable and the payload has not moved.
    RecordWritten,
    /// The payload is in its final location and its directory is not synced.
    PayloadRenamed,
    /// The payload is durable and the metadata has not been submitted.
    DirectorySynchronized,
    /// The metadata is committed and the recovery record is still there.
    MetadataCommitted,
    /// An uncommitted payload is about to be removed.
    PayloadRemoval,
    /// Someone else has looked for the recovery record of a payload and has not
    /// asked the catalog about it yet.
    RecordLookedUp,
}

/// What a file in its final location is known to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadState {
    /// Its upload is still running or was interrupted, so it may yet turn out to
    /// belong to a committed object.
    Unsettled,
    /// The catalog refers to it.
    Referenced,
    /// Nothing refers to it, and nothing ever will.
    Orphaned,
}

/// A payload in its final location whose metadata outcome is still open.
///
/// Dropping it leaves the payload and its recovery record in place. That is the
/// right answer to a cancelled request: the metadata command may already have
/// been submitted and commit without anyone waiting for it, so only recovery,
/// which asks the catalog, can tell whether the payload is wanted.
#[must_use = "a published payload is committed or discarded"]
pub(crate) struct PublishedPayload {
    payload: PathBuf,
    record: PathBuf,
}

impl LocalFilesystemStore {
    /// Moves a staged and synchronized payload into its final location.
    ///
    /// On failure nothing is left untracked: either the files are gone, or the
    /// recovery record remains for start-up to act on.
    pub(crate) async fn publish_payload(
        &self,
        mut staged: TemporaryFileGuard,
        record: PublicationRecord,
    ) -> Result<PublishedPayload, StorageError> {
        let published = PublishedPayload {
            payload: self.layout.payload_path(record.object_id),
            record: self.layout.publication_path(record.object_id),
        };
        let shard = published
            .payload
            .parent()
            .ok_or_else(|| {
                filesystem(
                    "resolve payload parent",
                    io::Error::other("payload path has no parent"),
                )
            })?
            .to_path_buf();

        let moved = async {
            write_publication_record(&published.record, &record).await?;
            self.publication_step(PublicationStep::RecordWritten)
                .await?;
            fs::create_dir_all(&shard)
                .await
                .map_err(|source| filesystem("create payload shard", source))?;
            // A cancelled request does not stop a rename that has started, so
            // from here on the record must outlive this call.
            fs::rename(staged.path(), &published.payload)
                .await
                .map_err(|source| filesystem("publish payload", source))
        }
        .await;
        if let Err(error) = moved {
            self.withdraw_record(&published).await;
            return Err(error);
        }
        staged.disarm();

        let durable = async {
            self.publication_step(PublicationStep::PayloadRenamed)
                .await?;
            sync_directory(shard).await?;
            self.publication_step(PublicationStep::DirectorySynchronized)
                .await
        }
        .await;
        if let Err(error) = durable {
            self.discard_payload(published).await;
            return Err(error);
        }
        Ok(published)
    }

    /// Tells what a payload is that was just seen in its final location.
    ///
    /// The order of the two questions is what makes [`PayloadState::Orphaned`]
    /// final while uploads are running. A payload has a record from before it is
    /// moved into place until its outcome is settled, so one without a record was
    /// settled before the catalog is asked, and its object id is never published
    /// again. Asked the other way round, an upload could commit and drop its
    /// record between the two answers, and a live object would look abandoned.
    pub(crate) async fn payload_state(
        &self,
        object_id: ObjectId,
    ) -> Result<PayloadState, StorageError> {
        let unsettled = fs::try_exists(self.layout.publication_path(object_id))
            .await
            .map_err(|source| filesystem("look up publication record", source))?;
        self.publication_step(PublicationStep::RecordLookedUp)
            .await?;
        if unsettled {
            return Ok(PayloadState::Unsettled);
        }
        if self.metadata.payload_referenced(object_id).await? {
            Ok(PayloadState::Referenced)
        } else {
            Ok(PayloadState::Orphaned)
        }
    }

    /// Settles a payload whose metadata is committed.
    pub(crate) async fn confirm_payload(&self, published: PublishedPayload) {
        // The commit stands whatever happens to the record from here.
        let _ = self
            .publication_step(PublicationStep::MetadataCommitted)
            .await;
        if !cleanup_file(&published.record).await {
            warn!(
                record = %published.record.display(),
                "committed payload's publication record remains for startup recovery"
            );
        }
    }

    /// Settles a payload whose metadata was not committed.
    pub(crate) async fn abandon_payload(&self, published: PublishedPayload, error: &MetadataError) {
        if commit_outcome_is_unknown(error) {
            // The payload may be referenced. Removing it on a guess could take
            // the bytes of a committed object, so recovery decides instead.
            warn!(
                record = %published.record.display(),
                %error,
                "metadata outcome is unknown; payload remains for startup recovery"
            );
            return;
        }
        self.discard_payload(published).await;
    }

    /// Removes a payload known to be unreferenced, and then its record.
    ///
    /// The record goes last and only when the payload is gone: a payload that
    /// could not be removed still needs something to say that it is there.
    async fn discard_payload(&self, published: PublishedPayload) {
        if let Err(error) = self.publication_step(PublicationStep::PayloadRemoval).await {
            warn!(%error, "uncommitted payload remains for startup recovery");
            return;
        }
        if cleanup_file(&published.payload).await {
            cleanup_file(&published.record).await;
        }
    }

    /// Removes the record of a payload this call did not move.
    ///
    /// An object id is published once, so no file should be there. If one is, it
    /// is not this call's to remove, and its record has to stay with it.
    async fn withdraw_record(&self, published: &PublishedPayload) {
        if matches!(fs::try_exists(&published.payload).await, Ok(false)) {
            cleanup_file(&published.record).await;
        }
    }

    #[cfg(not(test))]
    async fn publication_step(&self, _step: PublicationStep) -> Result<(), StorageError> {
        Ok(())
    }

    #[cfg(test)]
    async fn publication_step(&self, step: PublicationStep) -> Result<(), StorageError> {
        self.publication_faults.reach(step).await
    }
}

/// Whether a failed metadata command may nevertheless have been committed.
///
/// A refusal is decided inside the transaction that then never commits. A
/// failure of the database or of the task running it says nothing about how far
/// the commit got.
fn commit_outcome_is_unknown(error: &MetadataError) -> bool {
    matches!(
        error,
        MetadataError::Database { .. } | MetadataError::Task(_)
    )
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt;
    use record_store_core::{
        Bucket, MultipartUpload, MultipartUploadState, ObjectId, ObjectKey, PayloadFormat,
        Timestamp, UploadId, UploadedPart, WriteOrigin,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::test_support::{
        PublicationFaults, metadata_of, part_request, payloads, records, store,
    };

    const INTERRUPTIONS: [PublicationStep; 4] = [
        PublicationStep::RecordWritten,
        PublicationStep::PayloadRenamed,
        PublicationStep::DirectorySynchronized,
        PublicationStep::MetadataCommitted,
    ];

    /// A store with an active upload whose first part is stored.
    struct Fixture {
        directory: TempDir,
        store: LocalFilesystemStore,
        bucket: Bucket,
        upload: MultipartUpload,
        first: UploadedPart,
    }

    impl Fixture {
        async fn new() -> Self {
            let (directory, store, bucket) = store().await;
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
            metadata_of(&store)
                .create_multipart_upload(&upload)
                .await
                .expect("create upload");
            let first = store
                .put_multipart_part(part_request(upload.id, 1, b"first part"))
                .await
                .expect("first part");
            Self {
                directory,
                store,
                bucket,
                upload,
                first,
            }
        }

        fn faults(&self) -> PublicationFaults {
            self.store.publication_faults.clone()
        }

        /// Uploads the second part in a task of its own, as a request would.
        fn upload_second(&self) -> tokio::task::JoinHandle<Result<UploadedPart, StorageError>> {
            let store = self.store.clone();
            let request = part_request(self.upload.id, 2, b"second part");
            tokio::spawn(async move { store.put_multipart_part(request).await })
        }

        /// Closes the store and opens it again, which runs start-up recovery.
        async fn restart(self) -> (TempDir, LocalFilesystemStore, MultipartUpload, UploadedPart) {
            let metadata = metadata_of(&self.store);
            drop(self.store);
            let store = LocalFilesystemStore::open(
                self.directory.path(),
                self.directory.path().join("tmp"),
                metadata,
            )
            .await
            .expect("restart");
            (self.directory, store, self.upload, self.first)
        }
    }

    async fn stored_parts(store: &LocalFilesystemStore, upload: UploadId) -> Vec<UploadedPart> {
        metadata_of(store)
            .list_multipart_parts(upload, None, 100)
            .await
            .expect("list parts")
    }

    async fn part_bytes(store: &LocalFilesystemStore, part: &UploadedPart) -> Vec<u8> {
        let (_, body) = store
            .open_payload(
                part.object_id,
                part.size,
                PayloadFormat::Plaintext,
                None,
                Some(part.checksum.clone()),
            )
            .await
            .expect("open part");
        body.try_fold(Vec::new(), |mut buffer, chunk| async move {
            buffer.extend_from_slice(&chunk);
            Ok(buffer)
        })
        .await
        .expect("read part")
    }

    /// A part upload cut off at any point leaves either a committed part that
    /// reads back whole or, after a restart, no file at all.
    #[tokio::test]
    async fn an_interrupted_part_upload_is_settled_by_startup_recovery() {
        for step in INTERRUPTIONS {
            let fixture = Fixture::new().await;
            let pause = fixture.faults().pause(step);
            let upload = fixture.upload_second();
            pause.reached().await;
            assert_eq!(
                records(fixture.directory.path()),
                1,
                "{step:?}: the file is tracked while its outcome is open"
            );
            upload.abort();
            assert!(upload.await.expect_err("aborted").is_cancelled());

            let (directory, store, upload, first) = fixture.restart().await;
            let parts = stored_parts(&store, upload.id).await;
            assert_eq!(parts[0], first, "{step:?}");
            assert_eq!(part_bytes(&store, &parts[0]).await, b"first part");
            if step == PublicationStep::MetadataCommitted {
                assert_eq!(parts.len(), 2, "{step:?}: the commit stands");
                assert_eq!(part_bytes(&store, &parts[1]).await, b"second part");
            } else {
                assert_eq!(parts.len(), 1, "{step:?}: nothing was committed");
            }
            let mut committed: Vec<_> = parts.iter().map(|part| part.object_id).collect();
            committed.sort_unstable();
            assert_eq!(payloads(directory.path()), committed, "{step:?}");
            assert_eq!(records(directory.path()), 0, "{step:?}");
        }
    }

    /// Objects go through the same publication, so the same holds for them.
    #[tokio::test]
    async fn an_interrupted_object_upload_is_settled_by_startup_recovery() {
        for step in INTERRUPTIONS {
            let fixture = Fixture::new().await;
            let bucket_id = fixture.bucket.id;
            let key = ObjectKey::new("object.txt").expect("key");
            let pause = fixture.faults().pause(step);
            let store = fixture.store.clone();
            let request = PutObjectRequest {
                bucket_id,
                key: key.clone(),
                content_type: None,
                custom_metadata: Default::default(),
                expected_checksum: None,
                object_lock: None,
                origin: WriteOrigin::Direct,
                body: upload_stream(futures_util::stream::once(async {
                    Ok(bytes::Bytes::from_static(b"object"))
                })),
            };
            let upload = tokio::spawn(async move { store.put(request).await.map(|_| ()) });
            pause.reached().await;
            upload.abort();
            assert!(upload.await.expect_err("aborted").is_cancelled());

            let (directory, store, _, first) = fixture.restart().await;
            let mut committed = vec![first.object_id];
            let head = store.head(HeadObjectRequest { bucket_id, key }).await;
            if step == PublicationStep::MetadataCommitted {
                committed.push(head.expect("the commit stands").id);
            } else {
                assert!(
                    matches!(head, Err(StorageError::ObjectNotFound)),
                    "{step:?}"
                );
            }
            committed.sort_unstable();
            assert_eq!(payloads(directory.path()), committed, "{step:?}");
            assert_eq!(records(directory.path()), 0, "{step:?}");
        }
    }

    /// The directory sync is where a part used to be left behind: the file was
    /// already in place and the error returned past the cleanup.
    #[tokio::test]
    async fn a_failed_directory_sync_leaves_no_part_behind() {
        let fixture = Fixture::new().await;
        fixture.faults().fail(PublicationStep::PayloadRenamed);
        fixture
            .upload_second()
            .await
            .expect("task")
            .expect_err("the sync failed");
        assert_eq!(
            payloads(fixture.directory.path()),
            [fixture.first.object_id]
        );
        assert_eq!(records(fixture.directory.path()), 0);
    }

    /// An abort that lands while a part is being published wins, and the part's
    /// file goes with it at once instead of waiting for a restart.
    #[tokio::test]
    async fn a_part_refused_by_the_catalog_is_removed_immediately() {
        let fixture = Fixture::new().await;
        let pause = fixture
            .faults()
            .pause(PublicationStep::DirectorySynchronized);
        let upload = fixture.upload_second();
        pause.reached().await;
        metadata_of(&fixture.store)
            .abort_multipart_upload(fixture.upload.id)
            .await
            .expect("abort");
        pause.release();
        assert!(matches!(
            upload.await.expect("task"),
            Err(StorageError::Metadata(
                MetadataError::MultipartUploadNotFound
            ))
        ));
        assert_eq!(
            payloads(fixture.directory.path()),
            [fixture.first.object_id],
            "only the aborted upload's queued part is left for cleanup"
        );
        assert_eq!(records(fixture.directory.path()), 0);
    }

    /// Cleanup that fails leaves the record, and the next start-up finishes the
    /// job from it.
    #[tokio::test]
    async fn a_failed_cleanup_is_retried_by_the_next_recovery() {
        let fixture = Fixture::new().await;
        fixture.faults().fail(PublicationStep::PayloadRenamed);
        fixture.faults().fail(PublicationStep::PayloadRemoval);
        fixture
            .upload_second()
            .await
            .expect("task")
            .expect_err("the sync failed");
        assert_eq!(payloads(fixture.directory.path()).len(), 2);
        assert_eq!(records(fixture.directory.path()), 1, "still tracked");

        let (directory, _store, _, first) = fixture.restart().await;
        assert_eq!(payloads(directory.path()), [first.object_id]);
        assert_eq!(records(directory.path()), 0);
    }

    /// Only a refusal proves that nothing was committed. Removing a payload
    /// after any other failure could take the bytes of a committed object.
    #[tokio::test]
    async fn an_unknown_commit_outcome_keeps_the_payload_for_recovery() {
        let unknown = MetadataError::Database {
            operation: "commit metadata command",
            reason: "injected".into(),
        };
        for (error, kept) in [
            (unknown, true),
            (MetadataError::QuotaExceeded, false),
            (MetadataError::MultipartStateConflict, false),
        ] {
            let fixture = Fixture::new().await;
            let object_id = ObjectId::new();
            let staged = fixture.store.layout.temporary_path(object_id);
            fs::write(&staged, b"payload").await.expect("stage");
            let published = fixture
                .store
                .publish_payload(
                    TemporaryFileGuard::new(staged),
                    PublicationRecord {
                        object_id,
                        bucket_id: None,
                        key: None,
                    },
                )
                .await
                .expect("publish");
            fixture.store.abandon_payload(published, &error).await;
            assert_eq!(
                payloads(fixture.directory.path()).contains(&object_id),
                kept,
                "{error}"
            );
            assert_eq!(
                records(fixture.directory.path()),
                usize::from(kept),
                "{error}"
            );
        }
    }

    /// Failing before the rename must leave a file that is already in the final
    /// location tracked, whoever put it there.
    #[tokio::test]
    async fn a_publication_that_fails_early_keeps_the_record_of_a_file_already_there() {
        let fixture = Fixture::new().await;
        let object_id = fixture.first.object_id;
        let staged = fixture.store.layout.temporary_path(object_id);
        fs::write(&staged, b"retry").await.expect("stage");
        fixture.faults().fail(PublicationStep::RecordWritten);
        let result = fixture
            .store
            .publish_payload(
                TemporaryFileGuard::new(staged),
                PublicationRecord {
                    object_id,
                    bucket_id: None,
                    key: None,
                },
            )
            .await;
        assert!(result.is_err());
        assert_eq!(records(fixture.directory.path()), 1);

        let (directory, store, _, first) = fixture.restart().await;
        assert_eq!(part_bytes(&store, &first).await, b"first part");
        assert_eq!(records(directory.path()), 0);
    }
}
