//! Consensus state written before the openraft 0.10 upgrade must read back.
//!
//! The durable log, the vote, the applied position and snapshot documents are
//! all stored as JSON. Each fixture below is the exact text openraft 0.9.26
//! produced for that value. A fixture has to decode into today's types and
//! encode back to the same bytes; otherwise a member upgraded in place would
//! misread its own log or write state an older backup tool cannot read.
//!
//! The consensus messages exchanged between members are not covered here. A
//! mixed-version cluster is refused by the protocol version check, so peers
//! always run the same release.

use openraft_legacy::network_v1::SnapshotMeta;
use record_store_consensus::{
    ClusterWrite, ConsensusEntry, ConsensusLogId, ConsensusMembership, ConsensusVote,
    RecordStoreTypeConfig,
};
use serde::{Serialize, de::DeserializeOwned};

const LOG_ID: &str = r#"{"leader_id":{"term":3,"node_id":1},"index":42}"#;
const MEMBERSHIP: &str = r#"{"configs":[[1,2]],"nodes":{"1":{"addr":"10.0.0.1:7000"},"2":{"addr":"10.0.0.2:7000"},"3":{"addr":"10.0.0.3:7000"}}}"#;

/// Decodes a 0.9 fixture and checks it encodes back unchanged.
fn round_trip<T: Serialize + DeserializeOwned>(fixture: &str) -> T {
    let value: T = serde_json::from_str(fixture).expect("a 0.9 encoding must still decode");
    let encoded = serde_json::to_string(&value).expect("encode");
    assert_eq!(encoded, fixture, "the encoding must not change");
    value
}

#[test]
fn a_stored_vote_reads_back_whether_committed_or_not() {
    let pending: ConsensusVote =
        round_trip(r#"{"leader_id":{"term":3,"node_id":1},"committed":false}"#);
    let committed: ConsensusVote =
        round_trip(r#"{"leader_id":{"term":3,"node_id":1},"committed":true}"#);
    assert_eq!(pending.leader_id.term, 3);
    assert_eq!(pending.leader_id.node_id, 1);
    assert!(!pending.committed);
    assert!(committed.committed);
}

#[test]
fn a_stored_log_position_reads_back() {
    let log_id: ConsensusLogId = round_trip(LOG_ID);
    assert_eq!(log_id.leader_id.term, 3);
    assert_eq!(log_id.leader_id.node_id, 1);
    assert_eq!(log_id.index, 42);

    let some: Option<ConsensusLogId> = round_trip(LOG_ID);
    assert_eq!(some, Some(log_id));
    let none: Option<ConsensusLogId> = round_trip("null");
    assert_eq!(none, None);
}

#[test]
fn a_stored_membership_reads_back() {
    let fixture = format!(r#"{{"log_id":{LOG_ID},"membership":{MEMBERSHIP}}}"#);
    let membership: ConsensusMembership = round_trip(&fixture);
    assert_eq!(membership.log_id().map(|log_id| log_id.index), Some(42));
    assert_eq!(membership.voter_ids().collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(membership.nodes().count(), 3);
}

#[test]
fn every_kind_of_log_entry_reads_back() {
    let blank: ConsensusEntry = round_trip(&format!(r#"{{"log_id":{LOG_ID},"payload":"Blank"}}"#));
    assert!(matches!(blank.payload, openraft::EntryPayload::Blank));

    let normal: ConsensusEntry = round_trip(&format!(
        r#"{{"log_id":{LOG_ID},"payload":{{"Normal":{{"kind":"noop"}}}}}}"#
    ));
    assert!(matches!(
        normal.payload,
        openraft::EntryPayload::Normal(ClusterWrite::Noop)
    ));

    let membership: ConsensusEntry = round_trip(&format!(
        r#"{{"log_id":{LOG_ID},"payload":{{"Membership":{MEMBERSHIP}}}}}"#
    ));
    assert!(matches!(
        membership.payload,
        openraft::EntryPayload::Membership(_)
    ));
}

#[test]
fn chunked_snapshot_metadata_keeps_its_snapshot_id() {
    let fixture = format!(
        r#"{{"last_log_id":{LOG_ID},"last_membership":{{"log_id":{LOG_ID},"membership":{MEMBERSHIP}}},"snapshot_id":"3-1-42-1"}}"#
    );
    let meta: SnapshotMeta<RecordStoreTypeConfig> = round_trip(&fixture);
    assert_eq!(meta.snapshot_id, "3-1-42-1");
    assert_eq!(meta.last_log_id.map(|log_id| log_id.index), Some(42));
}
