//! Durable single-node metadata catalog.

use record_store_core::{
    Bucket, BucketId, ObjectId, ObjectKey, ObjectMetadata, ObjectVersionRecord, Timestamp,
    VersionId,
};
use redb::{Database, ReadableTable, TableDefinition};
use serde::Deserialize;

use crate::error::{backend, counter_error};
use crate::keys::{bucket_key, object_key};
use crate::tx::{insert_version, read_bucket_usage, read_counter, set_null, write_bucket_usage};
use crate::types::BucketUsage;
use crate::*;

pub(crate) const BUCKETS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("buckets.v1");
pub(crate) const BUCKET_NAMES: TableDefinition<&str, &[u8]> =
    TableDefinition::new("bucket_names.v1");
pub(crate) const OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects.v1");
pub(crate) const MARKERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("delete_markers.v1");
pub(crate) const VERSIONS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("versions.v1");
pub(crate) const VERSION_ORDER: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("version_order.v1");
pub(crate) const NULL_VERSIONS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("null_versions.v1");
pub(crate) const MULTIPART: TableDefinition<&[u8], &[u8]> = TableDefinition::new("multipart.v1");
pub(crate) const MULTIPART_ORDER: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("multipart_order.v1");
pub(crate) const PARTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("multipart_parts.v1");
/// Results of completed multipart uploads, by upload, for clients that retry.
///
/// Added without a new schema version: a release that does not know the table
/// ignores it and serves the rest of the catalog as before. All it loses is the
/// answer to a retry, which is no reason to refuse the catalog.
pub(crate) const MULTIPART_COMPLETIONS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("multipart_completions.v1");
/// The same results in completion order, which is the order they expire in.
pub(crate) const MULTIPART_COMPLETION_ORDER: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("multipart_completion_order.v1");
pub(crate) const CLEANUP: TableDefinition<&[u8], u8> = TableDefinition::new("payload_cleanup.v1");
pub(crate) const BUCKET_USAGE: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("bucket_usage.v1");
pub(crate) const LIFECYCLE_RULES: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("lifecycle_rules.v1");
pub(crate) const OBJECT_LOCKS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("object_locks.v1");
/// Storage events the committed mutations in this catalog still owe.
///
/// Written inside the transaction that commits the mutation, so a crash after
/// the commit leaves the event recoverable instead of lost. Keyed by commit
/// order, which is the order subscribers see and the order a resumed drain
/// continues from. Rows are removed once the outbox has taken them.
pub(crate) const MUTATION_EVENTS: TableDefinition<u64, &[u8]> =
    TableDefinition::new("mutation_events.v1");
pub(crate) const COUNTERS: TableDefinition<&str, u64> = TableDefinition::new("counters.v1");
/// Monotonic high-water mark of observed wall-clock time, in microseconds.
///
/// Retention is only as trustworthy as the clock, so the catalog remembers the
/// furthest point in time it has ever seen rather than believing whatever the
/// system offers on this boot.
pub(crate) const CLOCK: TableDefinition<&str, i64> = TableDefinition::new("clock.v1");
pub(crate) const CLOCK_WATERMARK: &str = "observed_high_water_mark";
pub(crate) const SCHEMA: TableDefinition<&str, u64> = TableDefinition::new("schema.v1");

/// Current durable catalog format used by offline backup compatibility checks.
pub const METADATA_SCHEMA_VERSION: u64 = 6;
pub(crate) const CURRENT_SCHEMA_VERSION: u64 = METADATA_SCHEMA_VERSION;
pub(crate) const OBJECT_COUNT: &str = "objects";
pub(crate) const BUCKET_COUNT: &str = "buckets";
pub(crate) const LOGICAL_BYTES: &str = "logical_bytes";
pub(crate) const LEGACY_BYTES: &str = "bytes";
pub(crate) const VERSION_COUNT: &str = "versions";
pub(crate) const VERSION_BYTES: &str = "version_bytes";
pub(crate) const PHYSICAL_BYTES: &str = "physical_bytes";
pub(crate) const MULTIPART_BYTES: &str = "multipart_bytes";
/// Commit-order counter for the storage-event journal.
pub(crate) const MUTATION_EVENT_SEQUENCE: &str = "mutation_event_sequence";

/// Reads the schema version a catalog file was last written at, without
/// migrating or otherwise changing it. `None` for a file with no catalog in it.
pub fn stored_schema_version(path: &std::path::Path) -> Result<Option<u64>, MetadataError> {
    use redb::ReadableDatabase;

    let database =
        redb::ReadOnlyDatabase::open(path).map_err(|e| backend("open catalog read-only", e))?;
    let read = database
        .begin_read()
        .map_err(|e| backend("begin schema read", e))?;
    let table = match read.open_table(SCHEMA) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(error) => return Err(backend("open schema", error)),
    };
    Ok(table
        .get("metadata")
        .map_err(|e| backend("read schema", e))?
        .map(|value| value.value()))
}

pub(crate) fn initialize_schema(database: &Database) -> Result<(), MetadataError> {
    let write = database
        .begin_write()
        .map_err(|e| backend("initialize", e))?;
    for table in [
        BUCKETS,
        OBJECTS,
        MARKERS,
        VERSIONS,
        VERSION_ORDER,
        NULL_VERSIONS,
        MULTIPART,
        MULTIPART_ORDER,
        PARTS,
        MULTIPART_COMPLETIONS,
        MULTIPART_COMPLETION_ORDER,
        BUCKET_USAGE,
        LIFECYCLE_RULES,
        OBJECT_LOCKS,
    ] {
        write
            .open_table(table)
            .map_err(|e| backend("initialize byte table", e))?;
    }
    write
        .open_table(BUCKET_NAMES)
        .map_err(|e| backend("initialize bucket names", e))?;
    write
        .open_table(CLEANUP)
        .map_err(|e| backend("initialize cleanup", e))?;
    write
        .open_table(MUTATION_EVENTS)
        .map_err(|e| backend("initialize mutation events", e))?;
    write
        .open_table(COUNTERS)
        .map_err(|e| backend("initialize counters", e))?;
    write
        .open_table(SCHEMA)
        .map_err(|e| backend("initialize schema", e))?;
    write
        .open_table(CLOCK)
        .map_err(|e| backend("initialize clock", e))?;
    let version = {
        let table = write
            .open_table(SCHEMA)
            .map_err(|e| backend("open schema", e))?;
        table
            .get("metadata")
            .map_err(|e| backend("read schema", e))?
            .map_or(0, |v| v.value())
    };
    if version > CURRENT_SCHEMA_VERSION {
        return Err(MetadataError::Database {
            operation: "schema compatibility",
            reason: format!(
                "schema {version} is newer than supported schema {CURRENT_SCHEMA_VERSION}"
            ),
        });
    }
    if version < 3 {
        migrate_v3(&write)?;
    }
    if version < 4 {
        migrate_v4(&write)?;
    }
    if version < 5 {
        migrate_v5(&write)?;
    }
    if version < 6 {
        migrate_v6(&write)?;
    }
    if version < CURRENT_SCHEMA_VERSION {
        let mut table = write
            .open_table(SCHEMA)
            .map_err(|e| backend("open schema", e))?;
        table
            .insert("metadata", &CURRENT_SCHEMA_VERSION)
            .map_err(|e| backend("write schema", e))?;
    }
    write
        .commit()
        .map_err(|e| backend("commit initialization", e))
}

/// Adds the storage-event journal.
///
/// Nothing is rewritten and the journal starts empty. Events for mutations
/// committed before the upgrade were already published the old way or lost the
/// old way; inventing rows for them now would replay history to every
/// subscriber, which is worse than the gap it would be papering over.
pub(crate) fn migrate_v6(write: &redb::WriteTransaction) -> Result<(), MetadataError> {
    write
        .open_table(MUTATION_EVENTS)
        .map_err(|e| backend("migrate mutation events", e))?;
    Ok(())
}

/// Adds the Object Lock and clock tables.
///
/// Nothing is rewritten. Every existing bucket decodes with no Object Lock
/// configuration and every existing version with no lock record, which is
/// exactly what an unlocked deployment means, so a v4 catalog keeps serving
/// every object unchanged.
pub(crate) fn migrate_v5(write: &redb::WriteTransaction) -> Result<(), MetadataError> {
    write
        .open_table(OBJECT_LOCKS)
        .map_err(|e| backend("migrate object locks", e))?;
    write
        .open_table(CLOCK)
        .map_err(|e| backend("migrate clock", e))?;
    Ok(())
}

pub(crate) fn migrate_v4(write: &redb::WriteTransaction) -> Result<(), MetadataError> {
    write
        .open_table(LIFECYCLE_RULES)
        .map_err(|e| backend("migrate lifecycle rules", e))?;
    Ok(())
}

pub(crate) fn migrate_v3(write: &redb::WriteTransaction) -> Result<(), MetadataError> {
    let buckets = {
        let table = write
            .open_table(BUCKETS)
            .map_err(|e| backend("open migration buckets", e))?;
        let mut out = Vec::new();
        for entry in table
            .iter()
            .map_err(|e| backend("iterate migration buckets", e))?
        {
            let (_, value) = entry.map_err(|e| backend("read migration bucket", e))?;
            out.push(serde_json::from_slice::<Bucket>(value.value())?);
        }
        out
    };
    let objects = {
        let table = write
            .open_table(OBJECTS)
            .map_err(|e| backend("open migration objects", e))?;
        let mut out = Vec::new();
        for entry in table
            .iter()
            .map_err(|e| backend("iterate migration objects", e))?
        {
            let (_, value) = entry.map_err(|e| backend("read migration object", e))?;
            out.push(decode_migrating_object(value.value())?);
        }
        out
    };
    {
        let mut ids = write
            .open_table(BUCKETS)
            .map_err(|e| backend("open migration buckets", e))?;
        let mut names = write
            .open_table(BUCKET_NAMES)
            .map_err(|e| backend("open migration names", e))?;
        for bucket in &buckets {
            let bytes = serde_json::to_vec(bucket)?;
            ids.insert(bucket_key(bucket.id).as_slice(), bytes.as_slice())
                .map_err(|e| backend("migrate bucket", e))?;
            names
                .insert(bucket.name.as_str(), bytes.as_slice())
                .map_err(|e| backend("migrate bucket index", e))?;
        }
    }
    let mut total = 0_u64;
    for metadata in &objects {
        let record = ObjectVersionRecord::Object {
            metadata: metadata.clone(),
            is_null: true,
        };
        insert_version(write, &record)?;
        set_null(
            write,
            &object_key(metadata.bucket_id, &metadata.key),
            metadata.version_id,
        )?;
        let mut usage = read_bucket_usage(write, metadata.bucket_id)?;
        usage.current_objects += 1;
        usage.logical_bytes = usage
            .logical_bytes
            .checked_add(metadata.size)
            .ok_or_else(counter_error)?;
        usage.versions += 1;
        usage.version_bytes = usage
            .version_bytes
            .checked_add(metadata.size)
            .ok_or_else(counter_error)?;
        write_bucket_usage(write, metadata.bucket_id, usage)?;
        total = total.checked_add(metadata.size).ok_or_else(counter_error)?;
    }
    for bucket in &buckets {
        if read_bucket_usage(write, bucket.id)? == BucketUsage::default() {
            write_bucket_usage(write, bucket.id, BucketUsage::default())?;
        }
    }
    let legacy = {
        let table = write
            .open_table(COUNTERS)
            .map_err(|e| backend("open migration counters", e))?;
        read_counter(&table, LEGACY_BYTES)?.max(total)
    };
    let mut table = write
        .open_table(COUNTERS)
        .map_err(|e| backend("open migration counters", e))?;
    for (name, value) in [
        (OBJECT_COUNT, objects.len() as u64),
        (BUCKET_COUNT, buckets.len() as u64),
        (LOGICAL_BYTES, legacy),
        (VERSION_COUNT, objects.len() as u64),
        (VERSION_BYTES, legacy),
        (PHYSICAL_BYTES, legacy),
        (MULTIPART_BYTES, 0),
    ] {
        table
            .insert(name, &value)
            .map_err(|e| backend("write migration counter", e))?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct LegacyObjectMetadata {
    id: ObjectId,
    bucket_id: BucketId,
    key: ObjectKey,
    version_id: VersionId,
    size: u64,
    checksum: record_store_core::Checksum,
    content_type: Option<String>,
    custom_metadata: std::collections::BTreeMap<String, String>,
    created_at: Timestamp,
    modified_at: Timestamp,
}

pub(crate) fn decode_migrating_object(bytes: &[u8]) -> Result<ObjectMetadata, MetadataError> {
    if let Ok(metadata) = serde_json::from_slice::<ObjectMetadata>(bytes) {
        return Ok(metadata);
    }
    let old: LegacyObjectMetadata = serde_json::from_slice(bytes)?;
    let etag = old
        .checksum
        .to_string()
        .split_once(':')
        .and_then(|(_, digest)| record_store_core::ETag::new(digest).ok())
        .ok_or_else(|| MetadataError::Database {
            operation: "migrate ETag",
            reason: "invalid legacy checksum".into(),
        })?;
    Ok(ObjectMetadata {
        id: old.id,
        bucket_id: old.bucket_id,
        key: old.key,
        version_id: old.version_id,
        size: old.size,
        checksum: old.checksum,
        payload_format: record_store_core::PayloadFormat::Plaintext,
        durability: record_store_core::DurabilityProfile::Single,
        etag,
        content_type: old.content_type,
        custom_metadata: old.custom_metadata,
        created_at: old.created_at,
        modified_at: old.modified_at,
    })
}
