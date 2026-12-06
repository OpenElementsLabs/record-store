//! The Record Store-owned consensus boundary.
//!
//! Everything outside this crate talks to [`MetadataConsensus`]; no other crate
//! names a consensus library type. Leader redirection, read barriers, quorum
//! reporting, and snapshot policy all live behind this façade.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use openraft::{
    Config, Raft, RaftMetrics, RaftNetworkFactory, ReadPolicy, ServerState,
    async_runtime::WatchReceiver,
    error::{
        ClientWriteError, Fatal, ForwardReason, ForwardToLeader, InitializeError,
        LinearizableReadError, RaftError,
    },
    network::NetSnapshot,
    raft::{AppendEntriesRequest, VoteRequest, VoteResponse},
};
use openraft_legacy::network_v1::{
    AppendEntriesResponse, ChunkedSnapshotReceiver, InstallSnapshotRequest, InstallSnapshotResponse,
};
use record_store_cluster::{ClusterHealth, QuorumStatus};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::{
    command::{ClusterWrite, ClusterWriteResponse, CommandRejection, RejectionKind},
    log_store::{LogStoreError, RedbLogStore},
    state_machine::{ReplicatedState, StateMachineError, StateMachineStore},
    types::{MemberId, MemberNode, RecordStoreTypeConfig, SnapshotData},
};

/// How a proposal fails.
type WriteFailure = RaftError<RecordStoreTypeConfig, ClientWriteError<RecordStoreTypeConfig>>;

/// Failures raised by the consensus boundary.
#[derive(Debug, Error)]
pub enum ConsensusError {
    /// The durable consensus log could not be opened.
    #[error(transparent)]
    LogStore(#[from] LogStoreError),
    /// The replicated state could not be opened.
    #[error(transparent)]
    State(#[from] StateMachineError),
    /// Consensus configuration was invalid.
    #[error("invalid consensus configuration: {0}")]
    Configuration(String),
    /// The local member is not the leader and no leader is currently known.
    #[error(
        "cluster metadata has no leader right now; the operation cannot be completed until a \
         quorum elects one"
    )]
    NoLeader,
    /// The local member is not the leader and forwarding is not configured.
    #[error(
        "cluster metadata leader is member {leader} at {address}, and this node cannot forward"
    )]
    NotLeader {
        /// Member identifier of the current leader.
        leader: MemberId,
        /// Advertised address of the current leader.
        address: String,
    },
    /// A quorum could not be reached.
    #[error("cluster metadata quorum is unavailable: {0}")]
    QuorumUnavailable(String),
    /// The forwarded request failed.
    #[error("forwarding the metadata operation to the leader failed: {0}")]
    Forward(String),
    /// The consensus engine stopped.
    #[error("cluster metadata consensus stopped: {0}")]
    Stopped(String),
    /// The command was rejected by application rules.
    #[error(transparent)]
    Rejected(#[from] CommandRejection),
    /// An unexpected internal condition occurred.
    #[error("cluster metadata consensus failed: {0}")]
    Internal(String),
}

impl ConsensusError {
    /// Returns whether the caller may safely retry after a short delay.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::NoLeader | Self::QuorumUnavailable(_) | Self::Forward(_)
        )
    }

    /// Returns whether the command provably never reached the replicated log.
    ///
    /// This is the distinction between a definite failure and an ambiguous one,
    /// and it is load-bearing: a caller that streamed a payload before proposing
    /// its metadata may only release those bytes when the commit definitely did
    /// not happen. A forwarded write whose response was lost, or a leadership
    /// change between append and commit, may still commit afterwards, so those
    /// are reported as ambiguous and the payload is kept.
    ///
    /// The classification is deliberately conservative: anything not known to
    /// have stopped before the proposal counts as ambiguous.
    #[must_use]
    pub const fn definitely_not_committed(&self) -> bool {
        match self {
            // Application rejections are replicated as ordinary responses and
            // change nothing, and the remaining cases all fail before a proposal
            // is ever handed to consensus.
            Self::Rejected(_)
            | Self::NoLeader
            | Self::NotLeader { .. }
            | Self::Configuration(_)
            | Self::LogStore(_)
            | Self::State(_) => true,
            // Forwarding, a stopped engine, a lost quorum, or an internal fault
            // can all happen after the entry was appended.
            Self::Forward(_)
            | Self::Stopped(_)
            | Self::QuorumUnavailable(_)
            | Self::Internal(_) => false,
        }
    }
}

/// Forwards metadata operations to the current leader.
///
/// Implemented by the internal RPC layer. Keeping it behind a trait means the
/// consensus crate never depends on a transport, and the S3 layer never learns
/// that leadership exists.
#[async_trait]
pub trait LeaderForwarder: Send + Sync {
    /// Sends a write to the leader and returns its replicated response.
    async fn forward_write(
        &self,
        leader: MemberId,
        address: &str,
        command: &ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError>;

    /// Asks the leader for the log position a linearizable read must observe.
    async fn forward_read_barrier(
        &self,
        leader: MemberId,
        address: &str,
    ) -> Result<Option<u64>, ConsensusError>;
}

/// Node-local consensus settings.
#[derive(Debug, Clone)]
pub struct ConsensusSettings {
    /// This node's consensus member identifier.
    pub member_id: MemberId,
    /// Address peers use to reach this node's internal RPC listener.
    pub advertise_address: String,
    /// Directory holding the consensus log, state, and snapshots.
    pub directory: PathBuf,
    /// Cluster name recorded in consensus metadata.
    pub cluster_name: String,
    /// Heartbeat interval in milliseconds.
    pub heartbeat_interval_millis: u64,
    /// Minimum election timeout in milliseconds.
    pub election_timeout_min_millis: u64,
    /// Maximum election timeout in milliseconds.
    pub election_timeout_max_millis: u64,
    /// Log entries appended before a snapshot is built.
    pub snapshot_logs_threshold: u64,
    /// Entries retained after a snapshot, for follower catch-up.
    pub retained_logs: u64,
    /// Time a forwarded or barrier operation may take.
    pub operation_timeout: Duration,
}

impl ConsensusSettings {
    /// Creates settings with conservative defaults for one node.
    #[must_use]
    pub fn new(
        member_id: MemberId,
        advertise_address: impl Into<String>,
        directory: impl AsRef<Path>,
    ) -> Self {
        Self {
            member_id,
            advertise_address: advertise_address.into(),
            directory: directory.as_ref().to_path_buf(),
            cluster_name: "record-store".to_owned(),
            heartbeat_interval_millis: 250,
            election_timeout_min_millis: 1_000,
            election_timeout_max_millis: 2_000,
            snapshot_logs_threshold: 8_192,
            retained_logs: 2_048,
            operation_timeout: Duration::from_secs(15),
        }
    }

    fn validate(&self) -> Result<(), ConsensusError> {
        if self.member_id == 0 {
            return Err(ConsensusError::Configuration(
                "consensus member identifier must be greater than zero".into(),
            ));
        }
        if self.advertise_address.trim().is_empty() {
            return Err(ConsensusError::Configuration(
                "consensus advertise address must not be empty".into(),
            ));
        }
        if self.heartbeat_interval_millis == 0
            || self.election_timeout_min_millis <= self.heartbeat_interval_millis * 2
            || self.election_timeout_max_millis <= self.election_timeout_min_millis
        {
            return Err(ConsensusError::Configuration(
                "election timeouts must exceed twice the heartbeat interval and be ordered".into(),
            ));
        }
        if self.snapshot_logs_threshold == 0 {
            return Err(ConsensusError::Configuration(
                "snapshot_logs_threshold must be greater than zero so the log is compacted".into(),
            ));
        }
        Ok(())
    }

    fn raft_config(&self) -> Result<Config, ConsensusError> {
        Config {
            cluster_name: self.cluster_name.clone(),
            heartbeat_interval: self.heartbeat_interval_millis,
            election_timeout_min: self.election_timeout_min_millis,
            election_timeout_max: self.election_timeout_max_millis,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(self.snapshot_logs_threshold),
            max_in_snapshot_log_to_keep: self.retained_logs,
            ..Config::default()
        }
        .validate()
        .map_err(|error| ConsensusError::Configuration(error.to_string()))
    }
}

/// A single cluster member's view of the metadata consensus group.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConsensusMemberStatus {
    /// Consensus member identifier.
    pub member_id: MemberId,
    /// Advertised internal address.
    pub address: String,
    /// Whether the member votes.
    pub voter: bool,
    /// Whether the leader currently has replication contact with the member.
    ///
    /// `None` means this member cannot observe it. Only the leader tracks
    /// replication contact, so a follower knows about itself and the leader and
    /// reports the rest as unknown rather than as unreachable.
    pub reachable: Option<bool>,
}

/// Health and leadership of the metadata consensus group.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MetadataQuorum {
    /// Derived quorum status.
    pub status: QuorumStatus,
    /// This member's role.
    pub role: String,
    /// This member's identifier.
    pub member_id: MemberId,
    /// The log position this member has applied.
    pub applied_index: Option<u64>,
    /// The last log position this member has stored.
    pub last_log_index: Option<u64>,
    /// The snapshot position this member holds.
    pub snapshot_index: Option<u64>,
    /// Every known member.
    pub members: Vec<ConsensusMemberStatus>,
}

/// The metadata consensus boundary used by the rest of Record Store.
pub struct MetadataConsensus {
    raft: Raft<RecordStoreTypeConfig, StateMachineStore>,
    state: Arc<ReplicatedState>,
    settings: ConsensusSettings,
    forwarder: Arc<tokio::sync::RwLock<Option<Arc<dyn LeaderForwarder>>>>,
}

impl MetadataConsensus {
    /// Starts consensus for this node.
    ///
    /// Starting does not join or create a cluster: the caller decides whether to
    /// initialize a new cluster or wait to be added by an existing one.
    pub async fn start<N>(
        settings: ConsensusSettings,
        network: N,
    ) -> Result<Arc<Self>, ConsensusError>
    where
        N: RaftNetworkFactory<RecordStoreTypeConfig>,
        N::Network: NetSnapshot<RecordStoreTypeConfig, SnapshotData = SnapshotData>,
    {
        settings.validate()?;
        let config = Arc::new(settings.raft_config()?);
        let log_store = RedbLogStore::open(settings.directory.join("consensus-log.redb")).await?;
        let state = ReplicatedState::open(
            settings.directory.join("consensus-state.redb"),
            settings.directory.join("snapshots"),
        )
        .await?;
        let state_machine = StateMachineStore::new(Arc::clone(&state));
        let raft = Raft::new(
            settings.member_id,
            config,
            network,
            log_store,
            state_machine,
        )
        .await
        .map_err(|error| ConsensusError::Stopped(error.to_string()))?;
        info!(
            member = settings.member_id,
            address = %settings.advertise_address,
            "metadata consensus started"
        );
        Ok(Arc::new(Self {
            raft,
            state,
            settings,
            forwarder: Arc::new(tokio::sync::RwLock::new(None)),
        }))
    }

    /// Installs the transport used to reach the current leader.
    pub async fn set_leader_forwarder(&self, forwarder: Arc<dyn LeaderForwarder>) {
        *self.forwarder.write().await = Some(forwarder);
    }

    /// Returns the shared replicated state for local reads.
    #[must_use]
    pub fn state(&self) -> Arc<ReplicatedState> {
        Arc::clone(&self.state)
    }

    /// Returns this node's consensus member identifier.
    #[must_use]
    pub const fn member_id(&self) -> MemberId {
        self.settings.member_id
    }

    /// Returns whether the consensus group has been formed.
    pub async fn is_initialized(&self) -> Result<bool, ConsensusError> {
        self.raft
            .is_initialized()
            .await
            .map_err(|error| ConsensusError::Stopped(error.to_string()))
    }

    /// Forms a new single-member consensus group around this node.
    ///
    /// Additional members are added later through [`Self::add_member`], which is
    /// how a cluster grows without ever running two independent groups.
    pub async fn initialize_single_member(&self) -> Result<(), ConsensusError> {
        let mut members = BTreeMap::new();
        members.insert(
            self.settings.member_id,
            MemberNode {
                addr: self.settings.advertise_address.clone(),
            },
        );
        match self.raft.initialize(members).await {
            Ok(()) => Ok(()),
            Err(RaftError::APIError(InitializeError::NotAllowed(_))) => Ok(()),
            Err(error) => Err(ConsensusError::Internal(error.to_string())),
        }
    }

    /// Adds a member as a learner and optionally promotes it to a voter.
    ///
    /// Learners replicate the full metadata state without affecting quorum, so a
    /// cluster can grow past its voter target without weakening fault tolerance.
    pub async fn add_member(
        &self,
        member_id: MemberId,
        address: String,
        voter: bool,
    ) -> Result<(), ConsensusError> {
        let node = MemberNode { addr: address };
        match self
            .admitted(|| self.raft.add_learner(member_id, node.clone(), true))
            .await
        {
            Ok(_) => {}
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                return Err(Self::forward_error(&forward));
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                debug!(%error, "learner already present");
            }
            Err(error) => return Err(ConsensusError::Internal(error.to_string())),
        }
        if voter {
            self.promote_member(member_id).await?;
        }
        Ok(())
    }

    /// Promotes an existing learner to a voting member.
    pub async fn promote_member(&self, member_id: MemberId) -> Result<(), ConsensusError> {
        let mut voters = self.voter_ids().await?;
        if voters.contains(&member_id) {
            return Ok(());
        }
        voters.push(member_id);
        self.set_voters(voters).await
    }

    /// Demotes a voting member to a learner.
    pub async fn demote_member(&self, member_id: MemberId) -> Result<(), ConsensusError> {
        let voters: Vec<_> = self
            .voter_ids()
            .await?
            .into_iter()
            .filter(|candidate| *candidate != member_id)
            .collect();
        if voters.is_empty() {
            return Err(ConsensusError::Configuration(
                "refusing to remove the last metadata voter: the cluster would lose its \
                 metadata authority"
                    .into(),
            ));
        }
        self.set_voters(voters).await
    }

    /// Removes a member from the consensus group entirely.
    pub async fn remove_member(&self, member_id: MemberId) -> Result<(), ConsensusError> {
        self.demote_member(member_id).await.or_else(|error| {
            if matches!(error, ConsensusError::Configuration(_)) {
                Err(error)
            } else {
                Ok(())
            }
        })?;
        match self
            .admitted(|| {
                self.raft.change_membership(
                    openraft::ChangeMembers::RemoveNodes([member_id].into_iter().collect()),
                    false,
                )
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                Err(Self::forward_error(&forward))
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                debug!(%error, "member already removed");
                Ok(())
            }
            Err(error) => Err(ConsensusError::Internal(error.to_string())),
        }
    }

    async fn set_voters(&self, voters: Vec<MemberId>) -> Result<(), ConsensusError> {
        let voters: std::collections::BTreeSet<_> = voters.into_iter().collect();
        match self
            .admitted(|| self.raft.change_membership(voters.clone(), true))
            .await
        {
            Ok(_) => Ok(()),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                Err(Self::forward_error(&forward))
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                Err(ConsensusError::Configuration(error.to_string()))
            }
            Err(error) => Err(ConsensusError::Internal(error.to_string())),
        }
    }

    async fn voter_ids(&self) -> Result<Vec<MemberId>, ConsensusError> {
        let metrics = self.raft.metrics().borrow_watched().clone();
        Ok(metrics.membership_config.membership().voter_ids().collect())
    }

    /// Proposes a replicated write, forwarding to the leader when necessary.
    pub async fn write(
        &self,
        command: ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError> {
        match self
            .admitted(|| self.raft.client_write(command.clone()))
            .await
        {
            Ok(response) => Ok(response.data),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                self.forward_write(&forward, &command).await
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                Err(ConsensusError::Configuration(error.to_string()))
            }
            Err(RaftError::APIError(error)) => Err(Self::unsettled_write(&error)),
            Err(RaftError::Fatal(fatal)) => Err(Self::fatal_error(&fatal)),
        }
    }

    /// Proposes a write on this member only, never forwarding it onward.
    ///
    /// This is what a node must use when it is *already* handling a forwarded
    /// write. The sender forwarded because it believed this node leads; if that
    /// is no longer true, relaying the write a second time is how a redirect
    /// becomes a cycle — A forwards to B, B to C, C back to A — with each hop
    /// spending another request timeout and multiplying load exactly when the
    /// cluster is least able to absorb it.
    ///
    /// Refusing instead keeps redirection to one hop per attempt. The error
    /// names the leader this node currently knows, so the original caller can
    /// retry against it with fresh information rather than chasing a chain.
    pub async fn write_without_forwarding(
        &self,
        command: ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError> {
        match self
            .admitted(|| self.raft.client_write(command.clone()))
            .await
        {
            Ok(response) => Ok(response.data),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                Err(Self::forward_error(&forward))
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                Err(ConsensusError::Configuration(error.to_string()))
            }
            Err(RaftError::APIError(error)) => Err(Self::unsettled_write(&error)),
            Err(RaftError::Fatal(fatal)) => Err(Self::fatal_error(&fatal)),
        }
    }

    /// Ensures a subsequent local read observes every committed write.
    ///
    /// On the leader this confirms leadership with a quorum and waits for the
    /// state machine to catch up. On a follower it asks the leader for the log
    /// position to wait for, which is a read-index barrier rather than a
    /// weakened consistency level.
    pub async fn ensure_read_consistency(&self) -> Result<(), ConsensusError> {
        match self.raft.ensure_linearizable(ReadPolicy::ReadIndex).await {
            Ok(_) => Ok(()),
            Err(RaftError::APIError(LinearizableReadError::ForwardToLeader(forward))) => {
                self.forward_read_barrier(&forward).await
            }
            Err(RaftError::APIError(LinearizableReadError::QuorumNotEnough(error))) => {
                Err(ConsensusError::QuorumUnavailable(error.to_string()))
            }
            Err(RaftError::Fatal(fatal)) => Err(Self::fatal_error(&fatal)),
        }
    }

    /// Returns the log position a linearizable read must observe.
    ///
    /// This is the leader-side half of the read barrier.
    pub async fn read_barrier_index(&self) -> Result<Option<u64>, ConsensusError> {
        match self.raft.ensure_linearizable(ReadPolicy::ReadIndex).await {
            Ok(read_log_id) => Ok(Some(read_log_id.index())),
            Err(RaftError::APIError(LinearizableReadError::ForwardToLeader(forward))) => {
                Err(Self::forward_error(&forward))
            }
            Err(RaftError::APIError(LinearizableReadError::QuorumNotEnough(error))) => {
                Err(ConsensusError::QuorumUnavailable(error.to_string()))
            }
            Err(RaftError::Fatal(fatal)) => Err(Self::fatal_error(&fatal)),
        }
    }

    async fn forward_write(
        &self,
        forward: &ForwardToLeader<RecordStoreTypeConfig>,
        command: &ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError> {
        let (leader, address) = Self::leader_address(forward)?;
        let forwarder = self.forwarder.read().await.clone();
        let Some(forwarder) = forwarder else {
            return Err(ConsensusError::NotLeader { leader, address });
        };
        debug!(
            leader,
            command = command.name(),
            "forwarding metadata write"
        );
        forwarder.forward_write(leader, &address, command).await
    }

    async fn forward_read_barrier(
        &self,
        forward: &ForwardToLeader<RecordStoreTypeConfig>,
    ) -> Result<(), ConsensusError> {
        let (leader, address) = Self::leader_address(forward)?;
        let forwarder = self.forwarder.read().await.clone();
        let Some(forwarder) = forwarder else {
            return Err(ConsensusError::NotLeader { leader, address });
        };
        let index = forwarder.forward_read_barrier(leader, &address).await?;
        if let Some(index) = index {
            self.raft
                .wait(Some(self.settings.operation_timeout))
                .applied_index_at_least(Some(index), "metadata read barrier")
                .await
                .map_err(|error| ConsensusError::QuorumUnavailable(error.to_string()))?;
        }
        Ok(())
    }

    fn leader_address(
        forward: &ForwardToLeader<RecordStoreTypeConfig>,
    ) -> Result<(MemberId, String), ConsensusError> {
        match (forward.leader_id, forward.leader_node.as_ref()) {
            // This member leads but no quorum has acknowledged it recently, as
            // right after an election. It is not a redirect: there is nobody
            // else to send the request to.
            _ if forward.reason == ForwardReason::LeaseExpired => {
                Err(ConsensusError::QuorumUnavailable(
                    "this member leads but no quorum has acknowledged it yet".into(),
                ))
            }
            (Some(leader), Some(node)) => Ok((leader, node.addr.clone())),
            _ => Err(ConsensusError::NoLeader),
        }
    }

    fn forward_error(forward: &ForwardToLeader<RecordStoreTypeConfig>) -> ConsensusError {
        match Self::leader_address(forward) {
            Ok((leader, address)) => ConsensusError::NotLeader { leader, address },
            Err(error) => error,
        }
    }

    /// Runs a proposal, retrying it here while this member's leader lease is
    /// not yet established.
    ///
    /// A new leader refuses proposals until a quorum has acknowledged it, which
    /// takes about one heartbeat after an election. The refusal comes before the
    /// entry is appended, so retrying cannot commit anything twice. The wait is
    /// bounded by the operation timeout; after that the refusal is returned.
    async fn admitted<T, F, Fut>(&self, mut propose: F) -> Result<T, WriteFailure>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, WriteFailure>>,
    {
        let deadline = tokio::time::Instant::now() + self.settings.operation_timeout;
        let pause = Duration::from_millis(self.settings.heartbeat_interval_millis);
        loop {
            match propose().await {
                Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward)))
                    if forward.reason == ForwardReason::LeaseExpired
                        && tokio::time::Instant::now() + pause < deadline =>
                {
                    tokio::time::sleep(pause).await;
                }
                outcome => return outcome,
            }
        }
    }

    /// Maps the write outcomes that leave the commit status unknown.
    ///
    /// A discarded entry may still have committed through another leader, so
    /// this is never reported as a definite failure.
    fn unsettled_write(error: &ClientWriteError<RecordStoreTypeConfig>) -> ConsensusError {
        match error {
            ClientWriteError::LogEntryDiscarded(_) => {
                ConsensusError::QuorumUnavailable(error.to_string())
            }
            _ => ConsensusError::Internal(error.to_string()),
        }
    }

    fn fatal_error(fatal: &Fatal<RecordStoreTypeConfig>) -> ConsensusError {
        ConsensusError::Stopped(fatal.to_string())
    }

    /// Returns this member's leadership term, or `None` if it is not the leader.
    ///
    /// The term is a fence for work that a leader schedules for the cluster.
    /// Holding leadership at the start of a pass is not enough: a pass takes
    /// long enough to lose leadership partway through, and every write below
    /// this layer would then be forwarded to the *new* leader, so a deposed
    /// coordinator would keep committing decisions the current one is also
    /// making. Capturing the term makes that detectable.
    pub async fn leadership_term(&self) -> Option<u64> {
        let metrics = self.raft.metrics().borrow_watched().clone();
        (metrics.state == ServerState::Leader && metrics.current_leader == Some(metrics.id))
            .then_some(metrics.current_term)
    }

    /// Proposes a write that is only valid while this member leads a given term.
    ///
    /// Unlike [`Self::write`], this never forwards. Forwarding is right for a
    /// client request, which only wants the write to happen somewhere; it is
    /// wrong for a leader-elected scheduler, whose authority to decide is
    /// exactly what it just lost.
    pub async fn write_as_leader(
        &self,
        term: u64,
        command: ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError> {
        if self.leadership_term().await != Some(term) {
            return Err(ConsensusError::NoLeader);
        }
        match self
            .admitted(|| self.raft.client_write(command.clone()))
            .await
        {
            Ok(response) => Ok(response.data),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(_))) => {
                Err(ConsensusError::NoLeader)
            }
            Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(error))) => {
                Err(ConsensusError::Configuration(error.to_string()))
            }
            Err(RaftError::APIError(error)) => Err(Self::unsettled_write(&error)),
            Err(RaftError::Fatal(fatal)) => Err(Self::fatal_error(&fatal)),
        }
    }

    /// Returns whether this member is currently the leader.
    pub async fn is_leader(&self) -> bool {
        let metrics = self.raft.metrics().borrow_watched().clone();
        metrics.state == ServerState::Leader && metrics.current_leader == Some(self.member_id())
    }

    /// Returns the current leader's member identifier and address.
    pub async fn current_leader(&self) -> Option<(MemberId, String)> {
        let metrics = self.raft.metrics().borrow_watched().clone();
        let leader = metrics.current_leader?;
        let address = metrics
            .membership_config
            .membership()
            .get_node(&leader)
            .map(|node| node.addr.clone())
            .unwrap_or_default();
        Some((leader, address))
    }

    /// Waits until a leader is elected or the timeout elapses.
    pub async fn wait_for_leader(&self, timeout: Duration) -> Result<MemberId, ConsensusError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut metrics = self.raft.metrics();
        loop {
            if let Some(leader) = metrics.borrow_watched().current_leader {
                return Ok(leader);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(ConsensusError::NoLeader);
            }
            if tokio::time::timeout(remaining, metrics.changed())
                .await
                .is_err()
            {
                return Err(ConsensusError::NoLeader);
            }
        }
    }

    /// Returns the current quorum and leadership view.
    pub async fn quorum(&self) -> MetadataQuorum {
        let metrics: RaftMetrics<RecordStoreTypeConfig> =
            self.raft.metrics().borrow_watched().clone();
        let membership = metrics.membership_config.membership();
        let voters: Vec<MemberId> = membership.voter_ids().collect();
        let replication = metrics.replication.clone().unwrap_or_default();
        let mut members = Vec::new();
        for (member_id, node) in membership.nodes() {
            let voter = voters.contains(member_id);
            let reachable = if *member_id == metrics.id {
                Some(true)
            } else if metrics.state == ServerState::Leader {
                Some(replication.get(member_id).is_some_and(Option::is_some))
            } else if metrics.current_leader == Some(*member_id) {
                // A follower is in contact with the leader by definition: it is
                // receiving the append-entries that keep it a follower.
                Some(true)
            } else {
                // Only the leader observes replication health. Reporting an
                // unobserved peer as unreachable made every healthy cluster read
                // as degraded from any follower.
                None
            };
            members.push(ConsensusMemberStatus {
                member_id: *member_id,
                address: node.addr.clone(),
                voter,
                reachable,
            });
        }
        let voter_count = u32::try_from(voters.len()).unwrap_or(u32::MAX);
        // Only a leader has observed every peer, so only a leader reports a count.
        let healthy_voters = (metrics.state == ServerState::Leader).then(|| {
            u32::try_from(
                members
                    .iter()
                    .filter(|member| member.voter && member.reachable == Some(true))
                    .count(),
            )
            .unwrap_or(u32::MAX)
        });
        let leader_label = metrics.current_leader.map(|leader| {
            membership
                .get_node(&leader)
                .map_or_else(|| leader.to_string(), |node| node.addr.clone())
        });
        let mut status = QuorumStatus::evaluate(voter_count, healthy_voters, leader_label);
        if metrics.state != ServerState::Leader && metrics.current_leader.is_none() {
            status.writable = false;
            status.health = status.health.worst(ClusterHealth::Unavailable);
        }
        MetadataQuorum {
            status,
            role: server_state_name(metrics.state).to_owned(),
            member_id: metrics.id,
            applied_index: metrics.last_applied.map(|log_id| log_id.index),
            last_log_index: metrics.last_log_index,
            snapshot_index: metrics.snapshot.map(|log_id| log_id.index),
            members,
        }
    }

    /// Handles an append-entries request received over internal RPC.
    pub async fn handle_append_entries(
        &self,
        request: AppendEntriesRequest<RecordStoreTypeConfig>,
    ) -> Result<AppendEntriesResponse<RecordStoreTypeConfig>, ConsensusError> {
        self.raft
            .append_entries(request)
            .await
            .map(AppendEntriesResponse::from)
            .map_err(|error| ConsensusError::Internal(error.to_string()))
    }

    /// Handles a vote request received over internal RPC.
    pub async fn handle_vote(
        &self,
        request: VoteRequest<RecordStoreTypeConfig>,
    ) -> Result<VoteResponse<RecordStoreTypeConfig>, ConsensusError> {
        self.raft
            .vote(request)
            .await
            .map_err(|error| ConsensusError::Internal(error.to_string()))
    }

    /// Handles a snapshot installation chunk received over internal RPC.
    pub async fn handle_install_snapshot(
        &self,
        request: InstallSnapshotRequest<RecordStoreTypeConfig>,
    ) -> Result<InstallSnapshotResponse<RecordStoreTypeConfig>, ConsensusError> {
        ChunkedSnapshotReceiver::install_snapshot(&self.raft, request)
            .await
            .map_err(|error| ConsensusError::Internal(error.to_string()))
    }

    /// Requests an immediate snapshot, used by administrative tooling.
    pub async fn trigger_snapshot(&self) -> Result<(), ConsensusError> {
        self.raft
            .trigger()
            .snapshot()
            .await
            .map_err(|error| ConsensusError::Stopped(error.to_string()))
    }

    /// Stops the consensus engine.
    pub async fn shutdown(&self) {
        if let Err(error) = self.raft.shutdown().await {
            warn!(%error, "metadata consensus shutdown reported an error");
        }
    }
}

const fn server_state_name(state: ServerState) -> &'static str {
    match state {
        ServerState::Learner => "learner",
        ServerState::Follower => "follower",
        ServerState::Candidate => "candidate",
        ServerState::Leader => "leader",
        ServerState::Shutdown => "shutdown",
    }
}

/// Turns a rejection into a consensus error, for callers that only want errors.
#[must_use]
pub fn rejection_error(kind: RejectionKind, message: impl Into<String>) -> ConsensusError {
    ConsensusError::Rejected(CommandRejection {
        kind,
        message: message.into(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::command::ClusterWrite;

    fn settings() -> ConsensusSettings {
        ConsensusSettings::new(1, "127.0.0.1:7603", "/tmp/record-store-consensus")
    }

    /// The shipped defaults have to satisfy the same rules an operator's
    /// overrides do, and they have to satisfy openraft's own validation.
    #[test]
    fn the_conservative_defaults_are_themselves_valid() {
        let settings = settings();
        settings.validate().expect("defaults must validate");
        settings.raft_config().expect("raft must accept defaults");
    }

    /// Releasing a streamed payload is only safe when the commit provably never
    /// entered the log. Every error that can occur *after* an entry was appended
    /// has to classify as ambiguous, or an ambiguous outcome would be treated as
    /// a failure and the payload of a committed object would be deleted.
    #[test]
    fn only_failures_that_precede_the_proposal_are_treated_as_definite() {
        let definite: Vec<ConsensusError> = vec![
            ConsensusError::NoLeader,
            ConsensusError::NotLeader {
                leader: 2,
                address: "127.0.0.1:7603".into(),
            },
            ConsensusError::Configuration("bad".into()),
            rejection_error(RejectionKind::BucketNotFound, "no such bucket"),
        ];
        for error in definite {
            assert!(
                error.definitely_not_committed(),
                "{error} stops before the proposal and must be definite"
            );
        }

        let ambiguous: Vec<ConsensusError> = vec![
            ConsensusError::Forward("response lost".into()),
            ConsensusError::Stopped("engine stopped".into()),
            ConsensusError::QuorumUnavailable("no quorum".into()),
            ConsensusError::Internal("unexpected".into()),
        ];
        for error in ambiguous {
            assert!(
                !error.definitely_not_committed(),
                "{error} can happen after the entry was appended and must stay ambiguous"
            );
        }
    }

    #[test]
    fn a_member_identifier_of_zero_is_refused() {
        let mut settings = settings();
        settings.member_id = 0;
        assert!(matches!(
            settings.validate(),
            Err(ConsensusError::Configuration(_))
        ));
    }

    /// An empty advertise address would leave peers unable to reach this node
    /// while the node itself reported a healthy start.
    #[test]
    fn a_blank_advertise_address_is_refused_including_when_it_is_only_spaces() {
        for address in ["", "   ", "\t"] {
            let mut settings = settings();
            settings.advertise_address = address.to_owned();
            assert!(
                matches!(settings.validate(), Err(ConsensusError::Configuration(_))),
                "accepted blank address {address:?}"
            );
        }
    }

    /// Election timeouts that crowd the heartbeat cause members to call
    /// elections against a leader that is actually alive, so the ordering rule
    /// is a stability requirement rather than a style preference.
    #[test]
    fn election_timeouts_must_leave_room_for_heartbeats() {
        let mut crowded = settings();
        crowded.heartbeat_interval_millis = 500;
        crowded.election_timeout_min_millis = 1_000;
        assert!(
            matches!(crowded.validate(), Err(ConsensusError::Configuration(_))),
            "a minimum equal to twice the heartbeat must be refused"
        );

        let mut just_enough = crowded.clone();
        just_enough.election_timeout_min_millis = 1_001;
        just_enough.election_timeout_max_millis = 2_000;
        just_enough
            .validate()
            .expect("one millisecond above twice the heartbeat is acceptable");
    }

    #[test]
    fn election_timeout_bounds_must_be_ordered() {
        let mut settings = settings();
        settings.election_timeout_max_millis = settings.election_timeout_min_millis;
        assert!(matches!(
            settings.validate(),
            Err(ConsensusError::Configuration(_))
        ));
    }

    #[test]
    fn a_zero_heartbeat_interval_is_refused() {
        let mut settings = settings();
        settings.heartbeat_interval_millis = 0;
        assert!(matches!(
            settings.validate(),
            Err(ConsensusError::Configuration(_))
        ));
    }

    /// Without a snapshot threshold the log grows without bound, so a zero is a
    /// configuration error rather than a way to disable compaction.
    #[test]
    fn compaction_cannot_be_disabled_by_setting_the_threshold_to_zero() {
        let mut settings = settings();
        settings.snapshot_logs_threshold = 0;
        let Err(ConsensusError::Configuration(message)) = settings.validate() else {
            panic!("a zero snapshot threshold must be refused");
        };
        assert!(message.contains("compacted"), "{message}");
    }

    #[test]
    fn a_rejection_keeps_its_category_when_raised_as_a_consensus_error() {
        let error = rejection_error(RejectionKind::BucketNotFound, "no such bucket");
        let ConsensusError::Rejected(rejection) = error else {
            panic!("expected a rejection");
        };
        assert_eq!(rejection.kind, RejectionKind::BucketNotFound);
        assert_eq!(rejection.message, "no such bucket");
    }

    /// A single member that has initialized itself leads its own group, and the
    /// quorum view has to say so: an operator reading "no leader" on a healthy
    /// node would start chasing a problem that is not there.
    #[tokio::test]
    async fn a_single_member_leads_its_own_group() {
        let (_directory, consensus) = crate::test_support::consensus().await;

        assert!(consensus.is_initialized().await.expect("initialized"));
        assert!(consensus.is_leader().await);
        assert_eq!(
            consensus.current_leader().await.map(|(member, _)| member),
            Some(1)
        );

        let quorum = consensus.quorum().await;
        assert_eq!(quorum.member_id, 1);
        assert_eq!(quorum.members.len(), 1);
        assert!(quorum.members[0].voter);
        assert_eq!(quorum.role, "leader");
    }

    /// Initialization is idempotent so a restarted node does not create a second
    /// cluster identity by calling it again.
    #[tokio::test]
    async fn initializing_an_already_initialized_group_is_accepted() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        consensus
            .initialize_single_member()
            .await
            .expect("a second initialization must be accepted");
        assert!(consensus.is_initialized().await.expect("initialized"));
    }

    /// A read barrier is what makes a follower's read linearizable. On the
    /// leader it must still resolve rather than blocking forever.
    #[tokio::test]
    async fn a_read_barrier_resolves_on_the_leader() {
        let (_directory, consensus) = crate::test_support::consensus().await;

        consensus
            .ensure_read_consistency()
            .await
            .expect("read barrier");
        let index = consensus.read_barrier_index().await.expect("barrier index");
        assert!(index.is_some(), "a committed group has a barrier index");
    }

    /// A committed write has to be visible in the applied state, which is what
    /// every local read depends on.
    #[tokio::test]
    async fn a_committed_write_advances_the_applied_state() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        let before = consensus.quorum().await.applied_index;

        consensus
            .write(ClusterWrite::Noop)
            .await
            .expect("commit a no-op");

        let after = consensus.quorum().await.applied_index;
        assert!(
            after > before,
            "committing must advance the applied index: {before:?} -> {after:?}"
        );
    }

    /// Waiting for a leader must return promptly when one already leads, rather
    /// than always burning its whole timeout.
    #[tokio::test]
    async fn waiting_for_a_leader_returns_immediately_when_one_leads() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        consensus
            .wait_for_leader(Duration::from_secs(5))
            .await
            .expect("a leader is already elected");
    }

    /// Snapshotting compacts the log. Triggering it on a live group must succeed
    /// rather than being reserved for some internal path.
    #[tokio::test]
    async fn a_snapshot_can_be_triggered_on_a_live_group() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        consensus.write(ClusterWrite::Noop).await.expect("commit");
        consensus.trigger_snapshot().await.expect("snapshot");
    }

    /// Shutdown has to stop the group cleanly; a raft that keeps running after
    /// the node was told to stop would keep mutating durable state.
    #[tokio::test]
    async fn a_group_can_be_shut_down() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        consensus.shutdown().await;
    }

    /// The applied state is the catalog every local read consults, so the handle
    /// has to be reachable from the consensus surface.
    #[tokio::test]
    async fn the_applied_state_is_reachable() {
        let (_directory, consensus) = crate::test_support::consensus().await;
        let state = consensus.state();
        state
            .applied_state()
            .await
            .expect("the applied position is readable");
    }
}
