//! Shared fixtures for object-store tests.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};

use record_store_core::{
    Bucket, BucketId, BucketName, BucketQuota, ObjectKey, OrganizationId, Timestamp,
    VersioningState, WriteOrigin,
};
use record_store_metadata::{MetadataRepository, RedbMetadataRepository};
use tempfile::TempDir;
use tokio::sync::Notify;

use crate::maintenance::filesystem;
use crate::publish::PublicationStep;
use crate::{LocalFilesystemStore, ObjectStore, PutObjectRequest, StorageError, upload_stream};

/// Stops or fails a store's next publication at a chosen step.
///
/// Every fault acts once, so a retry or a later write goes through.
#[derive(Clone, Default)]
pub(crate) struct PublicationFaults(Arc<Mutex<HashMap<PublicationStep, Fault>>>);

enum Fault {
    Fail,
    Pause(Pause),
}

/// A publication held at one step until the test lets it go on.
#[derive(Clone, Default)]
pub(crate) struct Pause {
    reached: Arc<Notify>,
    released: Arc<Notify>,
}

impl Pause {
    /// Waits until the publication has arrived at the step.
    pub(crate) async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets the publication continue.
    pub(crate) fn release(&self) {
        self.released.notify_one();
    }
}

impl PublicationFaults {
    /// Makes the next publication to reach `step` fail there.
    pub(crate) fn fail(&self, step: PublicationStep) {
        self.set(step, Fault::Fail);
    }

    /// Holds the next publication to reach `step`.
    pub(crate) fn pause(&self, step: PublicationStep) -> Pause {
        let pause = Pause::default();
        self.set(step, Fault::Pause(pause.clone()));
        pause
    }

    fn set(&self, step: PublicationStep, fault: Fault) {
        self.0.lock().expect("faults").insert(step, fault);
    }

    pub(crate) async fn reach(&self, step: PublicationStep) -> Result<(), StorageError> {
        let fault = self.0.lock().expect("faults").remove(&step);
        match fault {
            None => Ok(()),
            Some(Fault::Fail) => Err(filesystem(
                "injected publication fault",
                io::Error::other(format!("{step:?}")),
            )),
            Some(Fault::Pause(pause)) => {
                pause.reached.notify_one();
                pause.released.notified().await;
                Ok(())
            }
        }
    }
}

/// Opens a plaintext store over a throwaway directory and registers one bucket.
pub(crate) async fn store() -> (TempDir, LocalFilesystemStore, Bucket) {
    open(None).await
}

/// Opens a store, optionally encrypted with the supplied master key.
pub(crate) async fn open(master_key: Option<&[u8]>) -> (TempDir, LocalFilesystemStore, Bucket) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let metadata: Arc<dyn MetadataRepository> = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = bucket("payloads");
    metadata.create_bucket(&bucket).await.expect("bucket");

    let store = match master_key {
        Some(key) => LocalFilesystemStore::open_encrypted(
            directory.path(),
            directory.path().join("tmp"),
            Arc::clone(&metadata),
            key,
        )
        .await
        .expect("encrypted store"),
        None => LocalFilesystemStore::open(
            directory.path(),
            directory.path().join("tmp"),
            Arc::clone(&metadata),
        )
        .await
        .expect("store"),
    };
    (directory, store, bucket)
}

/// Builds a bucket record.
pub(crate) fn bucket(name: &str) -> Bucket {
    Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new(name).expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Disabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    }
}

/// Stores an object and returns the commit result.
pub(crate) async fn put(
    store: &LocalFilesystemStore,
    bucket: &Bucket,
    key: &str,
    body: &[u8],
) -> crate::PutObjectResult {
    let owned = bytes::Bytes::copy_from_slice(body);
    store
        .put(PutObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new(key).expect("key"),
            content_type: None,
            custom_metadata: Default::default(),
            expected_checksum: None,
            object_id: None,
            protocol_etag: None,
            object_lock: None,
            origin: WriteOrigin::Direct,
            body: upload_stream(futures_util::stream::once(async move { Ok(owned) })),
        })
        .await
        .expect("put object")
}

/// Returns the catalog a store was opened over, for tests that need to seed it.
pub(crate) fn metadata_of(store: &LocalFilesystemStore) -> Arc<dyn MetadataRepository> {
    Arc::clone(&store.metadata)
}
