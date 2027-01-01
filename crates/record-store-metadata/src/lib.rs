//! Durable single-node metadata catalog.

mod commands;
mod error;
mod keys;
mod redb_store;
mod repository;
mod schema;
mod snapshot;
mod tx;
mod types;

#[cfg(test)]
mod test_support;

pub use commands::{MetadataCommand, MetadataOutcome, NewDeleteMarker, apply_command_tx};
pub use error::MetadataError;
pub use redb_store::RedbMetadataRepository;
pub use repository::MetadataRepository;
pub use schema::{METADATA_SCHEMA_VERSION, stored_schema_version};
pub use snapshot::{MetadataEntry, export_tx, import_tx};
pub use tx::LockRelease;
pub use types::{
    BucketUsageSummary, DeleteObjectResult, DeleteVersionResult, ListMultipartUploadsRequest,
    ListObjectVersionsRequest, ListObjectsRequest, ListedObjectVersion, LockedVersion,
    LockedVersionPage, MULTIPART_COMPLETION_RETENTION, MultipartCleanupResult,
    MultipartCommitResult, MultipartCompletion, MultipartUploadPage, ObjectCommitResult,
    ObjectMetadataPage, ObjectVersionPage, PayloadReferencePage,
};
