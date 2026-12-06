//! Durable consensus log.
//!
//! The log lives in its own database file, separate from the replicated state,
//! because the two have different durability and compaction lifecycles. Every
//! write is fsynced before it is reported as flushed: the consensus algorithm's
//! safety argument depends on that promise being real.

use std::{
    fmt::Debug,
    ops::{Bound, RangeBounds},
    path::Path,
    sync::Arc,
};

use openraft::{
    LogState, OptionalSend, RaftLogReader,
    storage::{IOFlushed, RaftLogStorage},
};
use record_store_core::open_database;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use crate::types::{ConsensusEntry, ConsensusLogId, ConsensusVote, RecordStoreTypeConfig};

pub(crate) const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("raft.entries.v1");
pub(crate) const STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("raft.state.v1");

pub(crate) const VOTE: &str = "vote";
pub(crate) const COMMITTED: &str = "committed";
pub(crate) const LAST_PURGED: &str = "last_purged";

/// Failures raised while opening the durable consensus log.
#[derive(Debug, thiserror::Error)]
pub enum LogStoreError {
    /// The log directory could not be prepared.
    #[error("consensus log directory could not be prepared: {0}")]
    Directory(#[source] std::io::Error),
    /// The durable log could not be opened.
    #[error("consensus log could not be opened: {0}")]
    Open(String),
    /// A blocking log task could not finish.
    #[error("consensus log task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// A redb-backed consensus log.
#[derive(Clone)]
pub struct RedbLogStore {
    database: Arc<Database>,
}

impl Debug for RedbLogStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RedbLogStore")
    }
}

impl RedbLogStore {
    /// Opens or creates the durable log.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, LogStoreError> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(LogStoreError::Directory)?;
            }
            let database =
                open_database(path).map_err(|error| LogStoreError::Open(error.to_string()))?;
            let write = database
                .begin_write()
                .map_err(|error| LogStoreError::Open(error.to_string()))?;
            write
                .open_table(ENTRIES)
                .map_err(|error| LogStoreError::Open(error.to_string()))?;
            write
                .open_table(STATE)
                .map_err(|error| LogStoreError::Open(error.to_string()))?;
            write
                .commit()
                .map_err(|error| LogStoreError::Open(error.to_string()))?;
            Ok(Self {
                database: Arc::new(database),
            })
        })
        .await?
    }

    fn read_state<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>, std::io::Error> {
        let read = self.database.begin_read().map_err(io)?;
        let table = read.open_table(STATE).map_err(io)?;
        let encoded = table
            .get(key)
            .map_err(io)?
            .map(|value| value.value().to_vec());
        match encoded {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(io)?)),
            None => Ok(None),
        }
    }

    fn write_state<T: serde::Serialize>(
        &self,
        key: &'static str,
        value: &T,
    ) -> Result<(), std::io::Error> {
        let encoded = serde_json::to_vec(value).map_err(io)?;
        let write = self.database.begin_write().map_err(io)?;
        {
            let mut table = write.open_table(STATE).map_err(io)?;
            table.insert(key, encoded.as_slice()).map_err(io)?;
        }
        write.commit().map_err(io)?;
        Ok(())
    }

    fn last_entry(&self) -> Result<Option<ConsensusLogId>, std::io::Error> {
        let read = self.database.begin_read().map_err(io)?;
        let table = read.open_table(ENTRIES).map_err(io)?;
        let last = table.last().map_err(io)?;
        match last {
            Some((_, value)) => {
                let entry: ConsensusEntry = serde_json::from_slice(value.value()).map_err(io)?;
                Ok(Some(entry.log_id))
            }
            None => Ok(None),
        }
    }
}

fn io<E: std::fmt::Display>(error: E) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

impl RaftLogReader<RecordStoreTypeConfig> for RedbLogStore {
    async fn try_get_log_entries<RB>(
        &mut self,
        range: RB,
    ) -> Result<Vec<ConsensusEntry>, std::io::Error>
    where
        RB: RangeBounds<u64> + Clone + Debug + OptionalSend,
    {
        let start = match range.start_bound() {
            Bound::Included(index) => *index,
            Bound::Excluded(index) => index.saturating_add(1),
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(index) => Some(*index),
            Bound::Excluded(index) => Some(index.saturating_sub(1)),
            Bound::Unbounded => None,
        };
        let read = self.database.begin_read().map_err(io)?;
        let table = read.open_table(ENTRIES).map_err(io)?;
        let iterator = match end {
            Some(end) => table.range(start..=end),
            None => table.range(start..),
        }
        .map_err(io)?;
        let mut entries = Vec::new();
        for item in iterator {
            let (_, value) = item.map_err(io)?;
            entries.push(serde_json::from_slice(value.value()).map_err(io)?);
        }
        Ok(entries)
    }

    async fn read_vote(&mut self) -> Result<Option<ConsensusVote>, std::io::Error> {
        self.read_state(VOTE)
    }
}

impl RaftLogStorage<RecordStoreTypeConfig> for RedbLogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<RecordStoreTypeConfig>, std::io::Error> {
        let last_purged_log_id: Option<ConsensusLogId> = self.read_state(LAST_PURGED)?;
        let last_log_id = self.last_entry()?.or(last_purged_log_id);
        Ok(LogState {
            last_purged_log_id,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &ConsensusVote) -> Result<(), std::io::Error> {
        self.write_state(VOTE, vote)
    }

    async fn save_committed(
        &mut self,
        committed: Option<ConsensusLogId>,
    ) -> Result<(), std::io::Error> {
        self.write_state(COMMITTED, &committed)
    }

    async fn read_committed(&mut self) -> Result<Option<ConsensusLogId>, std::io::Error> {
        Ok(self.read_state(COMMITTED)?.flatten())
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<RecordStoreTypeConfig>,
    ) -> Result<(), std::io::Error>
    where
        I: IntoIterator<Item = ConsensusEntry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let database = Arc::clone(&self.database);
        let encoded: Vec<(u64, Vec<u8>)> = entries
            .into_iter()
            .map(|entry| {
                let index = entry.log_id.index;
                serde_json::to_vec(&entry)
                    .map(|bytes| (index, bytes))
                    .map_err(io)
            })
            .collect::<Result<_, _>>()?;
        let outcome = tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let write = database.begin_write().map_err(io)?;
            {
                let mut table = write.open_table(ENTRIES).map_err(io)?;
                for (index, bytes) in &encoded {
                    table.insert(*index, bytes.as_slice()).map_err(io)?;
                }
            }
            // redb commits durably, which is exactly the guarantee the
            // consensus algorithm needs before the flush callback fires.
            write.commit().map_err(io)
        })
        .await
        .map_err(io)?;
        let failed = outcome.is_err();
        callback.io_completed(outcome);
        if failed {
            return Err(io("log append failed"));
        }
        Ok(())
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<ConsensusLogId>,
    ) -> Result<(), std::io::Error> {
        // Keeps `last_log_id` itself; with none, every entry goes.
        let keep_through = last_log_id.map(|log_id| log_id.index);
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let write = database.begin_write().map_err(io)?;
            {
                let mut table = write.open_table(ENTRIES).map_err(io)?;
                table
                    .retain(|index, _| keep_through.is_some_and(|last| index <= last))
                    .map_err(io)?;
            }
            write.commit().map_err(io)
        })
        .await
        .map_err(io)??;
        Ok(())
    }

    async fn purge(&mut self, log_id: ConsensusLogId) -> Result<(), std::io::Error> {
        self.write_state(LAST_PURGED, &Some(log_id))?;
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let write = database.begin_write().map_err(io)?;
            {
                let mut table = write.open_table(ENTRIES).map_err(io)?;
                table.retain(|index, _| index > log_id.index).map_err(io)?;
            }
            write.commit().map_err(io)
        })
        .await
        .map_err(io)??;
        Ok(())
    }
}
