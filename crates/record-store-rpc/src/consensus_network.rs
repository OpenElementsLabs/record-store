//! Consensus transport over internal RPC.
//!
//! Consensus messages are carried as opaque payloads. Mirroring an external
//! library's internal message shapes in a protobuf contract would create a
//! second source of truth for a protocol Record Store does not own; the protocol version
//! carried on every connection is what guards compatibility instead.

use std::sync::Arc;

use async_trait::async_trait;
use openraft::{
    RaftNetworkFactory,
    error::{NetworkError, RPCError, RaftError, Unreachable},
    network::RPCOption,
    raft::{AppendEntriesRequest, VoteRequest, VoteResponse},
};
use openraft_legacy::network_v1::{
    Adapter, AppendEntriesResponse, InstallSnapshotError, InstallSnapshotRequest,
    InstallSnapshotResponse, RaftNetwork,
};
use record_store_consensus::{
    ClusterWrite, ClusterWriteResponse, ConsensusError, LeaderForwarder, MemberId, MemberNode,
    RecordStoreTypeConfig, SnapshotData,
};

type Config = RecordStoreTypeConfig;
use record_store_protocol::consensus_v1::{
    ConsensusEnvelope, ForwardWriteRequest, ReadBarrierRequest,
};
use tracing::debug;

use crate::{client::PeerPool, trace::TraceContext};

/// Message kinds carried over the consensus transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsensusCall {
    AppendEntries,
    Vote,
    InstallSnapshot,
}

/// Creates consensus connections to peers.
#[derive(Clone)]
pub struct ConsensusNetwork {
    pool: Arc<PeerPool>,
}

impl ConsensusNetwork {
    /// Creates a factory over a peer pool.
    #[must_use]
    pub const fn new(pool: Arc<PeerPool>) -> Self {
        Self { pool }
    }
}

/// One consensus connection to a single peer.
pub struct ConsensusConnection {
    pool: Arc<PeerPool>,
    address: String,
}

impl ConsensusConnection {
    async fn call<Request, Response>(
        &self,
        kind: ConsensusCall,
        request: &Request,
    ) -> Result<Response, String>
    where
        Request: serde::Serialize,
        Response: serde::de::DeserializeOwned,
    {
        let payload = serde_json::to_vec(request).map_err(|error| error.to_string())?;
        let mut client = self
            .pool
            .consensus(&self.address)
            .await
            .map_err(|error| error.to_string())?;
        let envelope = self
            .pool
            .envelope(ConsensusEnvelope { payload }, &TraceContext::root())
            .await;
        let reply = match kind {
            ConsensusCall::AppendEntries => client.append_entries(envelope).await,
            ConsensusCall::Vote => client.vote(envelope).await,
            ConsensusCall::InstallSnapshot => client.install_snapshot(envelope).await,
        }
        .map_err(|status| format!("{}: {}", status.code(), status.message()))?;
        serde_json::from_slice(&reply.into_inner().payload).map_err(|error| error.to_string())
    }
}

fn unreachable<E: std::error::Error + 'static>(error: E) -> RPCError<Config, RaftError<Config>> {
    RPCError::Unreachable(Unreachable::new(&error))
}

impl RaftNetwork<Config> for ConsensusConnection {
    async fn append_entries(
        &mut self,
        request: AppendEntriesRequest<Config>,
        _option: RPCOption,
    ) -> Result<AppendEntriesResponse<Config>, RPCError<Config, RaftError<Config>>> {
        self.call(ConsensusCall::AppendEntries, &request)
            .await
            .map_err(|reason| unreachable(std::io::Error::other(reason)))
    }

    async fn vote(
        &mut self,
        request: VoteRequest<Config>,
        _option: RPCOption,
    ) -> Result<VoteResponse<Config>, RPCError<Config, RaftError<Config>>> {
        self.call(ConsensusCall::Vote, &request)
            .await
            .map_err(|reason| unreachable(std::io::Error::other(reason)))
    }

    async fn install_snapshot(
        &mut self,
        request: InstallSnapshotRequest<Config>,
        _option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<Config>,
        RPCError<Config, RaftError<Config, InstallSnapshotError>>,
    > {
        self.call(ConsensusCall::InstallSnapshot, &request)
            .await
            .map_err(|reason| RPCError::Network(NetworkError::new(&std::io::Error::other(reason))))
    }
}

impl RaftNetworkFactory<Config> for ConsensusNetwork {
    /// The v1 transport, adapted: snapshots still travel in chunks, so the
    /// messages on the wire keep the shape they had before.
    type Network = Adapter<Config, ConsensusConnection, SnapshotData>;

    async fn new_client(&mut self, target: MemberId, node: &MemberNode) -> Self::Network {
        debug!(target, address = %node.addr, "creating consensus connection");
        ConsensusConnection {
            pool: Arc::clone(&self.pool),
            address: node.addr.clone(),
        }
        .into_v2()
    }
}

/// Forwards metadata writes and read barriers to the current leader.
pub struct RpcLeaderForwarder {
    pool: Arc<PeerPool>,
}

impl RpcLeaderForwarder {
    /// Creates a forwarder over a peer pool.
    #[must_use]
    pub const fn new(pool: Arc<PeerPool>) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl LeaderForwarder for RpcLeaderForwarder {
    async fn forward_write(
        &self,
        leader: MemberId,
        address: &str,
        command: &ClusterWrite,
    ) -> Result<ClusterWriteResponse, ConsensusError> {
        let encoded = serde_json::to_vec(command)
            .map_err(|error| ConsensusError::Forward(error.to_string()))?;
        let mut client = self
            .pool
            .consensus(address)
            .await
            .map_err(|error| ConsensusError::Forward(error.to_string()))?;
        let request = self
            .pool
            .envelope(
                ForwardWriteRequest { command: encoded },
                &TraceContext::root(),
            )
            .await;
        let response = client
            .forward_write(request)
            .await
            .map_err(|status| {
                ConsensusError::Forward(format!(
                    "leader {leader} at {address} returned {}: {}",
                    status.code(),
                    status.message()
                ))
            })?
            .into_inner();
        serde_json::from_slice(&response.response)
            .map_err(|error| ConsensusError::Forward(error.to_string()))
    }

    async fn forward_read_barrier(
        &self,
        leader: MemberId,
        address: &str,
    ) -> Result<Option<u64>, ConsensusError> {
        let mut client = self
            .pool
            .consensus(address)
            .await
            .map_err(|error| ConsensusError::Forward(error.to_string()))?;
        let request = self
            .pool
            .envelope(ReadBarrierRequest {}, &TraceContext::root())
            .await;
        let response = client
            .read_barrier(request)
            .await
            .map_err(|status| {
                ConsensusError::Forward(format!(
                    "leader {leader} at {address} returned {}: {}",
                    status.code(),
                    status.message()
                ))
            })?
            .into_inner();
        Ok(response.has_index.then_some(response.index))
    }
}
