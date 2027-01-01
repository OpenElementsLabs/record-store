//! Durable single-node metadata catalog.

use record_store_core::{
    BucketId, Checksum, DeleteMarker, MultipartUpload, ObjectId, ObjectKey, ObjectLockState,
    ObjectMetadata, ObjectVersionRecord, SignedDuration, Timestamp, UploadId, UploadedPart,
    VersionId,
};
use serde::{Deserialize, Serialize};

/// Bounded ordered object-listing input.
#[derive(Debug, Clone)]
pub struct ListObjectsRequest {
    pub bucket_id: BucketId,
    pub prefix: String,
    pub start_after: Option<String>,
    pub limit: usize,
}

/// Bounded ordered current-object page.
#[derive(Debug, Clone)]
pub struct ObjectMetadataPage {
    pub objects: Vec<ObjectMetadata>,
    pub next_key: Option<String>,
}

/// Bounded ordered version-listing input.
#[derive(Debug, Clone)]
pub struct ListObjectVersionsRequest {
    pub bucket_id: BucketId,
    pub prefix: String,
    pub key_marker: Option<String>,
    pub version_id_marker: Option<VersionId>,
    pub limit: usize,
}

/// Version entry with current-state annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedObjectVersion {
    pub record: ObjectVersionRecord,
    pub is_latest: bool,
}

/// Bounded ordered object-version page.
#[derive(Debug, Clone)]
pub struct ObjectVersionPage {
    pub versions: Vec<ListedObjectVersion>,
    pub next_key_marker: Option<String>,
    pub next_version_id_marker: Option<VersionId>,
}

/// Bounded multipart-upload listing input.
#[derive(Debug, Clone)]
pub struct ListMultipartUploadsRequest {
    pub bucket_id: BucketId,
    pub prefix: String,
    /// Resume after this key's uploads, or -- with `upload_id_marker` naming
    /// one of them -- after that upload.
    pub key_marker: Option<String>,
    pub upload_id_marker: Option<UploadId>,
    pub limit: usize,
}

/// Bounded multipart-upload page.
#[derive(Debug, Clone)]
pub struct MultipartUploadPage {
    pub uploads: Vec<MultipartUpload>,
    pub next_upload_id_marker: Option<UploadId>,
}

/// Publication result naming only payloads that became unreachable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectCommitResult {
    pub cleanup: Vec<ObjectMetadata>,
}

/// Result of applying an ordinary delete.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteObjectResult {
    pub delete_marker: Option<DeleteMarker>,
    pub cleanup: Vec<ObjectMetadata>,
    pub previously_visible: bool,
}

/// Result of permanently deleting an explicit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteVersionResult {
    pub removed: ObjectVersionRecord,
    pub cleanup: Option<ObjectMetadata>,
}

/// Multipart state removed after completion or abort.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartCleanupResult {
    pub parts: Vec<UploadedPart>,
}

/// What publishing a completed multipart upload made unreachable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartCommitResult {
    /// Versions the completed object replaced.
    pub replaced: Vec<ObjectMetadata>,
    /// Parts of the upload, which the completed object no longer needs.
    pub parts: Vec<UploadedPart>,
}

/// How long the result of a completed multipart upload can be asked for again.
pub const MULTIPART_COMPLETION_RETENTION: SignedDuration = SignedDuration::from_hours(24);

/// The result of a completed multipart upload, kept so that a retry gets it too.
///
/// It is a record of what was answered and not of what is stored: the version
/// may have been overwritten or deleted since, and it keeps no payload alive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartCompletion {
    /// The upload that was completed.
    pub upload_id: UploadId,
    /// Digest of the part list it was completed with.
    pub manifest: Checksum,
    /// The version the completion published.
    pub metadata: ObjectMetadata,
}

impl MultipartCompletion {
    /// Whether the result is too old to be given out at `now`.
    #[must_use]
    pub fn expired_at(&self, now: Timestamp) -> bool {
        self.metadata
            .created_at
            .checked_add(MULTIPART_COMPLETION_RETENTION)
            .is_some_and(|end| end <= now)
    }
}

/// One version that Object Lock currently holds a record for.
///
/// A record can outlive the retention it describes, so a caller reporting these
/// has to compare the retention against the current time rather than treat the
/// record's presence as meaning the version is still held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedVersion {
    /// Owning bucket.
    pub bucket_id: BucketId,
    /// Logical key.
    pub key: ObjectKey,
    /// The version the lock is on.
    pub version_id: VersionId,
    /// Retention and legal hold as recorded.
    pub state: ObjectLockState,
}

/// Bounded page of locked versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockedVersionPage {
    /// Locked versions in this page.
    pub versions: Vec<LockedVersion>,
    /// Cursor for the next page, when one exists.
    pub next: Option<VersionId>,
}

/// Bounded page of immutable payload identifiers referenced by metadata.
#[derive(Debug, Clone, Default)]
pub struct PayloadReferencePage {
    pub object_ids: Vec<ObjectId>,
    pub next_object_id: Option<ObjectId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BucketUsage {
    pub(crate) current_objects: u64,
    pub(crate) logical_bytes: u64,
    pub(crate) versions: u64,
    pub(crate) version_bytes: u64,
    pub(crate) multipart_bytes: u64,
}

/// Per-bucket accounting maintained transactionally with every commit.
///
/// These counters exist so that listing buckets can report size and object
/// counts in one request instead of one request per bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketUsageSummary {
    /// Currently visible objects.
    pub object_count: u64,
    /// Bytes referenced by currently visible objects.
    pub logical_bytes: u64,
    /// Immutable versions, including current versions.
    pub version_count: u64,
    /// Bytes referenced by every immutable version.
    pub version_bytes: u64,
    /// Bytes held by durable multipart parts.
    pub multipart_bytes: u64,
}

impl From<BucketUsage> for BucketUsageSummary {
    fn from(value: BucketUsage) -> Self {
        Self {
            object_count: value.current_objects,
            logical_bytes: value.logical_bytes,
            version_count: value.versions,
            version_bytes: value.version_bytes,
            multipart_bytes: value.multipart_bytes,
        }
    }
}
