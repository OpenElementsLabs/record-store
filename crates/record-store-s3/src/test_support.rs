//! Shared fixtures for the S3 protocol tests.
//!
//! Signing a request the way a real client does is the only way these tests can
//! exercise the authenticated surface, so the helpers here build genuine SigV4
//! and presigned requests against a throwaway store.

use std::sync::Arc;

use axum::http::header::HeaderName;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, HeaderValue, Method, Request as HttpRequest, Uri, header},
    response::Response,
};
use http_body_util::BodyExt;
use record_store_auth::{Authorizer, SigningCredentialProvider};
use record_store_auth::{CredentialManager, SigningSecret};
use record_store_core::{
    BucketId, ObjectKey, ObjectMetadata, OrganizationId, Timestamp, UploadId, UploadedPart,
    WriteOrigin,
};
use record_store_metadata::RedbMetadataRepository;
use record_store_metadata::{DeleteObjectResult, MetadataRepository};
use record_store_service::{ObjectLockLimits, ServiceLimits, Services};
use record_store_storage::{
    CompleteMultipartRequest, DeleteObjectRequest, DeleteObjectVersionRequest, GetObjectRequest,
    GetObjectResult, GetObjectVersionRequest, HeadObjectRequest, LocalFilesystemStore, ObjectStore,
    PutMultipartPartRequest, PutObjectRequest, PutObjectResult, StorageError, StorageInspection,
    StorageRepairRequest, StorageRepairResult, StorageStatus, VerifyObjectRequest, upload_stream,
};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::sigv4::{aws_encode, calculate_signature, canonical_request};
use crate::{S3State, router};

pub(crate) const TEST_ACCESS_KEY: &str = "root-test-access";
pub(crate) const TEST_SECRET_KEY: &str = "root-test-secret-at-least-sixteen";

/// Builds the S3 surface the way a deployment runs it: with a durable audit
/// trail. Operations that must leave evidence — a governance bypass above all
/// — are refused without one, so a fixture that omitted it would be testing a
/// configuration nothing ships.
pub(crate) async fn test_router() -> (TempDir, Router, Arc<CredentialManager>) {
    let (directory, state, credentials) = test_state().await;
    (directory, router(state), credentials)
}

/// Builds the S3 surface over a durable audit trail, real or fault-injected.
pub(crate) async fn test_router_with_audit(
    audit: Arc<dyn record_store_audit::AuditRepository>,
) -> (TempDir, Router, Arc<CredentialManager>) {
    let (directory, state, credentials) = test_state().await;
    (directory, router(state.with_audit(audit)), credentials)
}

/// Builds the S3 surface over a store the test wraps, to act between two calls
/// a handler makes to it.
pub(crate) async fn test_router_with_storage(
    wrap: impl FnOnce(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore>,
) -> (TempDir, Router) {
    let (directory, state, _credentials) = test_state_with_storage(wrap).await;
    (directory, router(state))
}

async fn test_state() -> (TempDir, S3State, Arc<CredentialManager>) {
    test_state_with_storage(|storage| storage).await
}

async fn test_state_with_storage(
    wrap: impl FnOnce(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore>,
) -> (TempDir, S3State, Arc<CredentialManager>) {
    let directory = tempdir().expect("temporary directory");
    let audit: Arc<dyn record_store_audit::AuditRepository> = Arc::new(
        record_store_audit::RedbAuditRepository::open(directory.path().join("audit.redb"))
            .await
            .expect("audit repository"),
    );
    let metadata_impl = Arc::new(
        RedbMetadataRepository::open(directory.path().join("metadata.redb"))
            .await
            .expect("metadata repository"),
    );
    let metadata: Arc<dyn MetadataRepository> = metadata_impl;
    let storage_impl = Arc::new(
        LocalFilesystemStore::open(
            directory.path().join("data"),
            directory.path().join("data/tmp"),
            Arc::clone(&metadata),
        )
        .await
        .expect("filesystem store"),
    );
    let storage = wrap(storage_impl);
    let services = Services::new_with_audit(
        storage,
        metadata,
        OrganizationId::new(),
        ServiceLimits {
            maximum_concurrent_operations: 16,
            admission_wait_limit_seconds: 5,
            maximum_custom_metadata_entries: 8,
            maximum_custom_metadata_bytes: 1_024,
            object_lock: ObjectLockLimits::default(),
        },
        Arc::clone(&audit),
    );
    let credentials = Arc::new(
        CredentialManager::open(
            directory.path().join("credentials.redb"),
            TEST_ACCESS_KEY,
            TEST_SECRET_KEY,
            Some(b"s3-test-master-key-at-least-32-bytes"),
        )
        .await
        .expect("credential manager"),
    );
    let provider: Arc<dyn SigningCredentialProvider> = credentials.clone();
    let authorizer: Arc<dyn Authorizer> = credentials.clone();
    (
        directory,
        S3State::new(services, provider)
            .with_authorizer(authorizer)
            .with_audit(audit),
        credentials,
    )
}

pub(crate) fn signed_request(
    method: Method,
    uri: &str,
    payload: &[u8],
    extra_headers: &[(&str, &str)],
    access_key: &str,
    secret_key: &str,
    time: Timestamp,
) -> HttpRequest<Body> {
    signed_request_leaving_unsigned(
        method,
        uri,
        payload,
        extra_headers,
        &[],
        access_key,
        secret_key,
        time,
    )
}

/// Signs a request with every header it carries except those named in
/// `unsigned`, which are sent but left out of `SignedHeaders`.
///
/// The signature is genuine over what remains, so a refusal can only come from
/// the server noticing what the signature leaves out, never from a signature
/// that simply fails to match.
#[expect(
    clippy::too_many_arguments,
    reason = "the signing inputs are independent; bundling them would only \
              hide which one a test is varying"
)]
pub(crate) fn signed_request_leaving_unsigned(
    method: Method,
    uri: &str,
    payload: &[u8],
    extra_headers: &[(&str, &str)],
    unsigned: &[&str],
    access_key: &str,
    secret_key: &str,
    time: Timestamp,
) -> HttpRequest<Body> {
    let uri: Uri = uri.parse().expect("request URI");
    let payload_hash = hex::encode(Sha256::digest(payload));
    let timestamp = time.format("%Y%m%dT%H%M%SZ");
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("localhost"));
    headers.insert(
        HeaderName::from_static("x-amz-content-sha256"),
        HeaderValue::from_str(&payload_hash).expect("payload hash header"),
    );
    headers.insert(
        HeaderName::from_static("x-amz-date"),
        HeaderValue::from_str(&timestamp).expect("timestamp header"),
    );
    for (name, value) in extra_headers {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    let mut signed_headers = headers
        .keys()
        .map(|name| name.as_str().to_owned())
        .filter(|name| !unsigned.contains(&name.as_str()))
        .collect::<Vec<_>>();
    signed_headers.sort();
    let payload_hash = headers["x-amz-content-sha256"]
        .to_str()
        .expect("payload hash")
        .to_owned();
    let canonical = canonical_request(&method, &uri, &headers, &signed_headers, payload_hash)
        .expect("canonical request");
    let date = time.format("%Y%m%d");
    let scope = format!("{date}/us-east-1/s3/aws4_request");
    let canonical_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");
    let signature = calculate_signature(
        &SigningSecret::new(secret_key),
        &date,
        "us-east-1",
        "s3",
        string_to_sign.as_bytes(),
    )
    .expect("signature");
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={}, Signature={}",
            signed_headers.join(";"),
            hex::encode(signature)
        ))
        .expect("authorization header"),
    );
    let mut request = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(payload.to_vec()))
        .expect("HTTP request");
    *request.headers_mut() = headers;
    request
}

pub(crate) fn presigned_request(
    method: Method,
    path: &str,
    access_key: &str,
    secret_key: &str,
    time: Timestamp,
    expires: i64,
) -> HttpRequest<Body> {
    let date = time.format("%Y%m%d");
    let timestamp = time.format("%Y%m%dT%H%M%SZ");
    let scope = format!("{date}/us-east-1/s3/aws4_request");
    let credential = format!("{access_key}/{scope}");
    let query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={timestamp}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
        aws_encode(credential.as_bytes(), true)
    );
    let uri: Uri = format!("{path}?{query}").parse().expect("presigned URI");
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("localhost"));
    let canonical = canonical_request(
        &method,
        &uri,
        &headers,
        &["host".into()],
        "UNSIGNED-PAYLOAD".into(),
    )
    .expect("presigned canonical request");
    let canonical_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");
    let signature = calculate_signature(
        &SigningSecret::new(secret_key),
        &date,
        "us-east-1",
        "s3",
        string_to_sign.as_bytes(),
    )
    .expect("presigned signature");
    let uri: Uri = format!("{uri}&X-Amz-Signature={}", hex::encode(signature))
        .parse()
        .expect("signed URI");
    let mut request = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("HTTP request");
    *request.headers_mut() = headers;
    request
}

pub(crate) async fn body_bytes(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes()
        .to_vec()
}

pub(crate) async fn body_text(response: Response) -> String {
    String::from_utf8(body_bytes(response).await).expect("UTF-8 response")
}

pub(crate) fn xml_value<'a>(document: &'a str, element: &str) -> Option<&'a str> {
    let start_tag = format!("<{element}>");
    let end_tag = format!("</{element}>");
    let start = document.find(&start_tag)? + start_tag.len();
    let end = document[start..].find(&end_tag)? + start;
    Some(&document[start..end])
}

/// Sends a signed request and returns the response.
pub(crate) async fn send(
    application: &Router,
    method: Method,
    uri: &str,
    payload: &[u8],
    headers: &[(&str, &str)],
) -> Response {
    application
        .clone()
        .oneshot(signed_request(
            method,
            uri,
            payload,
            headers,
            TEST_ACCESS_KEY,
            TEST_SECRET_KEY,
            Timestamp::now(),
        ))
        .await
        .expect("router responds")
}

/// Creates a bucket through the signed S3 surface.
pub(crate) async fn make_bucket(application: &Router, bucket: &str) {
    let response = send(application, Method::PUT, &format!("/{bucket}"), b"", &[]).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "create bucket {bucket}"
    );
}

/// Stores an object through the signed S3 surface.
pub(crate) async fn put(application: &Router, bucket: &str, key: &str, body: &[u8]) {
    let response = send(
        application,
        Method::PUT,
        &format!("/{bucket}/{key}"),
        body,
        &[],
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "put {bucket}/{key}"
    );
}

/// Creates a bucket with Object Lock enabled for its lifetime.
pub(crate) async fn make_locked_bucket(application: &Router, bucket: &str) {
    let response = send(
        application,
        Method::PUT,
        &format!("/{bucket}"),
        b"",
        &[("x-amz-bucket-object-lock-enabled", "true")],
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "create locked bucket {bucket}"
    );
}

/// Stores an object and returns the version identifier it was published under.
pub(crate) async fn put_returning_version(
    application: &Router,
    bucket: &str,
    key: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> String {
    let response = send(
        application,
        Method::PUT,
        &format!("/{bucket}/{key}"),
        body,
        headers,
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "put {bucket}/{key}"
    );
    response_header(&response, "x-amz-version-id").expect("a versioned put reports its version")
}

/// Reads one response header as a string.
pub(crate) fn response_header(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// A store that overwrites the key being read immediately before opening it.
///
/// That is the moment an overwrite does the most harm: after anything the
/// handler looked up about the object, and before the bytes are chosen. Doing it
/// inside the read makes the interleaving certain instead of likely.
pub(crate) struct OverwriteBeforeRead {
    inner: Arc<dyn ObjectStore>,
    replacement: std::sync::Mutex<Option<&'static [u8]>>,
}

impl OverwriteBeforeRead {
    pub(crate) fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            replacement: std::sync::Mutex::new(None),
        }
    }

    /// Makes the next read find this body written just before it.
    pub(crate) fn arm(&self, body: &'static [u8]) {
        *self.replacement.lock().expect("replacement") = Some(body);
    }

    async fn overwrite(&self, bucket_id: BucketId, key: &ObjectKey) {
        let Some(body) = self.replacement.lock().expect("replacement").take() else {
            return;
        };
        self.inner
            .put(PutObjectRequest {
                bucket_id,
                key: key.clone(),
                content_type: None,
                custom_metadata: Default::default(),
                expected_checksum: None,
                object_lock: None,
                origin: WriteOrigin::Direct,
                body: upload_stream(futures_util::stream::once(async move {
                    Ok(bytes::Bytes::from_static(body))
                })),
            })
            .await
            .expect("overwrite");
    }
}

#[async_trait::async_trait]
impl ObjectStore for OverwriteBeforeRead {
    async fn get(&self, request: GetObjectRequest) -> Result<GetObjectResult, StorageError> {
        self.overwrite(request.bucket_id, &request.key).await;
        self.inner.get(request).await
    }

    async fn get_version(
        &self,
        request: GetObjectVersionRequest,
    ) -> Result<GetObjectResult, StorageError> {
        self.overwrite(request.bucket_id, &request.key).await;
        self.inner.get_version(request).await
    }

    async fn put(&self, request: PutObjectRequest) -> Result<PutObjectResult, StorageError> {
        self.inner.put(request).await
    }

    async fn put_multipart_part(
        &self,
        request: PutMultipartPartRequest,
    ) -> Result<UploadedPart, StorageError> {
        self.inner.put_multipart_part(request).await
    }

    async fn complete_multipart(
        &self,
        request: CompleteMultipartRequest,
    ) -> Result<PutObjectResult, StorageError> {
        self.inner.complete_multipart(request).await
    }

    async fn abort_multipart(&self, id: UploadId) -> Result<(), StorageError> {
        self.inner.abort_multipart(id).await
    }

    async fn head(&self, request: HeadObjectRequest) -> Result<ObjectMetadata, StorageError> {
        self.inner.head(request).await
    }

    async fn delete(
        &self,
        request: DeleteObjectRequest,
    ) -> Result<DeleteObjectResult, StorageError> {
        self.inner.delete(request).await
    }

    async fn delete_version(
        &self,
        request: DeleteObjectVersionRequest,
    ) -> Result<(), StorageError> {
        self.inner.delete_version(request).await
    }

    async fn verify(&self, request: VerifyObjectRequest) -> Result<ObjectMetadata, StorageError> {
        self.inner.verify(request).await
    }

    async fn status(&self) -> Result<StorageStatus, StorageError> {
        self.inner.status().await
    }

    async fn check_ready(&self) -> Result<(), StorageError> {
        self.inner.check_ready().await
    }

    async fn inspect(&self, maximum_entries: usize) -> Result<StorageInspection, StorageError> {
        self.inner.inspect(maximum_entries).await
    }

    async fn repair(
        &self,
        request: StorageRepairRequest,
    ) -> Result<StorageRepairResult, StorageError> {
        self.inner.repair(request).await
    }

    async fn cleanup_pending(
        &self,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<usize, StorageError> {
        self.inner.cleanup_pending(limit, cancellation).await
    }
}
