//! Durable storage events, signed webhook subscriptions, and bounded delivery.

use std::{collections::BTreeMap, net::IpAddr, path::Path, sync::Arc, time::Duration};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use record_store_core::{
    DEFAULT_CACHE_BYTES, EventId, MutationEvent, SignedDuration, Timestamp, VersionId, WebhookId,
    open_database_with_cache,
};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use reqwest::{Client, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;
use tokio::{net::lookup_host, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

const EVENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("storage_events_v1");
const SUBSCRIPTIONS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("webhook_subscriptions_v1");
const PENDING: TableDefinition<&[u8], &[u8]> = TableDefinition::new("webhook_pending_v1");
const DELIVERY_LOGS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("webhook_delivery_logs_v1");
/// Time-ordered index over stored events.
///
/// Event identifiers are random, so the primary table cannot answer "the most
/// recent events" without a full scan. This index makes that a bounded range
/// read instead.
const EVENTS_BY_TIME: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("storage_events_by_time_v1");
/// How far this node's outbox has drained the catalog's event journal.
///
/// Advanced in the same transaction that inserts the events and enqueues their
/// deliveries, so the transfer from journal to outbox is all-or-nothing: an
/// interrupted drain replays from here and cannot double-enqueue what it
/// already committed.
const JOURNAL_WATERMARK: TableDefinition<&str, u64> =
    TableDefinition::new("event_journal_watermark_v1");
const LAST_DRAINED_SEQUENCE: &str = "last_drained_sequence";
const MAX_ERROR_SUMMARY: usize = 512;

/// Builds an index key that sorts by time and then by identifier.
///
/// The sign bit is flipped so byte ordering matches numeric ordering for
/// timestamps on both sides of the epoch.
fn event_time_key(time: Timestamp, id: EventId) -> Vec<u8> {
    let mut key = Vec::with_capacity(24);
    key.extend_from_slice(&((time.unix_millis() as u64) ^ (1_u64 << 63)).to_be_bytes());
    key.extend_from_slice(id.as_uuid().as_bytes());
    key
}

/// Builds the exclusive upper bound for a time filter.
fn upper_time_key(time: Timestamp) -> Vec<u8> {
    let mut key = event_time_key(time, EventId::from_uuid(Uuid::max()));
    key.push(0);
    key
}

/// Stable storage-event names intended for integrations.
///
/// Defined in the core domain crate because the catalog records the intent to
/// publish inside the transaction that commits the mutation, and the catalog
/// must not depend on this crate to do it.
pub use record_store_core::StorageEventType;

/// Filesystem-independent event envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageEvent {
    pub id: EventId,
    #[serde(rename = "type")]
    pub event_type: StorageEventType,
    pub time: Timestamp,
    pub bucket: String,
    pub object: Option<String>,
    pub version_id: Option<VersionId>,
    pub size: Option<u64>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl StorageEvent {
    #[must_use]
    pub fn new(event_type: StorageEventType, bucket: impl Into<String>) -> Self {
        Self {
            id: EventId::new(),
            event_type,
            time: Timestamp::now(),
            bucket: bucket.into(),
            object: None,
            version_id: None,
            size: None,
            metadata: BTreeMap::new(),
        }
    }

    /// Builds the event a journalled mutation owes.
    ///
    /// The identifier comes from the journal rather than being generated here,
    /// so a drain that is interrupted and replayed publishes the same event
    /// rather than a duplicate under a new identity.
    #[must_use]
    pub fn from_journal(journalled: &MutationEvent) -> Self {
        Self {
            id: journalled.event_id,
            event_type: journalled.event_type,
            time: journalled.occurred_at,
            bucket: journalled.bucket.clone(),
            object: journalled.key.clone(),
            version_id: journalled.version_id,
            size: journalled.size,
            metadata: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn object(
        mut self,
        key: impl Into<String>,
        version_id: Option<VersionId>,
        size: Option<u64>,
    ) -> Self {
        self.object = Some(key.into());
        self.version_id = version_id;
        self.size = size;
        self
    }
}

/// Persisted webhook routing configuration. The signing secret is deliberately absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookSubscription {
    pub id: WebhookId,
    pub target_url: String,
    pub event_types: Vec<StorageEventType>,
    pub bucket_filter: Option<String>,
    pub object_prefix_filter: Option<String>,
    pub enabled: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Subscription returned at creation time with its one-time signing secret.
#[derive(Debug, Serialize)]
pub struct CreatedWebhook {
    pub subscription: WebhookSubscription,
    pub signing_secret: String,
}

/// Bounded delivery-attempt record without arbitrary response bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDeliveryLog {
    pub id: Uuid,
    pub event_id: EventId,
    pub webhook_id: WebhookId,
    pub attempt: u32,
    pub http_status: Option<u16>,
    pub timestamp: Timestamp,
    pub success: bool,
    pub error_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSecret {
    format_version: u8,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredWebhook {
    subscription: WebhookSubscription,
    encrypted_secret: EncryptedSecret,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingDelivery {
    event_id: EventId,
    webhook_id: WebhookId,
    attempts: u32,
    next_attempt_at: Timestamp,
}

/// Validated subscription input.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateWebhookRequest {
    pub target_url: String,
    pub event_types: Vec<StorageEventType>,
    pub bucket_filter: Option<String>,
    pub object_prefix_filter: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

const fn enabled_by_default() -> bool {
    true
}

/// Delivery and SSRF controls for one node.
#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub allow_http: bool,
    pub allow_private_networks: bool,
    pub request_timeout: Duration,
    pub maximum_attempts: u32,
    pub poll_interval: Duration,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            allow_http: false,
            allow_private_networks: false,
            request_timeout: Duration::from_secs(10),
            maximum_attempts: 6,
            poll_interval: Duration::from_secs(2),
        }
    }
}

/// Storage-event interface used by request services and future exporters.
/// Bounded storage-event query, newest first.
#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    /// Inclusive lower time bound.
    pub since: Option<Timestamp>,
    /// Inclusive upper time bound.
    pub until: Option<Timestamp>,
    /// Exact bucket name filter.
    pub bucket: Option<String>,
    /// Exact event-type filter.
    pub event_type: Option<StorageEventType>,
    /// Object-key prefix filter.
    pub object_prefix: Option<String>,
    /// Cursor from a previous page.
    pub after: Option<(Timestamp, EventId)>,
    /// Maximum events returned.
    pub limit: usize,
}

/// A bounded page of storage events.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    /// Events ordered newest first.
    pub events: Vec<StorageEvent>,
    /// Cursor for the next page, when more events match.
    pub next: Option<(Timestamp, EventId)>,
}

#[async_trait]
pub trait EventRepository: Send + Sync {
    async fn publish(&self, event: &StorageEvent) -> Result<(), EventError>;
    /// Returns the last journal sequence this outbox has taken.
    ///
    /// Zero means it has taken nothing; the catalog allocates sequences from
    /// one.
    async fn drained_through(&self) -> Result<u64, EventError>;
    /// Takes a contiguous run of journalled events into the outbox.
    ///
    /// Events at or below the current watermark are skipped, so replaying an
    /// interrupted drain is safe. Returns the sequence the outbox has now
    /// taken, which is what the catalog may prune up to.
    async fn drain_journal(&self, events: &[MutationEvent]) -> Result<u64, EventError>;
    /// Returns recent storage events, newest first.
    ///
    /// Storage events describe what happened to data. They are deliberately kept
    /// separate from the audit trail, which describes who asked for it.
    async fn list_events(&self, query: EventQuery) -> Result<EventPage, EventError>;
    async fn create_webhook(
        &self,
        request: CreateWebhookRequest,
    ) -> Result<CreatedWebhook, EventError>;
    async fn list_webhooks(&self) -> Result<Vec<WebhookSubscription>, EventError>;
    async fn set_webhook_enabled(
        &self,
        id: WebhookId,
        enabled: bool,
    ) -> Result<WebhookSubscription, EventError>;
    async fn delete_webhook(&self, id: WebhookId) -> Result<(), EventError>;
    async fn list_delivery_logs(&self, limit: usize)
    -> Result<Vec<WebhookDeliveryLog>, EventError>;
    /// Attempts up to `limit` due deliveries, one at a time, and returns how
    /// many it attempted. Once `cancellation` fires it starts no further one;
    /// those not attempted stay pending for a later pass.
    async fn deliver_due(
        &self,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<usize, EventError>;
    async fn check_ready(&self) -> Result<(), EventError>;
}

/// Redb-backed event outbox and webhook delivery repository.
pub struct RedbEventRepository {
    database: Arc<Database>,
    cipher: Option<Aes256Gcm>,
    config: WebhookConfig,
}

struct ValidatedTarget {
    url: Url,
    host: String,
    addresses: Vec<std::net::SocketAddr>,
}

impl RedbEventRepository {
    pub async fn open(
        path: impl AsRef<Path>,
        master_key: Option<&[u8]>,
        config: WebhookConfig,
    ) -> Result<Self, EventError> {
        Self::open_with_cache(path, master_key, config, DEFAULT_CACHE_BYTES).await
    }

    /// Opens the journal with at most `cache_bytes` of page cache.
    pub async fn open_with_cache(
        path: impl AsRef<Path>,
        master_key: Option<&[u8]>,
        config: WebhookConfig,
        cache_bytes: usize,
    ) -> Result<Self, EventError> {
        if let Some(parent) = path.as_ref().parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(EventError::Directory)?;
        }
        let path = path.as_ref().to_owned();
        let database = tokio::task::spawn_blocking(move || {
            open_database_with_cache(path, cache_bytes).map_err(database_error)
        })
        .await??;
        let database = Arc::new(database);
        let db = Arc::clone(&database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            {
                write.open_table(EVENTS).map_err(database_error)?;
            }
            {
                write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
            }
            {
                write.open_table(PENDING).map_err(database_error)?;
            }
            {
                write.open_table(DELIVERY_LOGS).map_err(database_error)?;
            }
            {
                write.open_table(EVENTS_BY_TIME).map_err(database_error)?;
            }
            {
                write
                    .open_table(JOURNAL_WATERMARK)
                    .map_err(database_error)?;
            }
            write.commit().map_err(database_error)
        })
        .await??;
        if master_key.is_none() {
            let db = Arc::clone(&database);
            let has_subscriptions = tokio::task::spawn_blocking(move || {
                let read = db.begin_read().map_err(database_error)?;
                let table = read.open_table(SUBSCRIPTIONS).map_err(database_error)?;
                Ok::<_, EventError>(table.iter().map_err(database_error)?.next().is_some())
            })
            .await??;
            if has_subscriptions {
                return Err(EventError::MasterKeyRequired);
            }
        }
        let cipher = master_key.map(derive_cipher).transpose()?;
        Ok(Self {
            database,
            cipher,
            config,
        })
    }

    async fn deliver_one(&self, pending: PendingDelivery) -> Result<(), EventError> {
        let (event, subscription) = self
            .load_delivery(pending.event_id, pending.webhook_id)
            .await?;
        let Some(subscription) = subscription else {
            return self
                .remove_pending(pending.event_id, pending.webhook_id)
                .await;
        };
        if !subscription.subscription.enabled {
            return self
                .remove_pending(pending.event_id, pending.webhook_id)
                .await;
        }
        let event = event.ok_or(EventError::InconsistentState)?;
        let target = self
            .validate_target(&subscription.subscription.target_url)
            .await?;
        let client = Client::builder()
            .timeout(self.config.request_timeout)
            .redirect(Policy::none())
            .resolve_to_addrs(&target.host, &target.addresses)
            .build()
            .map_err(EventError::HttpClient)?;
        let secret = self.decrypt_secret(&subscription.encrypted_secret)?;
        let payload = serde_json::to_vec(&event)?;
        let mut signer =
            <Hmac<Sha256> as KeyInit>::new_from_slice(&secret).map_err(|_| EventError::Crypto)?;
        signer.update(&payload);
        let signature = format!("sha256={}", hex::encode(signer.finalize().into_bytes()));
        let attempt = pending.attempts.saturating_add(1);
        let response = client
            .post(target.url)
            .header("content-type", "application/json")
            .header("x-record-store-event-id", event.id.to_string())
            .header("x-record-store-event-type", event.event_type.as_str())
            .header("x-record-store-event-time", event.time.to_rfc3339())
            .header("x-record-store-signature", signature)
            .body(payload)
            .send()
            .await;
        let (status, success, summary) = match response {
            Ok(response) => {
                let status = response.status();
                (
                    Some(status.as_u16()),
                    status.is_success(),
                    (!status.is_success())
                        .then(|| format!("webhook returned HTTP {}", status.as_u16())),
                )
            }
            Err(error) => (None, false, Some(error.to_string())),
        };
        self.record_attempt(pending, attempt, status, success, summary)
            .await
    }

    async fn validate_target(&self, target: &str) -> Result<ValidatedTarget, EventError> {
        let url = Url::parse(target).map_err(|_| EventError::InvalidTarget)?;
        let allowed_scheme =
            url.scheme() == "https" || (self.config.allow_http && url.scheme() == "http");
        if !allowed_scheme
            || url.username() != ""
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(EventError::InvalidTarget);
        }
        let host = url.host_str().ok_or(EventError::InvalidTarget)?.to_owned();
        let port = url
            .port_or_known_default()
            .ok_or(EventError::InvalidTarget)?;
        let addresses: Vec<_> = lookup_host((host.as_str(), port))
            .await
            .map_err(EventError::ResolveTarget)?
            .collect();
        if addresses.is_empty() {
            return Err(EventError::InvalidTarget);
        }
        if !self.config.allow_private_networks {
            for address in &addresses {
                if !is_public_ip(address.ip()) {
                    return Err(EventError::PrivateTarget);
                }
            }
        }
        Ok(ValidatedTarget {
            url,
            host,
            addresses,
        })
    }

    fn encrypt_secret(&self, secret: &[u8]) -> Result<EncryptedSecret, EventError> {
        let cipher = self.cipher.as_ref().ok_or(EventError::MasterKeyRequired)?;
        let mut nonce = [0_u8; 12];
        getrandom::fill(&mut nonce).map_err(|_| EventError::Crypto)?;
        let ciphertext = cipher
            .encrypt(&Nonce::from(nonce), secret)
            .map_err(|_| EventError::Crypto)?;
        Ok(EncryptedSecret {
            format_version: 1,
            nonce: nonce.to_vec(),
            ciphertext,
        })
    }

    fn decrypt_secret(&self, encrypted: &EncryptedSecret) -> Result<Vec<u8>, EventError> {
        if encrypted.format_version != 1 || encrypted.nonce.len() != 12 {
            return Err(EventError::UnsupportedSecretFormat);
        }
        let cipher = self.cipher.as_ref().ok_or(EventError::MasterKeyRequired)?;
        // Length is checked above, so this conversion restates the same
        // contract rather than introducing a new failure mode.
        let nonce: [u8; 12] = encrypted
            .nonce
            .as_slice()
            .try_into()
            .map_err(|_| EventError::UnsupportedSecretFormat)?;
        cipher
            .decrypt(&Nonce::from(nonce), encrypted.ciphertext.as_ref())
            .map_err(|_| EventError::Crypto)
    }

    async fn load_delivery(
        &self,
        event_id: EventId,
        webhook_id: WebhookId,
    ) -> Result<(Option<StorageEvent>, Option<StoredWebhook>), EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let events = read.open_table(EVENTS).map_err(database_error)?;
            let subscriptions = read.open_table(SUBSCRIPTIONS).map_err(database_error)?;
            Ok((
                decode(
                    events
                        .get(event_id.as_uuid().as_bytes().as_slice())
                        .map_err(database_error)?,
                )?,
                decode(
                    subscriptions
                        .get(webhook_id.as_uuid().as_bytes().as_slice())
                        .map_err(database_error)?,
                )?,
            ))
        })
        .await?
    }

    async fn remove_pending(
        &self,
        event_id: EventId,
        webhook_id: WebhookId,
    ) -> Result<(), EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            {
                write
                    .open_table(PENDING)
                    .map_err(database_error)?
                    .remove(pending_key(event_id, webhook_id).as_slice())
                    .map_err(database_error)?;
            }
            write.commit().map_err(database_error)
        })
        .await?
    }

    async fn record_attempt(
        &self,
        pending: PendingDelivery,
        attempt: u32,
        status: Option<u16>,
        success: bool,
        summary: Option<String>,
    ) -> Result<(), EventError> {
        let db = Arc::clone(&self.database);
        let maximum_attempts = self.config.maximum_attempts;
        tokio::task::spawn_blocking(move || {
            let now = Timestamp::now();
            let log = WebhookDeliveryLog {
                id: Uuid::new_v4(),
                event_id: pending.event_id,
                webhook_id: pending.webhook_id,
                attempt,
                http_status: status,
                timestamp: now,
                success,
                error_summary: summary.map(|value| bounded(&value, MAX_ERROR_SUMMARY)),
            };
            let write = db.begin_write().map_err(database_error)?;
            {
                let mut logs = write.open_table(DELIVERY_LOGS).map_err(database_error)?;
                let bytes = serde_json::to_vec(&log)?;
                logs.insert(ordered_key(now, log.id).as_slice(), bytes.as_slice())
                    .map_err(database_error)?;
            }
            {
                let mut queue = write.open_table(PENDING).map_err(database_error)?;
                let key = pending_key(pending.event_id, pending.webhook_id);
                if success || attempt >= maximum_attempts {
                    queue.remove(key.as_slice()).map_err(database_error)?;
                } else {
                    let delay_seconds = 2_u64.saturating_pow(attempt.min(10));
                    let jitter = u64::from(pending.event_id.as_uuid().as_bytes()[0]) % 3;
                    let updated = PendingDelivery {
                        attempts: attempt,
                        next_attempt_at: now
                            + SignedDuration::from_secs(
                                i64::try_from(delay_seconds + jitter).unwrap_or(i64::MAX),
                            ),
                        ..pending
                    };
                    let bytes = serde_json::to_vec(&updated)?;
                    queue
                        .insert(key.as_slice(), bytes.as_slice())
                        .map_err(database_error)?;
                }
            }
            write.commit().map_err(database_error)
        })
        .await?
    }
}

/// Records one event and enqueues its deliveries inside an open transaction.
///
/// Shared by direct publication and by draining the catalog's journal so the
/// two cannot drift on which subscriptions match or what a pending row holds.
fn insert_event_tx(write: &redb::WriteTransaction, event: &StorageEvent) -> Result<(), EventError> {
    let mut matching = Vec::new();
    {
        let subscriptions = write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
        for item in subscriptions.iter().map_err(database_error)? {
            let (_, value) = item.map_err(database_error)?;
            let subscription: StoredWebhook = serde_json::from_slice(value.value())?;
            let subscription = subscription.subscription;
            if subscription.enabled
                && subscription.event_types.contains(&event.event_type)
                && subscription
                    .bucket_filter
                    .as_ref()
                    .is_none_or(|bucket| bucket == &event.bucket)
                && subscription
                    .object_prefix_filter
                    .as_ref()
                    .is_none_or(|prefix| {
                        event
                            .object
                            .as_ref()
                            .is_some_and(|key| key.starts_with(prefix))
                    })
            {
                matching.push(subscription.id);
            }
        }
    }
    {
        let mut events = write.open_table(EVENTS).map_err(database_error)?;
        let bytes = serde_json::to_vec(event)?;
        events
            .insert(event.id.as_uuid().as_bytes().as_slice(), bytes.as_slice())
            .map_err(database_error)?;
    }
    {
        let mut index = write.open_table(EVENTS_BY_TIME).map_err(database_error)?;
        index
            .insert(
                event_time_key(event.time, event.id).as_slice(),
                event.id.as_uuid().as_bytes().as_slice(),
            )
            .map_err(database_error)?;
    }
    {
        let mut queue = write.open_table(PENDING).map_err(database_error)?;
        for webhook_id in matching {
            let pending = PendingDelivery {
                event_id: event.id,
                webhook_id,
                attempts: 0,
                next_attempt_at: Timestamp::now(),
            };
            let bytes = serde_json::to_vec(&pending)?;
            queue
                .insert(
                    pending_key(event.id, webhook_id).as_slice(),
                    bytes.as_slice(),
                )
                .map_err(database_error)?;
        }
    }
    Ok(())
}

#[async_trait]
impl EventRepository for RedbEventRepository {
    async fn publish(&self, event: &StorageEvent) -> Result<(), EventError> {
        let db = Arc::clone(&self.database);
        let event = event.clone();
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            insert_event_tx(&write, &event)?;
            write.commit().map_err(database_error)
        })
        .await?
    }

    async fn drained_through(&self) -> Result<u64, EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let table = read.open_table(JOURNAL_WATERMARK).map_err(database_error)?;
            Ok(table
                .get(LAST_DRAINED_SEQUENCE)
                .map_err(database_error)?
                .map_or(0, |value| value.value()))
        })
        .await?
    }

    async fn drain_journal(&self, events: &[MutationEvent]) -> Result<u64, EventError> {
        let db = Arc::clone(&self.database);
        let events = events.to_vec();
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            let mut watermark = {
                let table = write
                    .open_table(JOURNAL_WATERMARK)
                    .map_err(database_error)?;
                table
                    .get(LAST_DRAINED_SEQUENCE)
                    .map_err(database_error)?
                    .map_or(0, |value| value.value())
            };
            for journalled in &events {
                // Skipping what is already taken is what makes a replayed
                // drain harmless: the same rows arrive again after a crash
                // that happened before the watermark moved.
                if journalled.sequence <= watermark {
                    continue;
                }
                insert_event_tx(&write, &StorageEvent::from_journal(journalled))?;
                watermark = journalled.sequence;
            }
            {
                let mut table = write
                    .open_table(JOURNAL_WATERMARK)
                    .map_err(database_error)?;
                table
                    .insert(LAST_DRAINED_SEQUENCE, &watermark)
                    .map_err(database_error)?;
            }
            write.commit().map_err(database_error)?;
            Ok(watermark)
        })
        .await?
    }

    async fn list_events(&self, query: EventQuery) -> Result<EventPage, EventError> {
        let limit = query.limit.clamp(1, 1_000);
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let index = read.open_table(EVENTS_BY_TIME).map_err(database_error)?;
            let events = read.open_table(EVENTS).map_err(database_error)?;
            // The index is scanned in reverse so the newest events come first
            // without loading the whole history.
            let upper = match query.after {
                Some((time, id)) => event_time_key(time, id),
                None => query
                    .until
                    .map_or_else(|| vec![u8::MAX; 24], upper_time_key),
            };
            let lower = query.since.map_or_else(Vec::new, |since| {
                event_time_key(since, EventId::from_uuid(Uuid::nil()))
            });
            let mut page = EventPage::default();
            for item in index
                .range(lower.as_slice()..upper.as_slice())
                .map_err(database_error)?
                .rev()
            {
                let (_, value) = item.map_err(database_error)?;
                let Some(stored) = events.get(value.value()).map_err(database_error)? else {
                    continue;
                };
                let event: StorageEvent = serde_json::from_slice(stored.value())?;
                if query
                    .bucket
                    .as_ref()
                    .is_some_and(|bucket| bucket != &event.bucket)
                    || query
                        .event_type
                        .is_some_and(|kind| kind != event.event_type)
                    || query.object_prefix.as_ref().is_some_and(|prefix| {
                        event
                            .object
                            .as_ref()
                            .is_none_or(|key| !key.starts_with(prefix))
                    })
                {
                    continue;
                }
                if page.events.len() == limit {
                    // Another matching event exists, so there is a next page.
                    // The cursor names the last event returned: the next scan's
                    // upper bound is exclusive, so naming this unreturned event
                    // instead would skip it -- one lost event per page.
                    if let Some(last) = page.events.last() {
                        page.next = Some((last.time, last.id));
                    }
                    break;
                }
                page.events.push(event);
            }
            Ok(page)
        })
        .await?
    }

    async fn create_webhook(
        &self,
        request: CreateWebhookRequest,
    ) -> Result<CreatedWebhook, EventError> {
        self.validate_target(&request.target_url).await?;
        if request.event_types.is_empty()
            || request.event_types.len() > 32
            || request
                .object_prefix_filter
                .as_ref()
                .is_some_and(|prefix| prefix.len() > 1024)
            || request
                .bucket_filter
                .as_ref()
                .is_some_and(|bucket| bucket.is_empty() || bucket.len() > 255)
        {
            return Err(EventError::InvalidSubscription);
        }
        let mut raw_secret = [0_u8; 32];
        getrandom::fill(&mut raw_secret).map_err(|_| EventError::Crypto)?;
        let signing_secret = URL_SAFE_NO_PAD.encode(raw_secret);
        let encrypted_secret = self.encrypt_secret(signing_secret.as_bytes())?;
        let now = Timestamp::now();
        let subscription = WebhookSubscription {
            id: WebhookId::new(),
            target_url: request.target_url,
            event_types: request.event_types,
            bucket_filter: request.bucket_filter,
            object_prefix_filter: request.object_prefix_filter,
            enabled: request.enabled,
            created_at: now,
            updated_at: now,
        };
        let db = Arc::clone(&self.database);
        let stored = StoredWebhook {
            subscription: subscription.clone(),
            encrypted_secret,
        };
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            {
                let mut table = write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
                let bytes = serde_json::to_vec(&stored)?;
                table
                    .insert(
                        stored.subscription.id.as_uuid().as_bytes().as_slice(),
                        bytes.as_slice(),
                    )
                    .map_err(database_error)?;
            }
            write.commit().map_err(database_error)
        })
        .await??;
        Ok(CreatedWebhook {
            subscription,
            signing_secret,
        })
    }

    async fn list_webhooks(&self) -> Result<Vec<WebhookSubscription>, EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let table = read.open_table(SUBSCRIPTIONS).map_err(database_error)?;
            let mut out = Vec::new();
            for item in table.iter().map_err(database_error)? {
                let (_, value) = item.map_err(database_error)?;
                out.push(serde_json::from_slice::<StoredWebhook>(value.value())?.subscription);
            }
            Ok(out)
        })
        .await?
    }

    async fn set_webhook_enabled(
        &self,
        id: WebhookId,
        enabled: bool,
    ) -> Result<WebhookSubscription, EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            let mut stored: StoredWebhook = {
                let table = write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
                decode(
                    table
                        .get(id.as_uuid().as_bytes().as_slice())
                        .map_err(database_error)?,
                )?
                .ok_or(EventError::WebhookNotFound)?
            };
            stored.subscription.enabled = enabled;
            stored.subscription.updated_at = Timestamp::now();
            {
                let mut table = write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
                let bytes = serde_json::to_vec(&stored)?;
                table
                    .insert(id.as_uuid().as_bytes().as_slice(), bytes.as_slice())
                    .map_err(database_error)?;
            }
            write.commit().map_err(database_error)?;
            Ok(stored.subscription)
        })
        .await?
    }

    async fn delete_webhook(&self, id: WebhookId) -> Result<(), EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            {
                let mut table = write.open_table(SUBSCRIPTIONS).map_err(database_error)?;
                if table
                    .remove(id.as_uuid().as_bytes().as_slice())
                    .map_err(database_error)?
                    .is_none()
                {
                    return Err(EventError::WebhookNotFound);
                }
            }
            {
                let mut queue = write.open_table(PENDING).map_err(database_error)?;
                let mut keys = Vec::new();
                for item in queue.iter().map_err(database_error)? {
                    let (key, value) = item.map_err(database_error)?;
                    let pending: PendingDelivery = serde_json::from_slice(value.value())?;
                    if pending.webhook_id == id {
                        keys.push(key.value().to_vec());
                    }
                }
                for key in keys {
                    queue.remove(key.as_slice()).map_err(database_error)?;
                }
            }
            write.commit().map_err(database_error)
        })
        .await?
    }

    async fn list_delivery_logs(
        &self,
        limit: usize,
    ) -> Result<Vec<WebhookDeliveryLog>, EventError> {
        if limit == 0 || limit > 1_000 {
            return Err(EventError::InvalidLimit);
        }
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let table = read.open_table(DELIVERY_LOGS).map_err(database_error)?;
            let mut out = Vec::with_capacity(limit);
            for item in table.iter().map_err(database_error)?.rev().take(limit) {
                let (_, value) = item.map_err(database_error)?;
                out.push(serde_json::from_slice(value.value())?);
            }
            Ok(out)
        })
        .await?
    }

    async fn deliver_due(
        &self,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<usize, EventError> {
        let db = Arc::clone(&self.database);
        let due = tokio::task::spawn_blocking(move || {
            let read = db.begin_read().map_err(database_error)?;
            let table = read.open_table(PENDING).map_err(database_error)?;
            let now = Timestamp::now();
            let mut out = Vec::new();
            for item in table.iter().map_err(database_error)? {
                let (_, value) = item.map_err(database_error)?;
                let pending: PendingDelivery = serde_json::from_slice(value.value())?;
                if pending.next_attempt_at <= now {
                    out.push(pending);
                    if out.len() == limit.min(1_000) {
                        break;
                    }
                }
            }
            Ok::<_, EventError>(out)
        })
        .await??;
        let mut count = 0;
        for pending in due {
            if cancellation.is_cancelled() {
                break;
            }
            count += 1;
            if let Err(error) = self.deliver_one(pending.clone()).await {
                warn!(event_id = %pending.event_id, webhook_id = %pending.webhook_id, %error, "webhook delivery attempt failed before HTTP dispatch");
                self.record_attempt(
                    pending.clone(),
                    pending.attempts.saturating_add(1),
                    None,
                    false,
                    Some(error.to_string()),
                )
                .await?;
            }
        }
        Ok(count)
    }

    async fn check_ready(&self) -> Result<(), EventError> {
        let db = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = db.begin_write().map_err(database_error)?;
            {
                write.open_table(EVENTS).map_err(database_error)?;
            }
            write.commit().map_err(database_error)
        })
        .await?
    }
}

/// Supervised, cancellation-aware webhook delivery loop.
#[derive(Clone)]
pub struct WebhookWorker {
    repository: Arc<dyn EventRepository>,
    poll_interval: Duration,
}

impl WebhookWorker {
    #[must_use]
    pub fn new(repository: Arc<dyn EventRepository>, poll_interval: Duration) -> Self {
        Self {
            repository,
            poll_interval,
        }
    }

    pub async fn run(self, cancellation: CancellationToken) -> Result<(), EventError> {
        let mut interval = tokio::time::interval(self.poll_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        info!("webhook delivery worker started");
        loop {
            tokio::select! { () = cancellation.cancelled() => { info!("webhook delivery worker stopped"); return Ok(()); }, _ = interval.tick() => { match self.repository.deliver_due(100, &cancellation).await { Ok(delivered) if delivered > 0 => info!(delivered, "processed webhook deliveries"), Ok(_) => {}, Err(error) => error!(%error, "webhook delivery scan failed"), } } }
        }
    }
}

#[derive(Debug, Error)]
pub enum EventError {
    #[error("failed to prepare event storage: {0}")]
    Directory(#[source] std::io::Error),
    #[error("event database operation failed: {0}")]
    Database(String),
    #[error("event encoding failed: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("event storage task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("webhook target is invalid or disallowed")]
    InvalidTarget,
    #[error("webhook target resolves to a private or special-use address")]
    PrivateTarget,
    #[error("failed to resolve webhook target: {0}")]
    ResolveTarget(#[source] std::io::Error),
    #[error("webhook subscription is invalid")]
    InvalidSubscription,
    #[error("webhook was not found")]
    WebhookNotFound,
    #[error("webhook delivery limit must be between 1 and 1000")]
    InvalidLimit,
    #[error("a master key is required for webhook signing secrets")]
    MasterKeyRequired,
    #[error("webhook signing-secret encryption failed")]
    Crypto,
    #[error("webhook signing-secret format is unsupported")]
    UnsupportedSecretFormat,
    #[error("webhook database contains inconsistent delivery state")]
    InconsistentState,
    #[error("failed to build webhook HTTP client: {0}")]
    HttpClient(#[source] reqwest::Error),
}

fn derive_cipher(master_key: &[u8]) -> Result<Aes256Gcm, EventError> {
    let hkdf = Hkdf::<Sha256>::new(Some(b"record-store-webhook-secrets-v1"), master_key);
    let mut key = [0_u8; 32];
    hkdf.expand(b"aes-256-gcm", &mut key)
        .map_err(|_| EventError::Crypto)?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| EventError::Crypto)
}
fn database_error(error: impl std::fmt::Display) -> EventError {
    EventError::Database(error.to_string())
}
fn decode<T: for<'de> Deserialize<'de>>(
    value: Option<redb::AccessGuard<&[u8]>>,
) -> Result<Option<T>, EventError> {
    value
        .map(|value| serde_json::from_slice(value.value()).map_err(EventError::from))
        .transpose()
}
fn pending_key(event_id: EventId, webhook_id: WebhookId) -> Vec<u8> {
    let mut key = event_id.as_uuid().as_bytes().to_vec();
    key.extend_from_slice(webhook_id.as_uuid().as_bytes());
    key
}
fn ordered_key(timestamp: Timestamp, id: Uuid) -> Vec<u8> {
    let encoded = timestamp.unix_millis() as u64 ^ (1_u64 << 63);
    let mut key = encoded.to_be_bytes().to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}
fn bounded(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 224)
        }
        IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| !is_public_ip(IpAddr::V4(mapped))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn events_are_listed_newest_first_with_filters_and_a_cursor() {
        let directory = tempdir().expect("temporary directory");
        let repository = RedbEventRepository::open(
            directory.path().join("events.redb"),
            None,
            WebhookConfig::default(),
        )
        .await
        .expect("open");

        let base = Timestamp::now() - SignedDuration::from_secs(600);
        for index in 0..5_i64 {
            let mut event = StorageEvent::new(StorageEventType::ObjectCreated, "uploads").object(
                format!("images/photo-{index}.jpg"),
                None,
                Some(index as u64),
            );
            event.time = base + SignedDuration::from_secs(index * 10);
            repository.publish(&event).await.expect("publish");
        }
        let mut other = StorageEvent::new(StorageEventType::BucketCreated, "reports");
        other.time = base + SignedDuration::from_secs(5);
        repository.publish(&other).await.expect("publish");

        let page = repository
            .list_events(EventQuery {
                limit: 100,
                ..EventQuery::default()
            })
            .await
            .expect("list events");
        assert_eq!(page.events.len(), 6);
        assert!(
            page.events
                .windows(2)
                .all(|pair| pair[0].time >= pair[1].time),
            "events must be ordered newest first"
        );
        assert!(page.next.is_none());

        let filtered = repository
            .list_events(EventQuery {
                bucket: Some("uploads".into()),
                event_type: Some(StorageEventType::ObjectCreated),
                object_prefix: Some("images/photo-1".into()),
                limit: 100,
                ..EventQuery::default()
            })
            .await
            .expect("list events");
        assert_eq!(filtered.events.len(), 1);
        assert_eq!(
            filtered.events[0].object.as_deref(),
            Some("images/photo-1.jpg")
        );

        // Paging with the returned cursor must continue without repeating.
        let first = repository
            .list_events(EventQuery {
                limit: 2,
                ..EventQuery::default()
            })
            .await
            .expect("first page");
        assert_eq!(first.events.len(), 2);
        let cursor = first.next.expect("a cursor when more events remain");
        let second = repository
            .list_events(EventQuery {
                after: Some(cursor),
                limit: 2,
                ..EventQuery::default()
            })
            .await
            .expect("second page");
        assert_eq!(second.events.len(), 2);
        let seen: std::collections::BTreeSet<_> = first
            .events
            .iter()
            .chain(second.events.iter())
            .map(|event| event.id)
            .collect();
        assert_eq!(seen.len(), 4, "pages must not overlap");

        let bounded = repository
            .list_events(EventQuery {
                since: Some(base + SignedDuration::from_secs(30)),
                limit: 100,
                ..EventQuery::default()
            })
            .await
            .expect("bounded");
        assert_eq!(bounded.events.len(), 2);
    }

    /// Paging must return every event exactly once, not merely avoid repeats.
    /// The cursor once named the first event *not* returned, and the next
    /// page's exclusive bound then skipped it -- one lost event per page,
    /// while a test that only checked for overlap still passed.
    #[tokio::test]
    async fn paging_returns_every_event_exactly_once_at_every_page_size() {
        let directory = tempdir().expect("temporary directory");
        let repository = RedbEventRepository::open(
            directory.path().join("events.redb"),
            None,
            WebhookConfig::default(),
        )
        .await
        .expect("open");
        let base = Timestamp::now() - SignedDuration::from_secs(3_600);
        for index in 0..37_i64 {
            let bucket = if index % 3 == 0 { "other" } else { "uploads" };
            let mut event = StorageEvent::new(StorageEventType::ObjectCreated, bucket).object(
                format!("k/{index:03}"),
                None,
                Some(1),
            );
            // Some events share a timestamp, so the id must break ties.
            event.time = base + SignedDuration::from_secs(index / 2);
            repository.publish(&event).await.expect("publish");
        }
        for bucket in [None, Some("uploads".to_owned())] {
            let everything = repository
                .list_events(EventQuery {
                    bucket: bucket.clone(),
                    limit: 1_000,
                    ..EventQuery::default()
                })
                .await
                .expect("single page");
            assert!(everything.next.is_none());
            let expected: Vec<_> = everything.events.iter().map(|event| event.id).collect();
            for limit in [1_usize, 2, 3, 7, 36, 37, 38] {
                let mut seen = Vec::new();
                let mut after = None;
                loop {
                    let page = repository
                        .list_events(EventQuery {
                            bucket: bucket.clone(),
                            after,
                            limit,
                            ..EventQuery::default()
                        })
                        .await
                        .expect("page");
                    seen.extend(page.events.iter().map(|event| event.id));
                    match page.next {
                        Some(cursor) => after = Some(cursor),
                        None => break,
                    }
                }
                assert_eq!(
                    seen, expected,
                    "limit {limit}, bucket {bucket:?}: every event once, in order"
                );
            }
        }
    }

    #[tokio::test]
    async fn events_subscriptions_and_delivery_queue_survive_restart() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("events.redb");
        let key = b"test webhook master key at least 32 bytes";
        let config = WebhookConfig {
            allow_http: true,
            allow_private_networks: true,
            ..WebhookConfig::default()
        };
        let repository = RedbEventRepository::open(&path, Some(key), config.clone())
            .await
            .expect("open");
        let created = repository
            .create_webhook(CreateWebhookRequest {
                target_url: "http://127.0.0.1:9/hook".into(),
                event_types: vec![StorageEventType::ObjectCreated],
                bucket_filter: Some("uploads".into()),
                object_prefix_filter: Some("images/".into()),
                enabled: true,
            })
            .await
            .expect("create webhook");
        assert!(!created.signing_secret.is_empty());
        repository
            .publish(
                &StorageEvent::new(StorageEventType::ObjectCreated, "uploads").object(
                    "images/photo.jpg",
                    None,
                    Some(10),
                ),
            )
            .await
            .expect("publish");
        drop(repository);
        let reopened = RedbEventRepository::open(&path, Some(key), config)
            .await
            .expect("reopen");
        assert_eq!(reopened.list_webhooks().await.expect("list").len(), 1);
        assert_eq!(
            reopened
                .deliver_due(10, &CancellationToken::new())
                .await
                .expect("delivery attempt"),
            1
        );
        let logs = reopened.list_delivery_logs(10).await.expect("logs");
        assert_eq!(logs.len(), 1);
        assert!(!logs[0].success);
    }

    /// A webhook target that answers 200, but only once the test releases each
    /// request. Every request it receives is reported on the returned channel.
    async fn held_webhook_target() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        Arc<tokio::sync::Semaphore>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind target");
        let url = format!("http://{}/hook", listener.local_addr().expect("address"));
        let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let permits = Arc::clone(&release);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let arrived = arrived.clone();
                let permits = Arc::clone(&permits);
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let _ = arrived.send(());
                    permits.acquire().await.expect("release").forget();
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await;
                });
            }
        });
        (url, arrivals, release)
    }

    /// Shutdown must not wait for a whole batch: once cancelled, the worker
    /// finishes the delivery in flight and starts no other. A delivery cut off
    /// mid-request, as the shutdown deadline does, stays pending and is
    /// attempted again after a restart.
    #[tokio::test]
    async fn cancellation_stops_a_batch_between_deliveries_and_keeps_the_rest_pending() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("events.redb");
        let key = b"test webhook master key at least 32 bytes";
        let config = WebhookConfig {
            allow_http: true,
            allow_private_networks: true,
            ..WebhookConfig::default()
        };
        let (url, mut arrivals, release) = held_webhook_target().await;
        let repository = Arc::new(
            RedbEventRepository::open(&path, Some(key), config.clone())
                .await
                .expect("open"),
        );
        repository
            .create_webhook(CreateWebhookRequest {
                target_url: url,
                event_types: vec![StorageEventType::ObjectCreated],
                bucket_filter: None,
                object_prefix_filter: None,
                enabled: true,
            })
            .await
            .expect("create webhook");
        for index in 0..3 {
            repository
                .publish(
                    &StorageEvent::new(StorageEventType::ObjectCreated, "uploads").object(
                        format!("object-{index}"),
                        None,
                        Some(1),
                    ),
                )
                .await
                .expect("publish");
        }

        // Cancelled while the first delivery is in flight: it finishes, and
        // the other two are not started.
        let cancellation = CancellationToken::new();
        let batch = tokio::spawn({
            let repository = Arc::clone(&repository);
            let cancellation = cancellation.clone();
            async move { repository.deliver_due(10, &cancellation).await }
        });
        arrivals.recv().await.expect("first delivery arrives");
        cancellation.cancel();
        release.add_permits(1);
        assert_eq!(batch.await.expect("batch task").expect("batch"), 1);
        assert!(
            arrivals.try_recv().is_err(),
            "no delivery started after cancellation"
        );

        // The next pass is dropped mid-request, as the shutdown deadline would.
        let interrupted = tokio::spawn({
            let repository = Arc::clone(&repository);
            async move { repository.deliver_due(10, &CancellationToken::new()).await }
        });
        arrivals.recv().await.expect("second delivery arrives");
        interrupted.abort();
        let _ = interrupted.await;
        drop(repository);

        // After a restart both remaining deliveries are attempted, the
        // interrupted one included.
        let reopened = RedbEventRepository::open(&path, Some(key), config)
            .await
            .expect("reopen");
        release.add_permits(10);
        assert_eq!(
            reopened
                .deliver_due(10, &CancellationToken::new())
                .await
                .expect("delivery after restart"),
            2
        );
        let successes = reopened
            .list_delivery_logs(10)
            .await
            .expect("logs")
            .into_iter()
            .filter(|log| log.success)
            .count();
        assert_eq!(
            successes, 3,
            "every event delivered once it was allowed to finish"
        );
    }

    #[tokio::test]
    async fn safe_defaults_reject_private_and_plain_http_targets() {
        let directory = tempdir().expect("temporary directory");
        let repository = RedbEventRepository::open(
            directory.path().join("events.redb"),
            Some(b"test webhook master key at least 32 bytes"),
            WebhookConfig::default(),
        )
        .await
        .expect("open");
        let result = repository
            .create_webhook(CreateWebhookRequest {
                target_url: "http://127.0.0.1/hook".into(),
                event_types: vec![StorageEventType::ObjectCreated],
                bucket_filter: None,
                object_prefix_filter: None,
                enabled: true,
            })
            .await;
        assert!(matches!(result, Err(EventError::InvalidTarget)));
    }
}
