//! The replicated object store.
//!
//! It implements the same [`ObjectStore`] contract as the single-node store, so
//! the S3 adapter, service layer, and management API are unchanged. What differs
//! is the commit protocol: bytes reach several nodes, each verifies what it
//! stored, and only then are object metadata and replica placement committed
//! together through consensus. An object never becomes visible before its
//! durability requirement is met.

use std::sync::Arc;

use futures_util::{StreamExt, TryStreamExt, stream};
use md5::{Digest as _, Md5};
use record_store_cluster::{
    ClusterCommand, ObjectPlacementRequest, PayloadPlacement, Replica, ReplicaState,
    ReplicaTaskKind, ReplicaTaskPriority,
};
use record_store_consensus::ClusterWrite;
use record_store_core::{
    CoreError, DurabilityProfile, ETag, MultipartUploadState, ObjectId, ObjectMetadata,
    ObjectVersionRecord, PayloadFormat, ReplicationProfile, Timestamp, UploadedPart, VersionId,
    WriteOrigin,
};
use record_store_metadata::{
    DeleteObjectResult, MetadataCommand, MetadataError, NewDeleteMarker, ObjectCommitResult,
};
use record_store_storage::{
    CompleteMultipartRequest, DeleteObjectRequest, DeleteObjectVersionRequest, GetObjectRequest,
    GetObjectResult, GetObjectVersionRequest, HeadObjectRequest, ObjectStore,
    PutMultipartPartRequest, PutObjectRequest, PutObjectResult, StorageError, StorageInspection,
    StorageRepairRequest, StorageRepairResult, StorageStatus, UploadStream, VerifyObjectRequest,
    upload_stream,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    context::ClusterContext,
    read::open_replica,
    write::{ReplicationOutcome, WriteSettings, replicate, rollback},
};

/// Node-local tuning for the replicated store.
#[derive(Debug, Clone, Copy)]
pub struct DistributedSettings {
    /// Bounds on one fan-out write.
    pub write: WriteSettings,
    /// Physical representation this node writes for new payloads.
    pub payload_format: PayloadFormat,
}

impl DistributedSettings {
    /// Creates settings for a node with the given at-rest representation.
    #[must_use]
    pub fn new(payload_format: PayloadFormat) -> Self {
        Self {
            write: WriteSettings::default(),
            payload_format,
        }
    }
}

/// A commit attempt that did not return success, and whether that is conclusive.
///
/// `definite` is only set when the command provably never entered the replicated
/// log. Everything else is ambiguous and must be resolved before any payload is
/// released.
struct CommitFailure {
    error: StorageError,
    definite: bool,
}

impl CommitFailure {
    /// Records a failure that provably changed nothing.
    const fn definite(error: StorageError) -> Self {
        Self {
            error,
            definite: true,
        }
    }
}

/// What a failed commit turned out to mean once it was resolved.
enum CommitResolution {
    /// The commit provably did not happen; the payload has been released.
    NotCommitted(StorageError),
    /// The commit did happen even though its response was lost.
    Committed,
    /// The outcome is still unknown; the payload has deliberately been kept.
    Unresolved(StorageError),
}

/// The replicated object store.
pub struct DistributedObjectStore {
    context: Arc<ClusterContext>,
    settings: DistributedSettings,
}

impl DistributedObjectStore {
    /// Creates the store for one node.
    #[must_use]
    pub const fn new(context: Arc<ClusterContext>, settings: DistributedSettings) -> Self {
        Self { context, settings }
    }

    /// Returns the shared cluster context.
    #[must_use]
    pub fn context(&self) -> Arc<ClusterContext> {
        Arc::clone(&self.context)
    }

    /// Streams a payload to its planned replicas and returns what became durable.
    ///
    /// The caller supplies the bucket's storage class rather than its
    /// identifier: reading a bucket is a linearizable metadata read, and every
    /// write path here has already performed one. A bucket that chose no class,
    /// and every bucket created before storage classes existed, resolves to the
    /// default class and therefore to what the cluster was already doing.
    async fn stream_payload(
        &self,
        storage_class: Option<record_store_core::StorageClass>,
        object_id: ObjectId,
        size_hint: Option<u64>,
        body: UploadStream,
    ) -> Result<(ReplicationOutcome, PayloadPlacement), StorageError> {
        let config = self.context.config().await?;
        let topology = self.context.topology().await?;
        let policy = self.context.storage_policy_for_class(storage_class).await?;
        // A policy's replica count is what the class promised; the cluster
        // factor is the fallback when no policy narrows it.
        let replicas = policy
            .as_ref()
            .and_then(|policy| policy.durability.replicas())
            .unwrap_or(config.replication_factor);
        let request = ObjectPlacementRequest::new(
            object_id,
            replicas,
            config.required_acknowledgements().min(replicas).max(1),
            self.context.default_storage_class(),
        )
        .with_policy(policy)
        .with_size_hint(size_hint)
        .with_preferred_node(Some(self.context.node_id));
        let plan = self
            .context
            .placement
            .place(&request, &topology)
            .map_err(|error| StorageError::ClusterUnavailable(error.to_string()))?;
        if !plan.fully_replicated() && !config.allow_degraded_writes {
            return Err(StorageError::DurabilityNotMet {
                required: replicas,
                achieved: u8::try_from(plan.targets.len()).unwrap_or(u8::MAX),
                detail: "the cluster cannot currently place the configured replica count and \
                         degraded writes are disabled"
                    .to_owned(),
            });
        }

        // The operation identity is derived from the payload so a retried
        // transfer is recognized by the destination rather than duplicated.
        let operation_id = format!("put-{}", object_id.as_uuid().simple());
        let outcome = replicate(
            &self.context,
            object_id,
            &operation_id,
            &plan,
            body,
            self.settings.write,
        )
        .await?;

        let required = plan.required_acknowledgements;
        if outcome.acknowledgements() < required {
            rollback(&self.context, object_id, &outcome.durable_devices).await;
            return Err(StorageError::DurabilityNotMet {
                required,
                achieved: outcome.acknowledgements(),
                detail: outcome.detail(),
            });
        }

        let now = Timestamp::now();
        let replicas = outcome
            .durable_devices
            .iter()
            .map(|(node_id, device_id)| {
                Replica::healthy_on(
                    *node_id,
                    *device_id,
                    outcome.size,
                    outcome.checksum.clone(),
                    now,
                )
            })
            .collect();
        let placement = PayloadPlacement::new(
            object_id,
            outcome.size,
            outcome.checksum.clone(),
            config.replication_factor,
            self.context.default_storage_class(),
            replicas,
            now,
        )
        .with_epoch(plan.epoch);
        Ok((outcome, placement))
    }

    /// Commits object metadata and replica placement in one atomic write.
    async fn commit_object(
        &self,
        metadata: &ObjectMetadata,
        object_lock: Option<record_store_core::ObjectLockState>,
        origin: WriteOrigin,
        placement: &PayloadPlacement,
    ) -> Result<ObjectCommitResult, CommitFailure> {
        let write = ClusterWrite::batch([
            ClusterWrite::metadata(MetadataCommand::PutObject {
                metadata: Box::new(metadata.clone()),
                object_lock,
                origin,
            }),
            ClusterWrite::cluster(ClusterCommand::PutPlacement {
                placement: Box::new(placement.clone()),
            }),
        ]);
        let response = self.propose(write).await?;
        let responses = response.into_batch().map_err(|rejection| {
            CommitFailure::definite(StorageError::Metadata(rejection.into_metadata_error()))
        })?;
        let first = responses
            .into_iter()
            .next()
            .ok_or_else(|| CommitFailure::definite(StorageError::InconsistentState))?;
        first
            .into_metadata()
            .and_then(record_store_metadata::MetadataOutcome::into_object_commit)
            .map_err(|error| CommitFailure::definite(StorageError::Metadata(error)))
    }

    /// Proposes a replicated write, classifying failure as definite or ambiguous.
    async fn propose(
        &self,
        write: ClusterWrite,
    ) -> Result<record_store_consensus::ClusterWriteResponse, CommitFailure> {
        let consensus = self.context.consensus.as_ref().ok_or_else(|| {
            CommitFailure::definite(StorageError::ClusterUnavailable(
                "this node has no metadata consensus".to_owned(),
            ))
        })?;
        consensus.write(write).await.map_err(|error| {
            let definite = error.definitely_not_committed();
            let storage = match error {
                record_store_consensus::ConsensusError::Rejected(rejection) => {
                    StorageError::Metadata(rejection.into_metadata_error())
                }
                other => StorageError::ClusterUnavailable(other.to_string()),
            };
            CommitFailure {
                error: storage,
                definite,
            }
        })
    }

    /// Decides what to do with a streamed payload whose commit did not succeed.
    ///
    /// Releasing the bytes is only safe when the commit provably did not happen.
    /// An ambiguous outcome — a forwarded response that was lost, or a leader
    /// change between append and commit — is resolved by reading the placement
    /// back behind a read barrier rather than guessed at.
    ///
    /// The barrier is what makes a negative answer conclusive. Establishing it
    /// forces the current leader to commit an entry of its own term, which
    /// commits or discards every entry that preceded it, so a placement that is
    /// still absent afterwards can never appear later. If the barrier itself
    /// cannot be established the outcome stays unresolved, and the payload is
    /// deliberately kept: the orphan collector reclaims it after its grace
    /// period, whereas deleting it would destroy the only copy of an object that
    /// is visible in committed metadata.
    async fn resolve_failed_commit(
        &self,
        object_id: ObjectId,
        durable_devices: &[(record_store_core::NodeId, record_store_core::DeviceId)],
        failure: CommitFailure,
    ) -> CommitResolution {
        if failure.definite {
            rollback(&self.context, object_id, durable_devices).await;
            return CommitResolution::NotCommitted(failure.error);
        }
        match self.context.placement_committed(object_id).await {
            Ok(true) => {
                warn!(
                    %object_id,
                    error = %failure.error,
                    "the metadata commit landed even though the response was lost; the write is \
                     reported as successful and the payload is kept"
                );
                CommitResolution::Committed
            }
            Ok(false) => {
                rollback(&self.context, object_id, durable_devices).await;
                CommitResolution::NotCommitted(failure.error)
            }
            Err(barrier) => {
                warn!(
                    %object_id,
                    error = %failure.error,
                    %barrier,
                    "the metadata commit outcome could not be resolved; the payload is kept so a \
                     committed object cannot lose its bytes"
                );
                CommitResolution::Unresolved(StorageError::ClusterUnavailable(format!(
                    "the write may or may not have been committed: {}; the outcome could not be \
                     confirmed because {barrier}. Re-read the object before retrying.",
                    failure.error
                )))
            }
        }
    }

    /// Retires payloads that an object commit made unreachable.
    async fn retire_payloads(&self, payloads: &[ObjectMetadata]) {
        for previous in payloads {
            self.retire_payload(previous.id).await;
        }
    }

    async fn retire_payload(&self, object_id: ObjectId) {
        // Deleting placement records the tombstone that stops an offline node
        // from resurrecting the payload when it returns.
        if let Err(error) = self
            .context
            .commit(ClusterWrite::cluster(ClusterCommand::DeletePlacement {
                object_id,
                at: Timestamp::now(),
            }))
            .await
        {
            warn!(%object_id, %error, "could not record a payload tombstone");
        }
    }

    /// Queues repair when a committed object is below its desired replica count.
    async fn queue_replication_gap(&self, placement: &PayloadPlacement) {
        let healthy = u32::try_from(placement.replicas.len()).unwrap_or(0);
        let desired = u32::from(placement.desired_replicas);
        if healthy >= desired {
            return;
        }
        let topology = match self.context.topology().await {
            Ok(topology) => topology,
            Err(error) => {
                warn!(
                    object = %placement.object_id,
                    %error,
                    "could not plan repair for an under-replicated object"
                );
                return;
            }
        };
        let request = ObjectPlacementRequest::new(
            placement.object_id,
            placement.desired_replicas,
            1,
            placement.storage_class.clone(),
        )
        .with_size_hint(Some(placement.size))
        .with_existing_nodes(placement.replicas.iter().map(|replica| replica.node_id));
        let target = match self.context.placement.place(&request, &topology) {
            Ok(plan) => plan.targets.first().map(|target| target.node_id),
            Err(error) => {
                warn!(
                    object = %placement.object_id,
                    %error,
                    "no repair destination is currently eligible"
                );
                None
            }
        };
        let Some(target) = target else {
            // The leader's incremental repair scan will try again after topology
            // or capacity changes. Never enqueue a task that no node can claim:
            // the active-task dedupe key would otherwise prevent a later,
            // executable repair from replacing it.
            return;
        };
        let task = record_store_cluster::ReplicaTask::queued(
            placement.object_id,
            ReplicaTaskKind::Repair,
            ReplicaTaskPriority::classify(ReplicaTaskKind::Repair, healthy, desired),
            placement.size,
            Timestamp::now(),
        )
        .with_target(Some(target));
        if let Err(error) = self
            .context
            .commit(ClusterWrite::cluster(ClusterCommand::EnqueueTask {
                task: Box::new(task),
            }))
            .await
        {
            warn!(
                object = %placement.object_id,
                %error,
                "could not queue repair for an under-replicated object"
            );
        } else {
            info!(
                object = %placement.object_id,
                healthy,
                desired,
                "committed object is under-replicated and queued for repair"
            );
        }
    }

    async fn metadata_for(
        &self,
        bucket_id: record_store_core::BucketId,
        key: &record_store_core::ObjectKey,
    ) -> Result<ObjectMetadata, StorageError> {
        self.context
            .metadata
            .get_object(bucket_id, key)
            .await?
            .ok_or(StorageError::ObjectNotFound)
    }

    async fn open_object(
        &self,
        metadata: ObjectMetadata,
        range: Option<record_store_core::RangeRequest>,
    ) -> Result<GetObjectResult, StorageError> {
        // Resolved against the version being read, never against a size a
        // caller looked up on its own.
        let range = range
            .map(|range| range.resolve(metadata.size))
            .transpose()?;
        let read = open_replica(
            &self.context,
            metadata.id,
            metadata.size,
            &metadata.checksum,
            metadata.payload_format,
            range,
        )
        .await?;
        Ok(GetObjectResult {
            metadata,
            range: read.range,
            body: read.body,
        })
    }
}

#[async_trait::async_trait]
impl ObjectStore for DistributedObjectStore {
    async fn put(&self, request: PutObjectRequest) -> Result<PutObjectResult, StorageError> {
        // The bucket is read once, here, and its class travels with the write.
        let Some(bucket) = self.context.metadata.get_bucket(request.bucket_id).await? else {
            return Err(StorageError::BucketNotFound);
        };
        let object_id = request.object_id.unwrap_or_default();
        let (outcome, placement) = self
            .stream_payload(bucket.storage_class, object_id, None, request.body)
            .await?;

        if let Some(expected) = request.expected_checksum
            && expected != outcome.checksum
        {
            rollback(&self.context, object_id, &outcome.durable_devices).await;
            return Err(StorageError::ChecksumMismatch {
                expected,
                actual: outcome.checksum,
            });
        }

        let now = Timestamp::now();
        let metadata = ObjectMetadata {
            id: object_id,
            bucket_id: request.bucket_id,
            key: request.key,
            version_id: VersionId::new(),
            size: outcome.size,
            checksum: outcome.checksum.clone(),
            payload_format: self.settings.payload_format,
            durability: DurabilityProfile::Replicated(
                ReplicationProfile::new(
                    placement.desired_replicas,
                    placement
                        .desired_replicas
                        .min(placement.replicas.len() as u8),
                )
                .map_err(StorageError::InvalidRequest)?,
            ),
            etag: request.protocol_etag.unwrap_or(outcome.etag),
            content_type: request.content_type,
            custom_metadata: request.custom_metadata,
            created_at: now,
            modified_at: now,
        };
        let commit = match self
            .commit_object(&metadata, request.object_lock, request.origin, &placement)
            .await
        {
            Ok(commit) => commit,
            Err(failure) => {
                // The replicas may only be released once the commit is known not
                // to have happened; otherwise a visible object would lose its
                // only copy of the bytes.
                match self
                    .resolve_failed_commit(object_id, &outcome.durable_devices, failure)
                    .await
                {
                    // The object is committed and visible. Superseded payloads
                    // were not identified because the response was lost, so the
                    // collector retires them instead of this path.
                    CommitResolution::Committed => return Ok(PutObjectResult { metadata }),
                    CommitResolution::NotCommitted(error) | CommitResolution::Unresolved(error) => {
                        return Err(error);
                    }
                }
            }
        };
        self.retire_payloads(&commit.cleanup).await;
        self.queue_replication_gap(&placement).await;
        Ok(PutObjectResult { metadata })
    }

    async fn put_multipart_part(
        &self,
        request: PutMultipartPartRequest,
    ) -> Result<UploadedPart, StorageError> {
        let upload = self
            .context
            .metadata
            .get_multipart_upload(request.upload_id)
            .await?
            .ok_or(StorageError::ObjectNotFound)?;
        if upload.state != MultipartUploadState::Active {
            return Err(StorageError::Metadata(
                MetadataError::MultipartStateConflict,
            ));
        }
        let object_id = ObjectId::new();
        // Parts are replicated exactly like completed objects. That costs
        // temporary space but means an in-progress upload survives the loss of
        // the node that received it, and it keeps one durability story instead
        // of two.
        let storage_class = self.context.storage_class_for(upload.bucket_id).await?;
        let (outcome, placement) = self
            .stream_payload(storage_class, object_id, None, request.body)
            .await?;
        if let Some(expected) = request.expected_checksum
            && expected != outcome.checksum
        {
            rollback(&self.context, object_id, &outcome.durable_devices).await;
            return Err(StorageError::ChecksumMismatch {
                expected,
                actual: outcome.checksum,
            });
        }
        let part = UploadedPart {
            upload_id: request.upload_id,
            number: request.number,
            object_id,
            size: outcome.size,
            checksum: outcome.checksum.clone(),
            payload_format: self.settings.payload_format,
            etag: outcome.etag,
            modified_at: Timestamp::now(),
        };
        let response = match self
            .propose(ClusterWrite::batch([
                ClusterWrite::metadata(MetadataCommand::PutMultipartPart {
                    part: Box::new(part.clone()),
                }),
                ClusterWrite::cluster(ClusterCommand::PutPlacement {
                    placement: Box::new(placement.clone()),
                }),
            ]))
            .await
        {
            Ok(response) => response,
            Err(failure) => {
                match self
                    .resolve_failed_commit(object_id, &outcome.durable_devices, failure)
                    .await
                {
                    // The part is committed and belongs to the upload. The
                    // superseded part, if any, is retired by the collector
                    // because the response that named it was lost.
                    CommitResolution::Committed => return Ok(part),
                    CommitResolution::NotCommitted(error) | CommitResolution::Unresolved(error) => {
                        return Err(error);
                    }
                }
            }
        };
        let responses = match response.into_batch() {
            Ok(responses) => responses,
            Err(rejection) => {
                rollback(&self.context, object_id, &outcome.durable_devices).await;
                return Err(StorageError::Metadata(rejection.into_metadata_error()));
            }
        };
        let replaced = responses
            .into_iter()
            .next()
            .ok_or(StorageError::InconsistentState)?
            .into_metadata()
            .map_err(StorageError::Metadata)?
            .into_replaced_part()
            .map_err(StorageError::Metadata)?;
        if let Some(previous) = replaced {
            self.retire_payload(previous.object_id).await;
        }
        self.queue_replication_gap(&placement).await;
        Ok(part)
    }

    async fn complete_multipart(
        &self,
        request: CompleteMultipartRequest,
    ) -> Result<PutObjectResult, StorageError> {
        if request.parts.is_empty() {
            return Err(StorageError::InvalidRequest(CoreError::InvalidPartNumber(
                "completion manifest must not be empty".into(),
            )));
        }
        let persisted = self
            .context
            .metadata
            .get_multipart_upload(request.upload.id)
            .await?
            .ok_or(StorageError::ObjectNotFound)?;
        if persisted.bucket_id != request.upload.bucket_id || persisted.key != request.upload.key {
            return Err(StorageError::ObjectNotFound);
        }
        // The preallocated payload identifier is what makes completion
        // crash-recoverable: a retry after a failure reuses it instead of
        // creating a second object.
        let object_id = match persisted.state {
            MultipartUploadState::Active => {
                let object_id = ObjectId::new();
                self.context
                    .metadata
                    .begin_multipart_completion(persisted.id, object_id)
                    .await?;
                object_id
            }
            MultipartUploadState::Completing { object_id } => object_id,
        };
        if let Some(metadata) = self
            .context
            .metadata
            .get_object(persisted.bucket_id, &persisted.key)
            .await?
            .filter(|metadata| metadata.id == object_id)
        {
            let cleanup = self
                .context
                .metadata
                .finish_multipart_upload(persisted.id)
                .await?;
            for part in cleanup.parts {
                self.retire_payload(part.object_id).await;
            }
            return Ok(PutObjectResult { metadata });
        }

        let mut multipart_md5 = Md5::new();
        for part in &request.parts {
            let digest = hex::decode(part.etag.as_str()).map_err(|_| {
                StorageError::InvalidRequest(CoreError::InvalidETag(
                    "multipart part ETag is not an MD5 digest".into(),
                ))
            })?;
            if digest.len() != 16 {
                return Err(StorageError::InvalidRequest(CoreError::InvalidETag(
                    "multipart part ETag is not an MD5 digest".into(),
                )));
            }
            multipart_md5.update(digest);
        }
        let protocol_etag = ETag::new(format!(
            "{}-{}",
            hex::encode(multipart_md5.finalize()),
            request.parts.len()
        ))?;
        let total: u64 = request
            .parts
            .iter()
            .try_fold(0_u64, |sum, part| sum.checked_add(part.size))
            .ok_or_else(|| {
                StorageError::InvalidRequest(CoreError::InvalidPartNumber(
                    "completed object exceeds the addressable size".into(),
                ))
            })?;

        // Resolved before the part stream is built: awaiting after it is
        // constructed confuses inference for the boxed async-trait future.
        let storage_class = self.context.storage_class_for(persisted.bucket_id).await?;
        let context = Arc::clone(&self.context);
        let parts = request.parts.clone();
        let body = stream::iter(parts)
            .then(move |part| {
                let context = Arc::clone(&context);
                async move {
                    open_replica(
                        &context,
                        part.object_id,
                        part.size,
                        &part.checksum,
                        part.payload_format,
                        None,
                    )
                    .await
                    .map(|read| read.body.map_err(std::io::Error::other))
                    .map_err(std::io::Error::other)
                }
            })
            .try_flatten();

        let (outcome, placement) = self
            .stream_payload(storage_class, object_id, Some(total), upload_stream(body))
            .await?;
        let now = Timestamp::now();
        let metadata = ObjectMetadata {
            id: object_id,
            bucket_id: persisted.bucket_id,
            key: persisted.key,
            version_id: VersionId::new(),
            size: outcome.size,
            checksum: outcome.checksum.clone(),
            payload_format: self.settings.payload_format,
            durability: DurabilityProfile::Replicated(
                ReplicationProfile::new(
                    placement.desired_replicas,
                    placement
                        .desired_replicas
                        .min(placement.replicas.len() as u8),
                )
                .map_err(StorageError::InvalidRequest)?,
            ),
            etag: protocol_etag,
            content_type: persisted.content_type,
            custom_metadata: persisted.custom_metadata,
            created_at: now,
            modified_at: now,
        };
        let commit = match self
            .commit_object(
                &metadata,
                persisted.object_lock,
                WriteOrigin::MultipartCompletion,
                &placement,
            )
            .await
        {
            Ok(commit) => commit,
            Err(failure) => {
                match self
                    .resolve_failed_commit(object_id, &outcome.durable_devices, failure)
                    .await
                {
                    CommitResolution::Committed => {
                        // The completion is committed and the object is visible.
                        // The upload's own cleanup is idempotent and is retried
                        // by multipart recovery rather than forced here.
                        return Ok(PutObjectResult { metadata });
                    }
                    CommitResolution::NotCommitted(error) | CommitResolution::Unresolved(error) => {
                        return Err(error);
                    }
                }
            }
        };
        self.retire_payloads(&commit.cleanup).await;
        self.queue_replication_gap(&placement).await;
        let cleanup = self
            .context
            .metadata
            .finish_multipart_upload(persisted.id)
            .await?;
        for part in cleanup.parts {
            self.retire_payload(part.object_id).await;
        }
        Ok(PutObjectResult { metadata })
    }

    async fn get(&self, request: GetObjectRequest) -> Result<GetObjectResult, StorageError> {
        let metadata = self.metadata_for(request.bucket_id, &request.key).await?;
        self.open_object(metadata, request.range).await
    }

    async fn get_version(
        &self,
        request: GetObjectVersionRequest,
    ) -> Result<GetObjectResult, StorageError> {
        let record = self
            .context
            .metadata
            .get_object_version(request.bucket_id, &request.key, request.version_id)
            .await?
            .ok_or(StorageError::ObjectNotFound)?;
        match record {
            ObjectVersionRecord::Object { metadata, .. } => {
                self.open_object(metadata, request.range).await
            }
            ObjectVersionRecord::DeleteMarker { marker, .. } => Err(StorageError::DeleteMarker {
                version_id: marker.version_id,
            }),
        }
    }

    async fn head(&self, request: HeadObjectRequest) -> Result<ObjectMetadata, StorageError> {
        self.metadata_for(request.bucket_id, &request.key).await
    }

    async fn delete(
        &self,
        request: DeleteObjectRequest,
    ) -> Result<DeleteObjectResult, StorageError> {
        let result = self
            .context
            .metadata
            .delete_object(request.bucket_id, &request.key, NewDeleteMarker::generate())
            .await?;
        if !result.previously_visible && result.delete_marker.is_none() {
            return Err(StorageError::ObjectNotFound);
        }
        self.retire_payloads(&result.cleanup).await;
        Ok(result)
    }

    async fn delete_version(
        &self,
        request: DeleteObjectVersionRequest,
    ) -> Result<(), StorageError> {
        let result = self
            .context
            .metadata
            .delete_object_version(
                request.bucket_id,
                &request.key,
                request.version_id,
                request.release,
            )
            .await?
            .ok_or(StorageError::ObjectNotFound)?;
        if let Some(metadata) = result.cleanup {
            self.retire_payload(metadata.id).await;
        }
        Ok(())
    }

    async fn verify(&self, request: VerifyObjectRequest) -> Result<ObjectMetadata, StorageError> {
        let metadata = self.metadata_for(request.bucket_id, &request.key).await?;
        let placement = self
            .context
            .placement_for(metadata.id)
            .await?
            .ok_or(StorageError::NoHealthyReplica)?;
        let mut verified = 0_u32;
        for replica in &placement.replicas {
            if replica.state != ReplicaState::Healthy {
                continue;
            }
            let outcome = if replica.node_id == self.context.node_id {
                self.context
                    .local
                    .for_device(replica.device_id)?
                    .verify_replica(
                        metadata.id,
                        metadata.size,
                        metadata.payload_format,
                        metadata.checksum.clone(),
                    )
                    .await
                    .map(|verification| (verification.present, verification.matches))
            } else {
                let target = self
                    .context
                    .target(replica.node_id, replica.device_id)
                    .await?;
                self.context
                    .transport
                    .verify_replica(&target, metadata.id, metadata.size, &metadata.checksum)
                    .await
                    .map(|verification| (verification.present, verification.matches))
                    .map_err(|error| StorageError::ClusterUnavailable(error.to_string()))
            };
            match outcome {
                Ok((true, true)) => verified += 1,
                Ok((present, _)) => {
                    let state = if present {
                        ReplicaState::Corrupt
                    } else {
                        ReplicaState::Missing
                    };
                    crate::read::report_damage(&self.context, &placement, replica.node_id, state)
                        .await;
                }
                Err(error) => {
                    warn!(
                        object = %metadata.id,
                        node = %replica.node_id,
                        %error,
                        "replica verification could not be completed"
                    );
                }
            }
        }
        if verified == 0 {
            return Err(StorageError::IntegrityMismatch);
        }
        Ok(metadata)
    }

    async fn status(&self) -> Result<StorageStatus, StorageError> {
        // Capacity is measured on this node's own filesystem rather than read
        // back from cluster metadata, which is only ever a record of what a node
        // previously reported.
        self.context.local.capacity().await
    }

    async fn check_ready(&self) -> Result<(), StorageError> {
        self.context
            .cluster
            .check_ready()
            .await
            .map_err(|error| StorageError::ClusterUnavailable(error.to_string()))?;
        self.context.metadata.check_ready().await?;
        Ok(())
    }

    async fn inspect(&self, maximum_entries: usize) -> Result<StorageInspection, StorageError> {
        self.context.inspect_local(maximum_entries).await
    }

    async fn repair(
        &self,
        request: StorageRepairRequest,
    ) -> Result<StorageRepairResult, StorageError> {
        let inspection = self.context.inspect_local(request.maximum_entries).await?;
        // Cluster mode never deletes bytes based on a local scan: authoritative
        // placement metadata and tombstones decide what may be removed, and the
        // collector acts on those.
        Ok(StorageRepairResult {
            inspection,
            removed_orphan_payloads: 0,
            dry_run: true,
        })
    }

    async fn cleanup_pending(
        &self,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<usize, StorageError> {
        let pending = self.context.metadata.pending_cleanup(limit).await?;
        let mut completed = 0;
        for object_id in pending {
            if cancellation.is_cancelled() {
                break;
            }
            self.retire_payload(object_id).await;
            if let Err(error) = self.context.metadata.complete_cleanup(object_id).await {
                warn!(%object_id, %error, "could not clear a payload cleanup record");
                continue;
            }
            completed += 1;
        }
        Ok(completed)
    }
}

impl ClusterContext {
    /// Compares this node's local payloads against authoritative placement.
    ///
    /// The result is diagnostic only. Nothing is deleted from a local scan,
    /// because a payload this node does not know about may simply belong to a
    /// commit that has not reached it yet.
    pub async fn inspect_local(
        &self,
        maximum_entries: usize,
    ) -> Result<StorageInspection, StorageError> {
        let limit = maximum_entries.clamp(1, 100_000);
        let payloads = self.local.list_payloads(None, limit).await?;
        let mut inspection = StorageInspection {
            data_payloads_scanned: u64::try_from(payloads.len()).unwrap_or(u64::MAX),
            ..StorageInspection::default()
        };
        let mut samples = Vec::new();
        for object_id in &payloads {
            let placement = self.placement_for(*object_id).await?;
            match placement {
                Some(placement) => {
                    inspection.metadata_payloads_scanned += 1;
                    if placement.replica(self.node_id).is_none() {
                        inspection.data_without_metadata += 1;
                        if samples.len() < 16 {
                            samples.push(*object_id);
                        }
                    }
                }
                None => {
                    inspection.data_without_metadata += 1;
                    if samples.len() < 16 {
                        samples.push(*object_id);
                    }
                }
            }
        }
        let expected = self
            .cluster
            .node_replicas(self.node_id, None, limit)
            .await
            .map_err(|error| StorageError::ClusterUnavailable(error.to_string()))?;
        let held: std::collections::BTreeSet<_> = payloads.into_iter().collect();
        let mut missing = Vec::new();
        for object_id in expected {
            if !held.contains(&object_id) {
                inspection.metadata_without_data += 1;
                if missing.len() < 16 {
                    missing.push(object_id);
                }
            }
        }
        inspection.truncated =
            inspection.data_payloads_scanned >= u64::try_from(limit).unwrap_or(u64::MAX);
        inspection.orphan_payload_samples = samples;
        inspection.missing_payload_samples = missing;
        Ok(inspection)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use record_store_cluster::{
        CapacityAwarePlacement, ClusterCommand, ClusterConfig, ClusterIdentity, DeviceRecord,
        Replica,
    };
    use record_store_consensus::{
        ClusterStore, ConsensusSettings, MetadataConsensus, ReplicatedClusterStore,
        ReplicatedMetadataRepository,
    };
    use record_store_core::{Checksum, ClusterId, DeviceId, NodeId, ObjectId, SignedDuration};
    use record_store_rpc::{
        ConsensusNetwork, PeerHeaders, PeerPool, ReplicaTarget, ReplicaTransport, RpcClientError,
        RpcClientSettings, TlsSettings, TransferExpectation, TransferStream,
    };
    use record_store_storage::{
        DeviceStore, LocalFilesystemStore, ReplicaStore, WriteReplicaRequest, upload_stream,
    };

    use super::*;

    /// The commit-resolution decision never reaches a peer: every fixture here
    /// keeps its replicas on the local node so the assertion is about bytes on
    /// this disk rather than about a transport.
    struct NoTransport;

    fn refused(target: &ReplicaTarget) -> RpcClientError {
        RpcClientError::Unreachable {
            address: target.address.clone(),
            reason: "no peer transport in this fixture".to_owned(),
        }
    }

    #[async_trait]
    impl ReplicaTransport for NoTransport {
        async fn write_replica(
            &self,
            target: &ReplicaTarget,
            _operation_id: &str,
            _object_id: ObjectId,
            _expectation: TransferExpectation,
            _body: TransferStream,
        ) -> Result<record_store_rpc::RemoteReplicaWrite, RpcClientError> {
            Err(refused(target))
        }

        async fn read_replica(
            &self,
            target: &ReplicaTarget,
            _object_id: ObjectId,
            _size: u64,
            _checksum: &Checksum,
        ) -> Result<record_store_rpc::RemoteReadStream, RpcClientError> {
            Err(refused(target))
        }

        async fn delete_replica(
            &self,
            target: &ReplicaTarget,
            _object_id: ObjectId,
        ) -> Result<bool, RpcClientError> {
            Err(refused(target))
        }

        async fn verify_replica(
            &self,
            target: &ReplicaTarget,
            _object_id: ObjectId,
            _size: u64,
            _checksum: &Checksum,
        ) -> Result<record_store_rpc::RemoteReplicaVerification, RpcClientError> {
            Err(refused(target))
        }

        async fn list_local_payloads(
            &self,
            target: &ReplicaTarget,
            _after: Option<ObjectId>,
            _limit: usize,
        ) -> Result<Vec<ObjectId>, RpcClientError> {
            Err(refused(target))
        }
    }

    /// One node with real consensus, a real catalog, and a real disk.
    ///
    /// `initialized` decides whether the consensus group ever forms. An
    /// uninitialized group has no leader, so its read barrier cannot be
    /// established, which is exactly the condition under which a commit outcome
    /// stays unresolved.
    struct Fixture {
        _directory: tempfile::TempDir,
        store: DistributedObjectStore,
        context: Arc<ClusterContext>,
        device_id: DeviceId,
        node_id: NodeId,
    }

    impl Fixture {
        async fn new(initialized: bool) -> Self {
            let directory = tempfile::tempdir().expect("temporary directory");
            let node_id = NodeId::new();
            let consensus = MetadataConsensus::start(
                ConsensusSettings::new(1, "127.0.0.1:7603", directory.path().join("consensus")),
                ConsensusNetwork::new(PeerPool::new(RpcClientSettings::new(
                    PeerHeaders {
                        node_id,
                        cluster_id: None,
                        versions: record_store_cluster::NodeVersions::current("test"),
                        credential: None,
                    },
                    TlsSettings::default(),
                ))),
            )
            .await
            .expect("start consensus");
            if initialized {
                consensus
                    .initialize_single_member()
                    .await
                    .expect("initialize consensus");
                consensus
                    .wait_for_leader(std::time::Duration::from_secs(10))
                    .await
                    .expect("elect a leader");
                consensus
                    .write(ClusterWrite::cluster(ClusterCommand::InitializeCluster {
                        identity: ClusterIdentity {
                            cluster_id: ClusterId::new(),
                            cluster_format_version: record_store_cluster::CLUSTER_FORMAT_VERSION,
                            created_at: Timestamp::now(),
                            recovery_generation: 0,
                            recovery_id: None,
                            recovered_at: None,
                        },
                        config: Box::new(ClusterConfig::default()),
                    }))
                    .await
                    .expect("initialize the cluster");
            }

            let metadata: Arc<dyn record_store_metadata::MetadataRepository> =
                Arc::new(consensus.state().metadata().clone());
            let root = directory.path().join("data");
            let local = LocalFilesystemStore::open(&root, root.join("tmp"), Arc::clone(&metadata))
                .await
                .expect("local store");
            let device_id = DeviceRecord::legacy_id(node_id);
            let context = Arc::new(ClusterContext {
                node_id,
                cluster: Arc::new(ReplicatedClusterStore::new(Arc::clone(&consensus)))
                    as Arc<dyn ClusterStore>,
                metadata: Arc::new(ReplicatedMetadataRepository::new(Arc::clone(&consensus))),
                local: Arc::new(DeviceStore::single(
                    device_id,
                    Arc::new(local) as Arc<dyn ReplicaStore>,
                )),
                transport: Arc::new(NoTransport),
                placement: Arc::new(CapacityAwarePlacement::default()),
                consensus: Some(Arc::clone(&consensus)),
            });
            let store = DistributedObjectStore::new(
                Arc::clone(&context),
                DistributedSettings::new(PayloadFormat::Plaintext),
            );
            Self {
                _directory: directory,
                store,
                context,
                device_id,
                node_id,
            }
        }

        /// Writes real bytes for a payload and returns its identifier.
        async fn stage_payload(&self, bytes: &[u8]) -> ObjectId {
            let object_id = ObjectId::new();
            let checksum = Checksum::sha256(sha2::Sha256::digest(bytes).into());
            let body = futures_util::stream::once({
                let bytes = bytes::Bytes::copy_from_slice(bytes);
                async move { Ok(bytes) }
            });
            self.context
                .local
                .for_device(self.device_id)
                .expect("device")
                .write_replica(WriteReplicaRequest::known(
                    format!("stage-{}", object_id.as_uuid().simple()),
                    object_id,
                    bytes.len() as u64,
                    checksum,
                    upload_stream(body),
                ))
                .await
                .expect("stage the payload");
            object_id
        }

        async fn payload_present(&self, object_id: ObjectId) -> bool {
            self.context
                .local
                .for_device(self.device_id)
                .expect("device")
                .stat_replica(object_id)
                .await
                .expect("stat the replica")
                .is_some()
        }

        /// Publishes placement for a payload, as a successful commit would.
        async fn commit_placement(&self, object_id: ObjectId, size: u64, checksum: Checksum) {
            let placement = PayloadPlacement::new(
                object_id,
                size,
                checksum.clone(),
                1,
                self.context.default_storage_class(),
                vec![Replica::healthy_on(
                    self.node_id,
                    self.device_id,
                    size,
                    checksum,
                    Timestamp::now(),
                )],
                Timestamp::now(),
            );
            self.context
                .commit(ClusterWrite::cluster(ClusterCommand::PutPlacement {
                    placement: Box::new(placement),
                }))
                .await
                .expect("commit placement");
        }

        fn devices(&self) -> Vec<(NodeId, DeviceId)> {
            vec![(self.node_id, self.device_id)]
        }
    }

    /// Reconciliation is the one background pass that deletes local bytes, and
    /// it decides what is garbage from cluster reads that are normally served
    /// from this member's own applied state without a barrier.
    ///
    /// A member that cannot establish that barrier is, by definition, a member
    /// that cannot confirm what the cluster has committed — the partitioned one,
    /// the one still catching up, the one whose metadata quorum is gone. That is
    /// the worst possible moment to act on "this payload has no placement", so
    /// the pass must report and not destroy.
    #[tokio::test]
    async fn reconciliation_deletes_nothing_while_it_cannot_confirm_cluster_state() {
        let fixture = Fixture::new(false).await;
        let object_id = fixture.stage_payload(b"survivor").await;

        crate::runtime::reconcile(
            &fixture.context,
            PayloadFormat::Plaintext,
            64,
            // Zero grace: the payload qualifies as an orphan on age alone, so
            // only the barrier stands between it and deletion.
            SignedDuration::ZERO,
        )
        .await
        .expect("the pass runs rather than failing");

        assert!(
            fixture.payload_present(object_id).await,
            "a member that cannot confirm it is current must not delete payloads"
        );
    }

    /// The counterpart: once the member can confirm it is reading current
    /// cluster state, an unreferenced payload past its grace period really is
    /// garbage and is collected. Without this the fix above would just be a leak.
    #[tokio::test]
    async fn reconciliation_collects_a_confirmed_orphan() {
        let fixture = Fixture::new(true).await;
        let object_id = fixture.stage_payload(b"genuine orphan").await;

        crate::runtime::reconcile(
            &fixture.context,
            PayloadFormat::Plaintext,
            64,
            SignedDuration::ZERO,
        )
        .await
        .expect("reconcile");

        assert!(
            !fixture.payload_present(object_id).await,
            "a payload the cluster has never heard of, past its grace period, is garbage"
        );
    }

    /// A commit that provably never entered the log leaves nothing behind: the
    /// object is not visible, so its bytes are garbage and are released.
    #[tokio::test]
    async fn a_commit_that_definitely_failed_releases_the_payload() {
        let fixture = Fixture::new(true).await;
        let object_id = fixture.stage_payload(b"definite failure").await;
        assert!(fixture.payload_present(object_id).await);

        let resolution = fixture
            .store
            .resolve_failed_commit(
                object_id,
                &fixture.devices(),
                CommitFailure::definite(StorageError::Metadata(MetadataError::BucketNotFound)),
            )
            .await;

        assert!(matches!(resolution, CommitResolution::NotCommitted(_)));
        assert!(
            !fixture.payload_present(object_id).await,
            "a payload for a write that never committed must not be left behind"
        );
    }

    /// This is the data-loss case the classification exists for. The response
    /// was lost, but the commit landed, so the object is visible in committed
    /// metadata. Releasing its bytes here would destroy the only copy of a live
    /// object, so the write is reported as the success it actually was.
    #[tokio::test]
    async fn an_ambiguous_commit_that_actually_landed_keeps_its_payload() {
        let fixture = Fixture::new(true).await;
        let bytes = b"the response was lost";
        let object_id = fixture.stage_payload(bytes).await;
        fixture
            .commit_placement(
                object_id,
                bytes.len() as u64,
                Checksum::sha256(sha2::Sha256::digest(bytes).into()),
            )
            .await;

        let resolution = fixture
            .store
            .resolve_failed_commit(
                object_id,
                &fixture.devices(),
                CommitFailure {
                    error: StorageError::ClusterUnavailable("forwarded response lost".to_owned()),
                    definite: false,
                },
            )
            .await;

        assert!(
            matches!(resolution, CommitResolution::Committed),
            "a commit that landed must be resolved as committed"
        );
        assert!(
            fixture.payload_present(object_id).await,
            "a committed object must keep the bytes it is visible for"
        );
    }

    /// A read barrier forces the current leader to commit an entry of its own
    /// term, which decides the fate of everything before it. A placement that is
    /// still absent afterwards can never appear, so releasing the payload is
    /// safe and leaving it would be a leak.
    #[tokio::test]
    async fn an_ambiguous_commit_that_the_barrier_disproves_releases_the_payload() {
        let fixture = Fixture::new(true).await;
        let object_id = fixture.stage_payload(b"never committed").await;

        let resolution = fixture
            .store
            .resolve_failed_commit(
                object_id,
                &fixture.devices(),
                CommitFailure {
                    error: StorageError::ClusterUnavailable("forwarded response lost".to_owned()),
                    definite: false,
                },
            )
            .await;

        assert!(matches!(resolution, CommitResolution::NotCommitted(_)));
        assert!(
            !fixture.payload_present(object_id).await,
            "a barrier that proves the commit never happened must release the payload"
        );
    }

    /// When the barrier itself cannot be established the outcome is genuinely
    /// unknown. Keeping the bytes risks an orphan the collector will reclaim;
    /// deleting them risks losing a committed object. The safe direction is not
    /// symmetric, so the payload is kept and the caller is told the truth.
    #[tokio::test]
    async fn an_unresolvable_commit_keeps_its_payload_and_says_so() {
        let fixture = Fixture::new(false).await;
        let object_id = fixture.stage_payload(b"unknown fate").await;

        let resolution = fixture
            .store
            .resolve_failed_commit(
                object_id,
                &fixture.devices(),
                CommitFailure {
                    error: StorageError::ClusterUnavailable("forwarded response lost".to_owned()),
                    definite: false,
                },
            )
            .await;

        let CommitResolution::Unresolved(error) = resolution else {
            panic!("an unreachable barrier must leave the outcome unresolved");
        };
        let message = error.to_string();
        assert!(
            message.contains("may or may not"),
            "the caller has to be told the outcome is ambiguous: {message}"
        );
        assert!(
            fixture.payload_present(object_id).await,
            "an unresolved outcome must never delete a payload that may be committed"
        );
    }
}
