//! Streaming object storage boundary and local filesystem implementation.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::RwLock;

mod device_store;
mod encryption;
mod error;
mod integrity;
mod layout;
mod local_store;
mod maintenance;
mod multipart;
mod object_store;
mod publish;
mod replica;
mod types;

#[cfg(test)]
mod test_support;

pub use device_store::DeviceStore;
pub use encryption::object_key_reference;
pub use error::StorageError;
pub use local_store::LocalFilesystemStore;
pub use multipart::{
    ClaimedCompletion, CompletionStart, UploadLocks, claim_completion, completed_multipart,
    manifest_digest,
};
pub use object_store::ObjectStore;
pub use replica::{
    ReadReplicaRequest, ReplicaCommitment, ReplicaExpectation, ReplicaReadResult, ReplicaStat,
    ReplicaStore, ReplicaVerification, ReplicaWriteResult, WriteReplicaRequest,
};
pub use types::{
    CompleteMultipartRequest, DeleteObjectRequest, DeleteObjectVersionRequest, DownloadStream,
    GetObjectRequest, GetObjectResult, GetObjectVersionRequest, HeadObjectRequest,
    PutMultipartPartRequest, PutObjectRequest, PutObjectResult, StorageInspection,
    StorageRepairRequest, StorageRepairResult, StorageStatus, UploadStream, VerifyObjectRequest,
    upload_stream,
};

pub(crate) type KeyLockRegistry = Arc<Mutex<HashMap<Vec<u8>, Weak<RwLock<()>>>>>;
