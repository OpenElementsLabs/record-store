use std::{collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use record_store_core::{
    Bucket, BucketId, BucketName, BucketQuota, ByteRange, MultipartUpload, MultipartUploadState,
    ObjectId, ObjectKey, OrganizationId, PartNumber, PayloadFormat, Timestamp, UploadId,
    VersioningState, WriteOrigin,
};
use record_store_metadata::{MetadataRepository, RedbMetadataRepository};
use record_store_storage::{
    CompleteMultipartRequest, DeleteObjectRequest, DownloadStream, GetObjectRequest,
    HeadObjectRequest, LocalFilesystemStore, ObjectStore, PutMultipartPartRequest,
    PutObjectRequest, StorageError, VerifyObjectRequest, upload_stream,
};
use tempfile::tempdir;
use tokio::sync::Notify;

async fn store() -> (
    tempfile::TempDir,
    LocalFilesystemStore,
    Arc<RedbMetadataRepository>,
    Bucket,
) {
    let directory = tempdir().expect("temporary directory");
    let repository = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata/catalog.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new("integration-bucket").expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Disabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    };
    repository
        .create_bucket(&bucket)
        .await
        .expect("create bucket");
    let storage = LocalFilesystemStore::open(
        directory.path(),
        directory.path().join("tmp"),
        repository.clone(),
    )
    .await
    .expect("local store");
    (directory, storage, repository, bucket)
}

fn put_request(bucket_id: BucketId, key: &str, chunks: &[&'static [u8]]) -> PutObjectRequest {
    let chunks = chunks
        .iter()
        .map(|chunk| Ok(Bytes::from_static(chunk)))
        .collect::<Vec<_>>();
    PutObjectRequest {
        bucket_id,
        key: ObjectKey::new(key).expect("valid key"),
        content_type: Some("application/octet-stream".into()),
        custom_metadata: BTreeMap::from([("source".into(), "integration-test".into())]),
        expected_checksum: None,
        object_id: None,
        protocol_etag: None,
        object_lock: None,
        origin: WriteOrigin::Direct,
        body: upload_stream(stream::iter(chunks)),
    }
}

async fn collect(stream: DownloadStream) -> Result<Vec<u8>, StorageError> {
    stream
        .try_fold(Vec::new(), |mut collected, chunk| async move {
            collected.extend_from_slice(&chunk);
            Ok(collected)
        })
        .await
}

fn payload_path(root: &std::path::Path, object_id: ObjectId) -> std::path::PathBuf {
    let encoded = object_id.as_uuid().simple().to_string();
    root.join("objects")
        .join(&encoded[..2])
        .join(&encoded[2..4])
        .join(encoded)
}

#[tokio::test]
async fn streams_put_get_range_head_and_delete() {
    let (_directory, storage, _repository, bucket) = store().await;
    let result = storage
        .put(put_request(
            bucket.id,
            "large/object.bin",
            &[b"streamed ", b"without ", b"buffering"],
        ))
        .await
        .expect("put object");
    assert_eq!(result.metadata.size, 26);

    let head = storage
        .head(HeadObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("large/object.bin").expect("key"),
        })
        .await
        .expect("head object");
    assert_eq!(head, result.metadata);

    let read = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("large/object.bin").expect("key"),
            range: None,
        })
        .await
        .expect("get object");
    let bytes = collect(read.body).await.expect("stream body");
    assert_eq!(bytes.as_slice(), b"streamed without buffering");

    let range = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("large/object.bin").expect("key"),
            range: Some(ByteRange::new(9, 7).expect("range").into()),
        })
        .await
        .expect("get range");
    assert_eq!(
        collect(range.body).await.expect("range body").as_slice(),
        b"without"
    );

    storage
        .delete(DeleteObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("large/object.bin").expect("key"),
        })
        .await
        .expect("delete object");
    assert!(matches!(
        storage
            .head(HeadObjectRequest {
                bucket_id: bucket.id,
                key: ObjectKey::new("large/object.bin").expect("key"),
            })
            .await,
        Err(StorageError::ObjectNotFound)
    ));
}

#[tokio::test]
async fn failed_checksum_never_publishes_object_or_leaves_temporary_file() {
    let (directory, storage, _repository, bucket) = store().await;
    let mut request = put_request(bucket.id, "checksums/test", &[b"actual bytes"]);
    request.expected_checksum = Some(record_store_core::Checksum::sha256([0; 32]));
    assert!(matches!(
        storage.put(request).await,
        Err(StorageError::ChecksumMismatch { .. })
    ));
    assert_eq!(
        std::fs::read_dir(directory.path().join("tmp"))
            .expect("read temporary directory")
            .count(),
        0
    );
}

#[tokio::test]
async fn cancelled_upload_cleans_its_temporary_file() {
    let (directory, storage, _repository, bucket) = store().await;
    let first_chunk_polled = Arc::new(Notify::new());
    let notification = Arc::clone(&first_chunk_polled);
    let body = stream::once(async move {
        notification.notify_one();
        Ok(Bytes::from_static(b"partial"))
    })
    .chain(stream::pending());
    let request = PutObjectRequest {
        bucket_id: bucket.id,
        key: ObjectKey::new("cancelled/upload").expect("key"),
        content_type: None,
        custom_metadata: BTreeMap::new(),
        expected_checksum: None,
        object_id: None,
        protocol_etag: None,
        object_lock: None,
        origin: WriteOrigin::Direct,
        body: upload_stream(body),
    };

    let upload = tokio::spawn(async move { storage.put(request).await });
    first_chunk_polled.notified().await;
    upload.abort();
    assert!(upload.await.expect_err("cancelled task").is_cancelled());
    assert_eq!(
        std::fs::read_dir(directory.path().join("tmp"))
            .expect("read temporary directory")
            .count(),
        0
    );
}

#[tokio::test]
async fn missing_bucket_and_invalid_keys_are_rejected() {
    let (_directory, storage, _repository, _bucket) = store().await;
    assert!(ObjectKey::new("../../etc/passwd").is_err());
    assert!(matches!(
        storage
            .put(put_request(BucketId::new(), "safe-key", &[b"payload"]))
            .await,
        Err(StorageError::BucketNotFound)
    ));
}

#[tokio::test]
async fn readiness_performs_a_real_write_probe() {
    let (_directory, storage, _repository, _bucket) = store().await;
    storage.check_ready().await.expect("storage ready");
}

#[tokio::test]
async fn empty_and_large_generated_objects_remain_streaming() {
    let (_directory, storage, _repository, bucket) = store().await;
    let empty = storage
        .put(put_request(bucket.id, "empty", &[]))
        .await
        .expect("put empty object");
    assert_eq!(empty.metadata.size, 0);
    let empty_read = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("empty").expect("key"),
            range: None,
        })
        .await
        .expect("get empty object");
    assert!(
        collect(empty_read.body)
            .await
            .expect("empty body")
            .is_empty()
    );

    const CHUNK_SIZE: usize = 64 * 1024;
    const CHUNK_COUNT: usize = 256;
    let body = stream::unfold(0_usize, |index| async move {
        (index < CHUNK_COUNT).then(|| {
            (
                Ok(Bytes::from(vec![(index % 251) as u8; CHUNK_SIZE])),
                index + 1,
            )
        })
    });
    let large = storage
        .put(PutObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("generated/large.bin").expect("key"),
            content_type: None,
            custom_metadata: BTreeMap::new(),
            expected_checksum: None,
            object_id: None,
            protocol_etag: None,
            object_lock: None,
            origin: WriteOrigin::Direct,
            body: upload_stream(body),
        })
        .await
        .expect("put generated large object");
    assert_eq!(large.metadata.size, (CHUNK_SIZE * CHUNK_COUNT) as u64);
    let read = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("generated/large.bin").expect("key"),
            range: None,
        })
        .await
        .expect("get generated large object");
    let downloaded = read
        .body
        .try_fold(0_u64, |total, chunk| async move {
            Ok(total + chunk.len() as u64)
        })
        .await
        .expect("stream generated object");
    assert_eq!(downloaded, large.metadata.size);
}

#[tokio::test]
async fn overwrite_failure_preserves_old_object_and_success_replaces_it() {
    let (_directory, storage, repository, bucket) = store().await;
    let first = storage
        .put(put_request(bucket.id, "replaceable", &[b"original"]))
        .await
        .expect("put original");
    let mut invalid = put_request(bucket.id, "replaceable", &[b"corrupt replacement"]);
    invalid.expected_checksum = Some(record_store_core::Checksum::sha256([0; 32]));
    assert!(matches!(
        storage.put(invalid).await,
        Err(StorageError::ChecksumMismatch { .. })
    ));
    let after_failure = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("replaceable").expect("key"),
            range: None,
        })
        .await
        .expect("get original after failure");
    assert_eq!(
        collect(after_failure.body).await.expect("original body"),
        b"original"
    );

    let replacement = storage
        .put(put_request(bucket.id, "replaceable", &[b"replacement"]))
        .await
        .expect("put replacement");
    assert_ne!(first.metadata.id, replacement.metadata.id);
    let usage = repository.storage_usage().await.expect("usage");
    assert_eq!(usage.object_count, 1);
    assert_eq!(usage.bytes_used, 11);
}

/// Size of every payload in the concurrency test: many download chunks, so a
/// reader that has taken one chunk is still holding the object open.
const CONCURRENT_PAYLOAD_SIZE: usize = 128 * 1024;

/// A payload no other tag produces. The position takes part, so bytes from two
/// writes, or from two places in one write, never combine into a match.
fn concurrent_payload(tag: u8) -> Vec<u8> {
    (0..CONCURRENT_PAYLOAD_SIZE)
        .map(|index| tag.wrapping_mul(37) ^ (index % 251) as u8)
        .collect()
}

/// The tag of the complete payload `body` is, if it is one of `0..=last`.
fn payload_tag(body: &[u8], last: u8) -> Option<u8> {
    (0..=last).find(|tag| body == concurrent_payload(*tag))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reads_and_same_key_writes_publish_only_complete_objects() {
    const WRITERS: u8 = 8;
    // Open the object before any write publishes and finish after all have.
    const HELD_READERS: usize = 4;
    // Read the key over and over while the writes publish.
    const RACING_READERS: usize = 4;
    const RACING_READS: usize = 16;

    let (_directory, storage, _repository, bucket) = store().await;
    let storage = Arc::new(storage);
    let request = move |body| PutObjectRequest {
        bucket_id: bucket.id,
        key: ObjectKey::new("concurrent/object").expect("key"),
        content_type: None,
        custom_metadata: BTreeMap::new(),
        expected_checksum: None,
        object_id: None,
        protocol_etag: None,
        object_lock: None,
        origin: WriteOrigin::Direct,
        body,
    };
    let get = move || GetObjectRequest {
        bucket_id: bucket.id,
        key: ObjectKey::new("concurrent/object").expect("key"),
        range: None,
    };
    let original = Bytes::from(concurrent_payload(0));
    storage
        .put(request(upload_stream(stream::once(
            async move { Ok(original) },
        ))))
        .await
        .expect("put original");

    // Released once every writer is mid-upload and every reader is in place.
    let in_flight = Arc::new(tokio::sync::Barrier::new(
        usize::from(WRITERS) + HELD_READERS + RACING_READERS,
    ));
    // Released once every write has returned.
    let published = Arc::new(tokio::sync::Barrier::new(HELD_READERS + 1));

    let mut writers = Vec::new();
    for tag in 1..=WRITERS {
        let storage = Arc::clone(&storage);
        let in_flight = Arc::clone(&in_flight);
        let payload = Bytes::from(concurrent_payload(tag));
        let (head, tail) = (payload.slice(..1024), payload.slice(1024..));
        // Send the first bytes, then hold the rest until all writes are open.
        let body = stream::once(async move { Ok(head) }).chain(stream::once(async move {
            in_flight.wait().await;
            Ok(tail)
        }));
        writers.push(tokio::spawn(async move {
            storage
                .put(request(upload_stream(body)))
                .await
                .expect("concurrent put");
        }));
    }

    let mut held_readers = Vec::new();
    for _ in 0..HELD_READERS {
        let storage = Arc::clone(&storage);
        let in_flight = Arc::clone(&in_flight);
        let published = Arc::clone(&published);
        held_readers.push(tokio::spawn(async move {
            let mut body = storage.get(get()).await.expect("held get").body;
            let mut read = body
                .next()
                .await
                .expect("first chunk")
                .expect("chunk")
                .to_vec();
            assert!(
                read.len() < CONCURRENT_PAYLOAD_SIZE,
                "the read is still open"
            );
            in_flight.wait().await;
            published.wait().await;
            read.extend(collect(body).await.expect("rest of held read"));
            read
        }));
    }

    let mut racing_readers = Vec::new();
    for _ in 0..RACING_READERS {
        let storage = Arc::clone(&storage);
        let in_flight = Arc::clone(&in_flight);
        racing_readers.push(tokio::spawn(async move {
            in_flight.wait().await;
            let mut reads = Vec::new();
            for _ in 0..RACING_READS {
                let result = storage.get(get()).await.expect("racing get");
                reads.push(collect(result.body).await.expect("racing body"));
            }
            reads
        }));
    }

    // A task that panics never reaches its barrier, which would leave the rest
    // waiting forever; fail instead. The panic itself is printed above.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        for writer in writers {
            writer.await.expect("writer task");
        }
        published.wait().await;
    })
    .await
    .expect("every write finished");

    for reader in held_readers {
        let read = reader.await.expect("held reader task");
        // Opened before any write published: the original, whole, even though
        // its payload has since been replaced.
        assert_eq!(
            payload_tag(&read, WRITERS),
            Some(0),
            "held read of {} bytes",
            read.len()
        );
    }
    for reader in racing_readers {
        for read in reader.await.expect("racing reader task") {
            assert!(
                payload_tag(&read, WRITERS).is_some(),
                "a racing read of {} bytes is no complete object",
                read.len()
            );
        }
    }

    let final_object = storage.get(get()).await.expect("final object");
    let final_body = collect(final_object.body).await.expect("final body");
    assert!(
        matches!(payload_tag(&final_body, WRITERS), Some(tag) if tag != 0),
        "the last write replaced the original"
    );
    storage
        .verify(VerifyObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("concurrent/object").expect("key"),
        })
        .await
        .expect("verify final object");
}

#[tokio::test]
async fn restart_preserves_metadata_detects_corruption_and_cleans_owned_temporary_files() {
    let (directory, storage, repository, bucket) = store().await;
    let committed = storage
        .put(put_request(
            bucket.id,
            "durable/object",
            &[b"durable bytes"],
        ))
        .await
        .expect("put durable object");
    let data_root = directory.path();
    let committed_path = payload_path(data_root, committed.metadata.id);
    let upload_id = uuid::Uuid::new_v4();
    let recognized_upload = data_root
        .join("tmp")
        .join(format!("{}.upload", upload_id.simple()));
    std::fs::write(&recognized_upload, b"partial").expect("write abandoned upload");
    let unrelated = data_root.join("tmp/not-an-record-store-upload.upload");
    std::fs::write(&unrelated, b"preserve").expect("write unrelated file");

    drop(storage);
    let reopened = LocalFilesystemStore::open(data_root, data_root.join("tmp"), repository.clone())
        .await
        .expect("reopen storage");
    assert!(!recognized_upload.exists());
    assert!(unrelated.exists());
    assert_eq!(
        reopened
            .status()
            .await
            .expect("storage status")
            .temporary_upload_bytes,
        0
    );
    let durable = reopened
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("durable/object").expect("key"),
            range: None,
        })
        .await
        .expect("get after restart");
    assert_eq!(
        collect(durable.body).await.expect("durable body"),
        b"durable bytes"
    );

    std::fs::write(&committed_path, b"deliberate corruption").expect("corrupt payload");
    assert!(matches!(
        reopened
            .verify(VerifyObjectRequest {
                bucket_id: bucket.id,
                key: ObjectKey::new("durable/object").expect("key"),
            })
            .await,
        Err(StorageError::IntegrityMismatch)
    ));
}

#[tokio::test]
async fn envelope_encryption_streams_ranges_survives_restart_and_detects_tampering() {
    const MASTER_KEY: &[u8] = b"test-only-object-master-key-material-000000000001";
    let directory = tempdir().expect("temporary directory");
    let repository = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata/catalog.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new("encrypted-bucket").expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Disabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    };
    repository
        .create_bucket(&bucket)
        .await
        .expect("create bucket");

    let plaintext = (0..150_000_u32)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let storage = LocalFilesystemStore::open_encrypted(
        directory.path(),
        directory.path().join("tmp"),
        repository.clone(),
        MASTER_KEY,
    )
    .await
    .expect("encrypted store");
    let committed = storage
        .put(PutObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("private/data.bin").expect("key"),
            content_type: None,
            custom_metadata: BTreeMap::new(),
            expected_checksum: None,
            object_id: None,
            protocol_etag: None,
            object_lock: None,
            origin: WriteOrigin::Direct,
            body: upload_stream(stream::iter(
                plaintext
                    .chunks(7_919)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect::<Vec<_>>(),
            )),
        })
        .await
        .expect("encrypted put");
    assert_eq!(
        committed.metadata.payload_format,
        PayloadFormat::Aes256GcmEnvelopeV1
    );
    let physical_path = payload_path(directory.path(), committed.metadata.id);
    let stored = std::fs::read(&physical_path).expect("stored ciphertext");
    assert!(stored.starts_with(b"RSOBJV01"));
    assert!(stored.len() > plaintext.len());
    assert!(!stored.windows(64).any(|window| window == &plaintext[..64]));

    let complete = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: committed.metadata.key.clone(),
            range: None,
        })
        .await
        .expect("encrypted get");
    assert_eq!(collect(complete.body).await.expect("decrypt"), plaintext);
    let range = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: committed.metadata.key.clone(),
            range: Some(ByteRange::new(65_500, 4_000).expect("range").into()),
        })
        .await
        .expect("encrypted range");
    assert_eq!(
        collect(range.body).await.expect("decrypt range"),
        plaintext[65_500..69_500]
    );
    storage
        .verify(VerifyObjectRequest {
            bucket_id: bucket.id,
            key: committed.metadata.key.clone(),
        })
        .await
        .expect("verify encrypted object");
    drop(storage);

    assert!(matches!(
        LocalFilesystemStore::open(
            directory.path(),
            directory.path().join("tmp"),
            repository.clone()
        )
        .await,
        Err(StorageError::EncryptionKeyRequired)
    ));
    assert!(matches!(
        LocalFilesystemStore::open_encrypted(
            directory.path(),
            directory.path().join("tmp"),
            repository.clone(),
            b"different-test-master-key-material-000000000000"
        )
        .await,
        Err(StorageError::EncryptionKeyMismatch)
    ));

    let reopened = LocalFilesystemStore::open_encrypted(
        directory.path(),
        directory.path().join("tmp"),
        repository,
        MASTER_KEY,
    )
    .await
    .expect("reopen encrypted store");
    let last = stored.len() - 1;
    let mut corrupted = stored;
    corrupted[last] ^= 0x80;
    std::fs::write(&physical_path, corrupted).expect("tamper ciphertext");
    let opened = reopened
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: committed.metadata.key,
            range: None,
        })
        .await
        .expect("header remains readable");
    assert!(matches!(
        collect(opened.body).await,
        Err(StorageError::IntegrityMismatch)
    ));
}

#[tokio::test]
async fn envelope_encryption_covers_durable_multipart_parts_and_completion() {
    let directory = tempdir().expect("temporary directory");
    let repository = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata/catalog.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new("encrypted-multipart").expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Disabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    };
    repository
        .create_bucket(&bucket)
        .await
        .expect("create bucket");
    let upload = MultipartUpload {
        id: UploadId::new(),
        bucket_id: bucket.id,
        key: ObjectKey::new("multipart/secret.bin").expect("key"),
        content_type: None,
        custom_metadata: BTreeMap::new(),
        object_lock: None,
        initiated_at: Timestamp::now(),
        state: MultipartUploadState::Active,
    };
    repository
        .create_multipart_upload(&upload)
        .await
        .expect("create upload");
    let storage = LocalFilesystemStore::open_encrypted(
        directory.path(),
        directory.path().join("tmp"),
        repository,
        b"multipart-test-master-key-material-00000000000001",
    )
    .await
    .expect("encrypted store");
    let mut parts = Vec::new();
    for (number, bytes) in [(1, b"first-".as_slice()), (2, b"second".as_slice())] {
        let part = storage
            .put_multipart_part(PutMultipartPartRequest {
                upload_id: upload.id,
                number: PartNumber::new(number).expect("part number"),
                expected_checksum: None,
                body: upload_stream(stream::once(
                    async move { Ok(Bytes::copy_from_slice(bytes)) },
                )),
            })
            .await
            .expect("put encrypted part");
        assert_eq!(part.payload_format, PayloadFormat::Aes256GcmEnvelopeV1);
        assert!(
            std::fs::read(payload_path(directory.path(), part.object_id))
                .expect("stored part")
                .starts_with(b"RSOBJV01")
        );
        parts.push(part);
    }
    let completed = storage
        .complete_multipart(CompleteMultipartRequest { upload, parts })
        .await
        .expect("complete encrypted multipart");
    assert_eq!(
        completed.metadata.payload_format,
        PayloadFormat::Aes256GcmEnvelopeV1
    );
    let opened = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: completed.metadata.key,
            range: None,
        })
        .await
        .expect("get completed multipart");
    assert_eq!(
        collect(opened.body).await.expect("multipart body"),
        b"first-second"
    );
}

#[tokio::test]
async fn enabling_encryption_preserves_existing_plaintext_objects() {
    let (directory, plaintext_store, repository, bucket) = store().await;
    let legacy = plaintext_store
        .put(put_request(
            bucket.id,
            "legacy/plain.txt",
            &[b"legacy bytes"],
        ))
        .await
        .expect("plaintext put");
    assert_eq!(legacy.metadata.payload_format, PayloadFormat::Plaintext);
    drop(plaintext_store);

    let encrypted = LocalFilesystemStore::open_encrypted(
        directory.path(),
        directory.path().join("tmp"),
        repository,
        b"migration-test-master-key-material-00000000000001",
    )
    .await
    .expect("enable encryption");
    let opened = encrypted
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: legacy.metadata.key,
            range: None,
        })
        .await
        .expect("read legacy object");
    assert_eq!(
        collect(opened.body).await.expect("legacy body"),
        b"legacy bytes"
    );
}

/// The guarantee an ordinary download makes is that the bytes it hands over are
/// the bytes that were committed. A same-length edit is the case a size check
/// cannot see and the one a silent read would pass through unnoticed, so the
/// digest recorded at commit has to be recomputed on the way out.
#[tokio::test]
async fn a_same_length_edit_fails_an_ordinary_plaintext_download() {
    let (directory, storage, _repository, bucket) = store().await;
    let committed = storage
        .put(put_request(
            bucket.id,
            "ledger.txt",
            &[b"approved-total-100"],
        ))
        .await
        .expect("put");
    let path = payload_path(directory.path(), committed.metadata.id);

    // Same length, different content: nothing about the file's shape changed.
    std::fs::write(&path, b"approved-total-999").expect("edit payload in place");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").len(),
        committed.metadata.size,
        "the fixture must keep the payload's length, or it tests the length check instead"
    );

    let opened = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("ledger.txt").expect("key"),
            range: None,
        })
        .await
        .expect("a same-length edit is only visible once the bytes are read");
    assert!(
        matches!(
            collect(opened.body).await,
            Err(StorageError::IntegrityMismatch)
        ),
        "the read must fail rather than complete with edited bytes"
    );
}

/// Truncation is what storage corruption usually looks like, and it is visible
/// before a single byte is released. Failing at `get` rather than mid-stream is
/// the difference between an error a client can see and a short body it would
/// mistake for the whole object.
#[tokio::test]
async fn a_truncated_or_extended_payload_is_refused_before_any_byte_is_released() {
    let (directory, storage, _repository, bucket) = store().await;
    let committed = storage
        .put(put_request(bucket.id, "report.bin", &[b"0123456789"]))
        .await
        .expect("put");
    let path = payload_path(directory.path(), committed.metadata.id);

    for (label, content) in [
        ("truncated", b"01234".as_slice()),
        ("extended", b"0123456789extra".as_slice()),
    ] {
        std::fs::write(&path, content).expect("rewrite payload");
        let outcome = storage
            .get(GetObjectRequest {
                bucket_id: bucket.id,
                key: ObjectKey::new("report.bin").expect("key"),
                range: None,
            })
            .await;
        assert!(
            matches!(outcome, Err(StorageError::IntegrityMismatch)),
            "a {label} payload must be refused at open time"
        );
    }
}

/// A range read cannot be compared against a whole-payload digest, so the
/// length check is the guarantee it gets. It has to be a real one: a ranged
/// read of a truncated payload must fail rather than return a short slice.
#[tokio::test]
async fn a_ranged_read_of_a_truncated_payload_is_refused() {
    let (directory, storage, _repository, bucket) = store().await;
    let committed = storage
        .put(put_request(bucket.id, "video.bin", &[b"0123456789"]))
        .await
        .expect("put");
    std::fs::write(
        payload_path(directory.path(), committed.metadata.id),
        b"012",
    )
    .expect("truncate payload");

    assert!(matches!(
        storage
            .get(GetObjectRequest {
                bucket_id: bucket.id,
                key: ObjectKey::new("video.bin").expect("key"),
                range: Some(ByteRange::new(1, 2).expect("range").into()),
            })
            .await,
        Err(StorageError::IntegrityMismatch)
    ));
}

/// A historical version is read through the same path as a current one, so the
/// guarantee has to hold there too. It is pinned separately because a reader
/// asking for an old version is often the one who cares most about it.
#[tokio::test]
async fn a_historical_version_read_verifies_its_committed_digest() {
    let directory = tempdir().expect("temporary directory");
    let repository = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata/catalog.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new("versioned-bucket").expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Enabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    };
    repository
        .create_bucket(&bucket)
        .await
        .expect("create bucket");
    let storage = LocalFilesystemStore::open(
        directory.path(),
        directory.path().join("tmp"),
        repository.clone(),
    )
    .await
    .expect("local store");

    let first = storage
        .put(put_request(bucket.id, "history.txt", &[b"first-version"]))
        .await
        .expect("put first");
    storage
        .put(put_request(bucket.id, "history.txt", &[b"second-versio"]))
        .await
        .expect("put second");

    std::fs::write(
        payload_path(directory.path(), first.metadata.id),
        b"EDITED-BYTES!",
    )
    .expect("edit the historical payload in place");

    let opened = storage
        .get_version(record_store_storage::GetObjectVersionRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("history.txt").expect("key"),
            version_id: first.metadata.version_id,
            range: None,
        })
        .await
        .expect("open historical version");
    assert!(matches!(
        collect(opened.body).await,
        Err(StorageError::IntegrityMismatch)
    ));
}

/// Completion assembles an object out of parts that were written earlier and
/// may have rotted since. Each part carries the checksum recorded when it was
/// uploaded, so assembly is the moment to check it rather than to trust it.
#[tokio::test]
async fn a_multipart_completion_refuses_a_part_whose_stored_bytes_changed() {
    let (directory, storage, repository, bucket) = store().await;
    let upload = MultipartUpload {
        id: UploadId::new(),
        bucket_id: bucket.id,
        key: ObjectKey::new("assembled.bin").expect("key"),
        content_type: None,
        custom_metadata: BTreeMap::new(),
        object_lock: None,
        initiated_at: Timestamp::now(),
        state: MultipartUploadState::Active,
    };
    repository
        .create_multipart_upload(&upload)
        .await
        .expect("create upload");

    let part = storage
        .put_multipart_part(PutMultipartPartRequest {
            upload_id: upload.id,
            number: PartNumber::new(1).expect("part number"),
            expected_checksum: None,
            body: upload_stream(stream::once(async {
                Ok(Bytes::from_static(b"part-one-bytes"))
            })),
        })
        .await
        .expect("put part");

    std::fs::write(
        payload_path(directory.path(), part.object_id),
        b"part-ONE-bytes",
    )
    .expect("edit the stored part in place");

    let outcome = storage
        .complete_multipart(CompleteMultipartRequest {
            upload,
            parts: vec![part],
        })
        .await;
    assert!(
        outcome.is_err(),
        "assembling an object from a part that no longer matches its checksum must fail"
    );
    assert!(
        matches!(
            storage
                .head(HeadObjectRequest {
                    bucket_id: bucket.id,
                    key: ObjectKey::new("assembled.bin").expect("key"),
                })
                .await,
            Err(StorageError::ObjectNotFound)
        ),
        "a refused completion must not publish a partial object"
    );
}

/// The same guarantee, on an encrypted store. Here the per-chunk authentication
/// tag is what catches the edit, which means it is caught for a ranged read as
/// well — the one case the plaintext path cannot cover.
#[tokio::test]
async fn an_encrypted_payload_detects_an_edit_on_whole_and_ranged_reads() {
    let directory = tempdir().expect("temporary directory");
    let repository = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata/catalog.redb"))
            .await
            .expect("metadata repository"),
    );
    let bucket = Bucket {
        id: BucketId::new(),
        organization_id: OrganizationId::new(),
        name: BucketName::new("encrypted-bucket").expect("bucket name"),
        created_at: Timestamp::now(),
        versioning: VersioningState::Disabled,
        quota: BucketQuota::default(),
        storage_class: None,
        durability_policy: None,
        object_lock: None,
        cors: None,
    };
    repository
        .create_bucket(&bucket)
        .await
        .expect("create bucket");
    let storage = LocalFilesystemStore::open_encrypted(
        directory.path(),
        directory.path().join("tmp"),
        repository.clone(),
        b"an-object-encryption-master-key-32-bytes",
    )
    .await
    .expect("encrypted store");

    let committed = storage
        .put(put_request(bucket.id, "secret.bin", &[b"0123456789"]))
        .await
        .expect("put");
    let path = payload_path(directory.path(), committed.metadata.id);
    let mut bytes = std::fs::read(&path).expect("read ciphertext");
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    std::fs::write(&path, &bytes).expect("flip one ciphertext bit");

    let whole = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("secret.bin").expect("key"),
            range: None,
        })
        .await
        .expect("open");
    assert!(matches!(
        collect(whole.body).await,
        Err(StorageError::IntegrityMismatch)
    ));

    let ranged = storage
        .get(GetObjectRequest {
            bucket_id: bucket.id,
            key: ObjectKey::new("secret.bin").expect("key"),
            range: Some(ByteRange::new(2, 3).expect("range").into()),
        })
        .await
        .expect("open range");
    assert!(
        matches!(
            collect(ranged.body).await,
            Err(StorageError::IntegrityMismatch)
        ),
        "an authenticated payload catches an edit on a ranged read too"
    );
}
