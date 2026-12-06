//! Consensus type configuration.
//!
//! The consensus implementation is deliberately hidden behind Record Store-owned types.
//! Nothing outside this crate names an `openraft` type, so the dependency can be
//! replaced without touching the rest of the system.

use std::io::Cursor;

use openraft::alias::{EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf};

use crate::command::{ClusterWrite, ClusterWriteResponse};

/// Dense consensus member identifier assigned when a node joins.
pub type MemberId = u64;

/// Consensus member addressing information.
pub type MemberNode = openraft::BasicNode;

openraft::declare_raft_types!(
    /// The Record Store consensus type configuration.
    ///
    /// The defaults keep the 0.9 on-disk forms: the leader id is the
    /// `leader_id_adv` one 0.9 used without `single-term-leader`, so stored
    /// votes, log ids, entries and memberships read back unchanged.
    pub RecordStoreTypeConfig:
        D = ClusterWrite,
        R = ClusterWriteResponse,
        NodeId = MemberId,
        Node = MemberNode,
);

/// The bytes of a state-machine snapshot.
pub type SnapshotData = Cursor<Vec<u8>>;

/// A committed log position.
pub type ConsensusLogId = LogIdOf<RecordStoreTypeConfig>;

/// A consensus log entry.
pub type ConsensusEntry = EntryOf<RecordStoreTypeConfig>;

/// The membership configuration stored with the state machine.
pub type ConsensusMembership = StoredMembershipOf<RecordStoreTypeConfig>;

/// A persisted vote.
pub type ConsensusVote = VoteOf<RecordStoreTypeConfig>;

/// Snapshot metadata.
pub type ConsensusSnapshotMeta = SnapshotMetaOf<RecordStoreTypeConfig>;

/// A state-machine snapshot.
pub type ConsensusSnapshot = SnapshotOf<RecordStoreTypeConfig, SnapshotData>;
