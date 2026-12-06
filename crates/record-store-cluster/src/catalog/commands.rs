use std::collections::BTreeSet;

use record_store_core::{NodeId, ObjectId, Timestamp};
use redb::{ReadableTable, WriteTransaction};

use crate::{
    command::{ClusterCommand, ClusterIdentity, ClusterOutcome},
    config::ClusterConfig,
    credentials::{JoinToken, NodeCredential},
    replica::{PayloadPlacement, ReplicaState, Tombstone},
    tasks::{ClusterOperation, ReplicaTask, ReplicaTaskState},
    topology::{ClusterTopology, NodeRecord, NodeState, TopologyError},
};

use crate::catalog::codec::{
    adjust_counter, count_voters, get, get_raw, next_member_id, put, put_raw, read_nodes, remove,
    require_config, require_node, require_placement, require_task, set_counter,
};
use crate::catalog::keys::{
    node_replica_key, prefix_successor, replica_state_code, task_object_key, task_queue_key,
};
use crate::catalog::schema::{
    ACTIVE_TASKS, CLUSTER_MAP_EPOCH, CONFIG, IDENTITY, JOIN_TOKENS, LOGICAL_BYTES, NEXT_MEMBER_ID,
    NODE_BY_MEMBER, NODE_CREDENTIALS, NODE_REPLICAS, NODES, OPERATIONS, PARKED_TASKS,
    PHYSICAL_BYTES, PLACEMENT_COUNT, PLACEMENTS, SINGLETON, STORAGE_POLICIES, TASK_BY_OBJECT,
    TASK_QUEUE, TASKS, TOMBSTONE_COUNT, TOMBSTONES, UNAVAILABLE_PAYLOADS, UNDER_REPLICATED,
};
use crate::catalog::*;

///
/// Applies one command inside a caller-provided transaction.
///
/// Keeping the transaction external is what allows a consensus state machine to
/// persist the applied log position atomically with the state change, so a crash
/// can never apply an entry twice or lose it.
pub fn apply_command_tx(
    write: &WriteTransaction,
    command: ClusterCommand,
) -> CatalogResult<ClusterOutcome> {
    match command {
        ClusterCommand::InitializeCluster { identity, config } => {
            initialize_cluster(write, identity, *config)
        }
        ClusterCommand::RecordRecovery {
            recovery_id,
            reason,
            at,
        } => {
            let mut identity: ClusterIdentity =
                get(write, IDENTITY, SINGLETON)?.ok_or(ClusterCatalogError::NotInitialized)?;
            // The generation advances and the lineage is replaced. Both matter:
            // the generation says authority was rebuilt, and the lineage says
            // *which* rebuild this is, so two independent recoveries of one
            // cluster can be told apart rather than quietly coexisting.
            identity.recovery_generation = identity.recovery_generation.saturating_add(1);
            identity.recovery_id = Some(recovery_id);
            identity.recovered_at = Some(at);
            put(write, IDENTITY, SINGLETON, &identity)?;
            // Placement decisions made before authority was rebuilt must not be
            // mistaken for current ones.
            advance_cluster_map_epoch(write)?;
            let _ = reason;
            Ok(ClusterOutcome::Identity(Box::new(identity)))
        }
        ClusterCommand::UpdateConfig { config, at: _ } => {
            config.validate()?;
            put(write, CONFIG, SINGLETON, &*config)?;
            advance_cluster_map_epoch(write)?;
            Ok(ClusterOutcome::Config(config))
        }
        ClusterCommand::RegisterNode { registration, at } => {
            register_node(write, *registration, at)
        }
        ClusterCommand::Heartbeat {
            node_id,
            capacity,
            activity,
            at,
        } => {
            let mut node = require_node(write, node_id)?;
            node.capacity = capacity;
            node.activity = activity;
            node.last_heartbeat_at = Some(at);
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            Ok(ClusterOutcome::Node(Box::new(node)))
        }
        ClusterCommand::UpdateNodeDescriptor {
            node_id,
            rpc_address,
            s3_endpoint,
            management_endpoint,
            versions,
            storage_class,
            failure_domain,
            started_at,
            at,
        } => {
            let mut node = require_node(write, node_id)?;
            node.rpc_address = rpc_address;
            node.s3_endpoint = s3_endpoint;
            node.management_endpoint = management_endpoint;
            node.protocol = versions.protocol;
            node.software_version = versions.software.clone();
            node.storage_format_version = versions.storage_format;
            node.storage_class = storage_class;
            node.failure_domain = failure_domain;
            node.started_at = started_at;
            node.last_heartbeat_at = Some(at);
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            advance_cluster_map_epoch(write)?;
            Ok(ClusterOutcome::Node(Box::new(node)))
        }
        ClusterCommand::SetNodeState {
            node_id,
            state,
            reason,
            at,
        } => {
            let mut node = require_node(write, node_id)?;
            let changed = node.transition(state, reason, at)?;
            if state == NodeState::Decommissioned {
                node.metadata_voter = false;
            }
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            if changed {
                advance_cluster_map_epoch(write)?;
                recount_durability(write)?;
            }
            Ok(ClusterOutcome::Node(Box::new(node)))
        }
        ClusterCommand::RegisterDevice {
            node_id,
            mut device,
            at: _,
        } => {
            let mut node = require_node(write, node_id)?;
            if device.node_id != node_id {
                return Err(crate::device::DeviceError::WrongNode {
                    device: device.id,
                    expected: node_id,
                    actual: device.node_id,
                }
                .into());
            }
            device.capacity.validate()?;
            // A node with no registered devices is served by an implicit one
            // covering its data directory, synthesized into the topology view.
            // That synthesis only happens while the list is empty, so gaining a
            // second drive would otherwise make the first disappear from
            // placement while its replicas still exist.
            node.ensure_legacy_device();
            if let Some(existing) = node.device(device.id) {
                // Refreshing discovery information must not reset durable
                // administrative intent such as Draining or Maintenance.
                device.state = existing.state;
            }
            match node.device_mut(device.id) {
                Some(existing) => *existing = (*device).clone(),
                None => node.devices.push((*device).clone()),
            }
            node.devices.sort_by_key(|record| record.id);
            node.capacity = crate::topology::NodeCapacity::from_devices(&node.devices);
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            advance_cluster_map_epoch(write)?;
            Ok(ClusterOutcome::Device(device))
        }
        ClusterCommand::PutStoragePolicy { policy, at: _ } => {
            policy
                .validate()
                .map_err(|error| ClusterCatalogError::Database {
                    operation: "validate storage policy",
                    reason: error.to_string(),
                })?;
            put(
                write,
                STORAGE_POLICIES,
                policy.class.as_str().as_bytes(),
                &*policy,
            )?;
            // A policy decides where data belongs, so changing one is a
            // placement change and the map generation has to move with it.
            advance_cluster_map_epoch(write)?;
            Ok(ClusterOutcome::StoragePolicy(policy))
        }
        ClusterCommand::DeleteStoragePolicy { class, at: _ } => {
            if class == crate::topology::StorageClass::default() {
                return Err(ClusterCatalogError::Database {
                    operation: "delete storage policy",
                    reason: "the default storage policy cannot be removed".into(),
                });
            }
            let mut table = write
                .open_table(STORAGE_POLICIES)
                .map_err(|error| backend("open storage policies", error))?;
            table
                .remove(class.as_str().as_bytes())
                .map_err(|error| backend("remove storage policy", error))?;
            drop(table);
            advance_cluster_map_epoch(write)?;
            Ok(ClusterOutcome::None)
        }
        ClusterCommand::SetDeviceState {
            node_id,
            device_id,
            state,
            at: _,
        } => {
            let mut node = require_node(write, node_id)?;
            if state == crate::device::DeviceState::SafeToRemove
                && device_replica_count(write, node_id, device_id)? > 0
            {
                return Err(ClusterCatalogError::Database {
                    operation: "mark device safe to remove",
                    reason: "device still owns replica records; evacuation is incomplete".into(),
                });
            }
            let device = node
                .device_mut(device_id)
                .ok_or(ClusterCatalogError::DeviceNotFound { node_id, device_id })?;
            let changed = device.transition(state)?;
            let outcome = device.clone();
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            if changed {
                advance_cluster_map_epoch(write)?;
                recount_durability(write)?;
            }
            Ok(ClusterOutcome::Device(Box::new(outcome)))
        }
        ClusterCommand::SetNodeMetadataVoter {
            node_id,
            voter,
            at: _,
        } => {
            let mut node = require_node(write, node_id)?;
            let changed = node.metadata_voter != voter;
            node.metadata_voter = voter;
            put(write, NODES, node_id.as_uuid().as_bytes(), &node)?;
            let _ = changed;
            Ok(ClusterOutcome::Node(Box::new(node)))
        }
        ClusterCommand::ForgetNode { node_id } => forget_node(write, node_id),
        ClusterCommand::PutPlacement { placement } => put_placement(write, *placement),
        ClusterCommand::UpsertReplica {
            object_id,
            replica,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            placement.upsert_replica(*replica, at);
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::SetReplicaState {
            object_id,
            node_id,
            state,
            checksum,
            verified,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            {
                let replica = placement
                    .replicas
                    .iter_mut()
                    .find(|replica| replica.node_id == node_id)
                    .ok_or(ClusterCatalogError::ReplicaNotFound { object_id, node_id })?;
                let promoted =
                    replica.state != ReplicaState::Healthy && state == ReplicaState::Healthy;
                replica.state = state;
                if checksum.is_some() {
                    replica.checksum = checksum;
                }
                if verified {
                    replica.verified_at = Some(at);
                }
                if promoted {
                    replica.generation = replica.generation.saturating_add(1);
                }
            }
            placement.updated_at = at;
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::SetReplicaStateOnDevice {
            object_id,
            node_id,
            device_id,
            state,
            checksum,
            verified,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            {
                let replica = placement
                    .replicas
                    .iter_mut()
                    .find(|replica| replica.node_id == node_id && replica.device_id == device_id)
                    .ok_or(ClusterCatalogError::ReplicaNotFound { object_id, node_id })?;
                let promoted =
                    replica.state != ReplicaState::Healthy && state == ReplicaState::Healthy;
                replica.state = state;
                if checksum.is_some() {
                    replica.checksum = checksum;
                }
                if verified {
                    replica.verified_at = Some(at);
                }
                if promoted {
                    replica.generation = replica.generation.saturating_add(1);
                }
            }
            placement.updated_at = at;
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::RemoveReplica {
            object_id,
            node_id,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            let removed = placement.remove_replica(node_id, at);
            if removed {
                remove_node_replica(write, node_id, object_id)?;
            }
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::RemoveReplicaFromDevice {
            object_id,
            node_id,
            device_id,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            let removed = placement.remove_replica_on(node_id, device_id, at);
            if removed {
                remove_device_replica(write, node_id, device_id, object_id)?;
            }
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::SetDesiredReplicas {
            object_id,
            desired,
            at,
        } => {
            let mut placement = require_placement(write, object_id)?;
            let before = physical_bytes(&placement);
            placement.desired_replicas = desired;
            placement.updated_at = at;
            write_placement(write, &placement, before)?;
            Ok(ClusterOutcome::Placement(Box::new(placement)))
        }
        ClusterCommand::DeletePlacement { object_id, at } => delete_placement(write, object_id, at),
        ClusterCommand::AcknowledgeTombstone {
            object_id,
            node_id,
            at,
        } => {
            let mut tombstone: Tombstone = get(write, TOMBSTONES, object_id.as_uuid().as_bytes())?
                .ok_or(ClusterCatalogError::TombstoneNotFound(object_id))?;
            tombstone.acknowledge(node_id, at);
            remove_node_replica(write, node_id, object_id)?;
            put(
                write,
                TOMBSTONES,
                object_id.as_uuid().as_bytes(),
                &tombstone,
            )?;
            Ok(ClusterOutcome::Changed(tombstone.completed()))
        }
        ClusterCommand::PurgeTombstone { object_id } => {
            let removed = remove(write, TOMBSTONES, object_id.as_uuid().as_bytes())?;
            if removed {
                adjust_counter(write, TOMBSTONE_COUNT, -1)?;
            }
            Ok(ClusterOutcome::Changed(removed))
        }
        ClusterCommand::EnqueueTask { task } => enqueue_task(write, *task),
        ClusterCommand::ClaimTask {
            task_id,
            node_id,
            lease_seconds,
            at,
        } => {
            let mut task = require_task(write, task_id)?;
            if !matches!(task.state, ReplicaTaskState::Queued) {
                return Ok(ClusterOutcome::Changed(false));
            }
            remove_task_queue_entry(write, &task)?;
            task.claim(node_id, lease_seconds, at);
            insert_task_queue_entry(write, &task)?;
            put(write, TASKS, task_id.as_uuid().as_bytes(), &task)?;
            Ok(ClusterOutcome::Task(Box::new(task)))
        }
        ClusterCommand::CompleteTask {
            task_id,
            node_id,
            fence,
            at,
        } => {
            let mut task = require_task(write, task_id)?;
            // A report from a worker that no longer owns the claim is ignored
            // rather than applied. Applying it would mark a task complete while
            // the node that actually owns it is still copying, and the two
            // workers would then race to publish contradictory placement.
            if let Some(node_id) = node_id
                && !task.holds_claim(node_id, fence)
            {
                return Ok(ClusterOutcome::Changed(false));
            }
            remove_task_queue_entry(write, &task)?;
            let was_active = task.state.active();
            task.complete(at);
            put(write, TASKS, task_id.as_uuid().as_bytes(), &task)?;
            remove_task_object_entry(write, &task)?;
            if was_active {
                adjust_counter(write, ACTIVE_TASKS, -1)?;
            }
            Ok(ClusterOutcome::Task(Box::new(task)))
        }
        ClusterCommand::FailTask {
            task_id,
            node_id,
            fence,
            reason,
            maximum_attempts,
            at,
        } => {
            let mut task = require_task(write, task_id)?;
            // A stale worker's failure must not consume the attempt budget of
            // the claim that replaced it, nor park a task that is progressing.
            if let Some(node_id) = node_id
                && !task.holds_claim(node_id, fence)
            {
                return Ok(ClusterOutcome::Changed(false));
            }
            remove_task_queue_entry(write, &task)?;
            let was_active = task.state.active();
            task.fail(reason, maximum_attempts, at);
            if task.state.active() {
                insert_task_queue_entry(write, &task)?;
            } else {
                remove_task_object_entry(write, &task)?;
                if was_active {
                    adjust_counter(write, ACTIVE_TASKS, -1)?;
                }
                adjust_counter(write, PARKED_TASKS, 1)?;
            }
            put(write, TASKS, task_id.as_uuid().as_bytes(), &task)?;
            Ok(ClusterOutcome::Task(Box::new(task)))
        }
        ClusterCommand::RequeueTask {
            task_id,
            reason,
            at,
        } => {
            let mut task = require_task(write, task_id)?;
            remove_task_queue_entry(write, &task)?;
            let was_active = task.state.active();
            task.requeue(reason, at);
            insert_task_queue_entry(write, &task)?;
            put(write, TASKS, task_id.as_uuid().as_bytes(), &task)?;
            if !was_active {
                adjust_counter(write, ACTIVE_TASKS, 1)?;
                adjust_counter(write, PARKED_TASKS, -1)?;
            }
            Ok(ClusterOutcome::Task(Box::new(task)))
        }
        ClusterCommand::CancelTask {
            task_id,
            reason,
            at,
        } => {
            let mut task = require_task(write, task_id)?;
            remove_task_queue_entry(write, &task)?;
            let was_active = task.state.active();
            task.cancel(reason, at);
            put(write, TASKS, task_id.as_uuid().as_bytes(), &task)?;
            remove_task_object_entry(write, &task)?;
            if was_active {
                adjust_counter(write, ACTIVE_TASKS, -1)?;
            }
            Ok(ClusterOutcome::Task(Box::new(task)))
        }
        ClusterCommand::PurgeTask { task_id } => {
            let Some(task) = get::<ReplicaTask>(write, TASKS, task_id.as_uuid().as_bytes())? else {
                return Ok(ClusterOutcome::Changed(false));
            };
            if task.state.active() {
                return Ok(ClusterOutcome::Changed(false));
            }
            if matches!(task.state, ReplicaTaskState::Parked { .. }) {
                adjust_counter(write, PARKED_TASKS, -1)?;
            }
            remove(write, TASKS, task_id.as_uuid().as_bytes())?;
            Ok(ClusterOutcome::Changed(true))
        }
        ClusterCommand::StartOperation { operation } => {
            put(
                write,
                OPERATIONS,
                operation.id.as_uuid().as_bytes(),
                &*operation,
            )?;
            Ok(ClusterOutcome::Operation(operation))
        }
        ClusterCommand::UpdateOperation {
            operation_id,
            state,
            progress,
            message,
            at,
        } => {
            let mut operation: ClusterOperation =
                get(write, OPERATIONS, operation_id.as_uuid().as_bytes())?
                    .ok_or(ClusterCatalogError::OperationNotFound(operation_id))?;
            operation.state = state;
            operation.progress = progress;
            operation.updated_at = at;
            if message.is_some() {
                operation.message = message;
            }
            if !state.active() && operation.completed_at.is_none() {
                operation.completed_at = Some(at);
            }
            put(
                write,
                OPERATIONS,
                operation_id.as_uuid().as_bytes(),
                &operation,
            )?;
            Ok(ClusterOutcome::Operation(Box::new(operation)))
        }
        ClusterCommand::IssueJoinToken { token } => {
            put(write, JOIN_TOKENS, token.id.as_uuid().as_bytes(), &*token)?;
            Ok(ClusterOutcome::None)
        }
        ClusterCommand::ConsumeJoinToken { token_id, at } => {
            let mut token: JoinToken = get(write, JOIN_TOKENS, token_id.as_uuid().as_bytes())?
                .ok_or(ClusterCatalogError::JoinTokenNotFound(token_id))?;
            // Single use has to be decided here, where every member reaches the
            // same conclusion in the same log position. The admission handler
            // checks the token too, but it does so against an unbarriered local
            // read, so two nodes presenting one token concurrently — or one node
            // retrying against a lagging member — would both pass that check and
            // both be admitted. `at` is the leader's proposal time carried in the
            // log, so expiry is evaluated identically on every member rather than
            // against each member's own clock.
            if token.spent(at) {
                return Err(ClusterCatalogError::JoinTokenNotFound(token_id));
            }
            token.consume();
            put(write, JOIN_TOKENS, token_id.as_uuid().as_bytes(), &token)?;
            Ok(ClusterOutcome::Changed(true))
        }
        ClusterCommand::RevokeJoinToken { token_id, at: _ } => {
            let mut token: JoinToken = get(write, JOIN_TOKENS, token_id.as_uuid().as_bytes())?
                .ok_or(ClusterCatalogError::JoinTokenNotFound(token_id))?;
            token.revoked = true;
            put(write, JOIN_TOKENS, token_id.as_uuid().as_bytes(), &token)?;
            Ok(ClusterOutcome::Changed(true))
        }
        ClusterCommand::PurgeJoinToken { token_id } => {
            let removed = remove(write, JOIN_TOKENS, token_id.as_uuid().as_bytes())?;
            Ok(ClusterOutcome::Changed(removed))
        }
        ClusterCommand::PutNodeCredential { credential } => {
            put(
                write,
                NODE_CREDENTIALS,
                credential.node_id.as_uuid().as_bytes(),
                &*credential,
            )?;
            Ok(ClusterOutcome::None)
        }
        ClusterCommand::SetNodeCredentialDisabled {
            node_id,
            disabled,
            at,
        } => {
            let mut credential: NodeCredential =
                get(write, NODE_CREDENTIALS, node_id.as_uuid().as_bytes())?
                    .ok_or(ClusterCatalogError::CredentialNotFound(node_id))?;
            credential.disabled = disabled;
            credential.rotated_at = Some(at);
            put(
                write,
                NODE_CREDENTIALS,
                node_id.as_uuid().as_bytes(),
                &credential,
            )?;
            Ok(ClusterOutcome::Changed(true))
        }
    }
}

pub(crate) fn initialize_cluster(
    write: &WriteTransaction,
    identity: ClusterIdentity,
    config: ClusterConfig,
) -> CatalogResult<ClusterOutcome> {
    config.validate()?;
    if let Some(existing) = get::<ClusterIdentity>(write, IDENTITY, SINGLETON)? {
        if existing.cluster_id == identity.cluster_id {
            return Ok(ClusterOutcome::Identity(Box::new(existing)));
        }
        return Err(ClusterCatalogError::AlreadyInitialized(existing.cluster_id));
    }
    put(write, IDENTITY, SINGLETON, &identity)?;
    put(write, CONFIG, SINGLETON, &config)?;
    set_counter(write, NEXT_MEMBER_ID, 1)?;
    set_counter(write, CLUSTER_MAP_EPOCH, 1)?;
    Ok(ClusterOutcome::Identity(Box::new(identity)))
}

pub(crate) fn register_node(
    write: &WriteTransaction,
    registration: crate::topology::NodeRegistration,
    at: Timestamp,
) -> CatalogResult<ClusterOutcome> {
    let node_id = registration.node_id;
    if let Some(mut existing) = get::<NodeRecord>(write, NODES, node_id.as_uuid().as_bytes())? {
        // Re-registration after a restart keeps the assigned member identifier
        // and refreshes only what the node can legitimately re-declare.
        existing.protocol = registration.versions.protocol;
        existing.software_version = registration.versions.software.clone();
        existing.storage_format_version = registration.versions.storage_format;
        existing.rpc_address = registration.rpc_address;
        existing.s3_endpoint = registration.s3_endpoint;
        existing.storage_class = registration.storage_class;
        existing.failure_domain = registration.failure_domain;
        existing.capacity = registration.capacity;
        if !registration.devices.is_empty() {
            existing.devices = registration.devices;
        }
        existing.started_at = registration.started_at;
        existing.last_heartbeat_at = Some(at);
        if existing.state == NodeState::Offline
            || existing.state == NodeState::Unreachable
            || existing.state == NodeState::Suspect
        {
            // A returning node must reconcile its replicas before it is trusted,
            // so it re-enters the cluster as Joining rather than Healthy.
            existing.transition(NodeState::Joining, Some("node restarted".into()), at)?;
        }
        let raft_id = existing.raft_id;
        put(write, NODES, node_id.as_uuid().as_bytes(), &existing)?;
        advance_cluster_map_epoch(write)?;
        return Ok(ClusterOutcome::Registration {
            record: Box::new(existing),
            raft_id,
            created: false,
        });
    }
    let raft_id = next_member_id(write)?;
    let voters = count_voters(write)?;
    let config = require_config(write)?;
    let metadata_voter = voters < u32::from(config.metadata_voter_target);
    let record = NodeRecord::joining(registration, raft_id, metadata_voter, at);
    put(write, NODES, node_id.as_uuid().as_bytes(), &record)?;
    advance_cluster_map_epoch(write)?;
    put_raw(
        write,
        NODE_BY_MEMBER,
        &raft_id.to_be_bytes(),
        node_id.as_uuid().as_bytes(),
    )?;
    Ok(ClusterOutcome::Registration {
        record: Box::new(record),
        raft_id,
        created: true,
    })
}

pub(crate) fn forget_node(
    write: &WriteTransaction,
    node_id: NodeId,
) -> CatalogResult<ClusterOutcome> {
    let Some(node) = get::<NodeRecord>(write, NODES, node_id.as_uuid().as_bytes())? else {
        return Ok(ClusterOutcome::Changed(false));
    };
    if node.state != NodeState::Decommissioned {
        return Err(ClusterCatalogError::Topology(
            TopologyError::InvalidStateTransition {
                from: node.state,
                to: NodeState::Decommissioned,
            },
        ));
    }
    if node_replica_count(write, node_id)? > 0 {
        return Err(ClusterCatalogError::Database {
            operation: "forget node",
            reason: "node still owns replica records".into(),
        });
    }
    remove(write, NODES, node_id.as_uuid().as_bytes())?;
    remove(write, NODE_BY_MEMBER, &node.raft_id.to_be_bytes())?;
    remove(write, NODE_CREDENTIALS, node_id.as_uuid().as_bytes())?;
    advance_cluster_map_epoch(write)?;
    Ok(ClusterOutcome::Changed(true))
}

pub(crate) fn advance_cluster_map_epoch(write: &WriteTransaction) -> CatalogResult<u64> {
    let next = crate::catalog::codec::read_counter(write, CLUSTER_MAP_EPOCH)?
        .max(1)
        .saturating_add(1);
    set_counter(write, CLUSTER_MAP_EPOCH, next)?;
    Ok(next)
}

pub(crate) fn put_placement(
    write: &WriteTransaction,
    placement: PayloadPlacement,
) -> CatalogResult<ClusterOutcome> {
    let existing =
        get::<PayloadPlacement>(write, PLACEMENTS, placement.object_id.as_uuid().as_bytes())?;
    let before = existing.as_ref().map_or(0, physical_bytes);
    if existing.is_none() {
        adjust_counter(write, PLACEMENT_COUNT, 1)?;
        adjust_counter(write, LOGICAL_BYTES, i128::from(placement.size))?;
    } else if let Some(previous) = &existing {
        adjust_counter(
            write,
            LOGICAL_BYTES,
            i128::from(placement.size) - i128::from(previous.size),
        )?;
    }
    write_placement(write, &placement, before)?;
    Ok(ClusterOutcome::Placement(Box::new(placement)))
}

pub(crate) fn delete_placement(
    write: &WriteTransaction,
    object_id: ObjectId,
    at: Timestamp,
) -> CatalogResult<ClusterOutcome> {
    let Some(placement) =
        get::<PayloadPlacement>(write, PLACEMENTS, object_id.as_uuid().as_bytes())?
    else {
        // Deleting an unknown payload is a no-op, which keeps the operation
        // idempotent when a delete is retried after a leader change.
        return Ok(ClusterOutcome::Changed(false));
    };
    let holders: BTreeSet<NodeId> = placement.nodes();
    let tombstone = Tombstone::new(object_id, holders, at);
    let existing_tombstone = get::<Tombstone>(write, TOMBSTONES, object_id.as_uuid().as_bytes())?;
    put(
        write,
        TOMBSTONES,
        object_id.as_uuid().as_bytes(),
        &tombstone,
    )?;
    if existing_tombstone.is_none() {
        adjust_counter(write, TOMBSTONE_COUNT, 1)?;
    }
    adjust_counter(write, PLACEMENT_COUNT, -1)?;
    adjust_counter(write, LOGICAL_BYTES, -i128::from(placement.size))?;
    adjust_counter(
        write,
        PHYSICAL_BYTES,
        -i128::from(physical_bytes(&placement)),
    )?;
    remove(write, PLACEMENTS, object_id.as_uuid().as_bytes())?;
    for replica in &placement.replicas {
        // The node-replica index is kept so that a node returning from an outage
        // still learns it must delete these bytes.
        put_raw(
            write,
            NODE_REPLICAS,
            &node_replica_key(replica.node_id, object_id, replica.device_id),
            &[replica_state_code(ReplicaState::Deleting)],
        )?;
    }
    Ok(ClusterOutcome::Changed(true))
}

pub(crate) fn enqueue_task(
    write: &WriteTransaction,
    task: ReplicaTask,
) -> CatalogResult<ClusterOutcome> {
    let dedupe_key = task_object_key(task.object_id, task.kind);
    if let Some(existing_id) = get_raw(write, TASK_BY_OBJECT, &dedupe_key)?
        && let Some(existing) = get::<ReplicaTask>(write, TASKS, &existing_id)?
        && existing.state.active()
    {
        // Repeating an identical request must not create duplicate work.
        return Ok(ClusterOutcome::Task(Box::new(existing)));
    }
    put(write, TASKS, task.id.as_uuid().as_bytes(), &task)?;
    put_raw(
        write,
        TASK_BY_OBJECT,
        &dedupe_key,
        task.id.as_uuid().as_bytes(),
    )?;
    insert_task_queue_entry(write, &task)?;
    adjust_counter(write, ACTIVE_TASKS, 1)?;
    Ok(ClusterOutcome::Task(Box::new(task)))
}

pub(crate) fn write_placement(
    write: &WriteTransaction,
    placement: &PayloadPlacement,
    physical_before: u64,
) -> CatalogResult<()> {
    let after = physical_bytes(placement);
    adjust_counter(
        write,
        PHYSICAL_BYTES,
        i128::from(after) - i128::from(physical_before),
    )?;
    put(
        write,
        PLACEMENTS,
        placement.object_id.as_uuid().as_bytes(),
        placement,
    )?;
    for replica in &placement.replicas {
        put_raw(
            write,
            NODE_REPLICAS,
            &node_replica_key(replica.node_id, placement.object_id, replica.device_id),
            &[replica_state_code(replica.state)],
        )?;
    }
    Ok(())
}

pub(crate) fn physical_bytes(placement: &PayloadPlacement) -> u64 {
    placement
        .replicas
        .iter()
        .filter(|replica| {
            matches!(
                replica.state,
                ReplicaState::Healthy
                    | ReplicaState::Pending
                    | ReplicaState::Repairing
                    | ReplicaState::Stale
                    | ReplicaState::Corrupt
            )
        })
        .fold(0_u64, |total, replica| total.saturating_add(replica.size))
}

pub(crate) fn recount_durability(write: &WriteTransaction) -> CatalogResult<()> {
    // Node state changes can move many payloads in and out of the
    // under-replicated set at once, so the summary counters are recomputed.
    let identity = get::<ClusterIdentity>(write, IDENTITY, SINGLETON)?;
    if identity.is_none() {
        return Ok(());
    }
    let config = require_config(write)?;
    let nodes = read_nodes(write)?;
    let topology = ClusterTopology::new(
        identity
            .map(|identity| identity.cluster_id)
            .unwrap_or_default(),
        config,
        nodes,
    );
    let table = write
        .open_table(PLACEMENTS)
        .map_err(|error| backend("open placements", error))?;
    let mut under = 0_u64;
    let mut unavailable = 0_u64;
    for entry in table
        .iter()
        .map_err(|error| backend("scan placements", error))?
    {
        let (_, value) = entry.map_err(|error| backend("read placement", error))?;
        let placement: PayloadPlacement = serde_json::from_slice(value.value())?;
        let durability = placement.durability(&topology);
        if durability.under_replicated() {
            under = under.saturating_add(1);
        }
        if durability.unavailable() {
            unavailable = unavailable.saturating_add(1);
        }
    }
    drop(table);
    set_counter(write, UNDER_REPLICATED, under)?;
    set_counter(write, UNAVAILABLE_PAYLOADS, unavailable)?;
    Ok(())
}

pub(crate) fn insert_task_queue_entry(
    write: &WriteTransaction,
    task: &ReplicaTask,
) -> CatalogResult<()> {
    if !task.state.active() {
        return Ok(());
    }
    put_raw(
        write,
        TASK_QUEUE,
        &task_queue_key(task),
        task.id.as_uuid().as_bytes(),
    )
}

pub(crate) fn remove_task_queue_entry(
    write: &WriteTransaction,
    task: &ReplicaTask,
) -> CatalogResult<()> {
    remove(write, TASK_QUEUE, &task_queue_key(task)).map(|_| ())
}

pub(crate) fn remove_task_object_entry(
    write: &WriteTransaction,
    task: &ReplicaTask,
) -> CatalogResult<()> {
    let key = task_object_key(task.object_id, task.kind);
    if let Some(existing) = get_raw(write, TASK_BY_OBJECT, &key)?
        && existing.as_slice() == task.id.as_uuid().as_bytes()
    {
        remove(write, TASK_BY_OBJECT, &key)?;
    }
    Ok(())
}

pub(crate) fn remove_node_replica(
    write: &WriteTransaction,
    node_id: NodeId,
    object_id: ObjectId,
) -> CatalogResult<()> {
    let mut prefix = Vec::with_capacity(32);
    prefix.extend_from_slice(node_id.as_uuid().as_bytes());
    prefix.extend_from_slice(object_id.as_uuid().as_bytes());
    let end = prefix_successor(&prefix);
    let keys = {
        let table = write
            .open_table(NODE_REPLICAS)
            .map_err(|error| backend("open node replicas", error))?;
        let mut keys = Vec::new();
        for entry in table
            .range(prefix.as_slice()..end.as_slice())
            .map_err(|error| backend("range node replicas", error))?
        {
            let (key, _) = entry.map_err(|error| backend("read node replica", error))?;
            keys.push(key.value().to_vec());
        }
        keys
    };
    for key in keys {
        remove(write, NODE_REPLICAS, &key)?;
    }
    Ok(())
}

pub(crate) fn device_replica_count(
    write: &WriteTransaction,
    node_id: NodeId,
    device_id: record_store_core::DeviceId,
) -> CatalogResult<u64> {
    let table = write
        .open_table(NODE_REPLICAS)
        .map_err(|error| backend("open node replicas", error))?;
    let prefix = node_id.as_uuid().as_bytes().to_vec();
    let end = prefix_successor(&prefix);
    let mut count = 0_u64;
    for entry in table
        .range(prefix.as_slice()..end.as_slice())
        .map_err(|error| backend("range node replicas", error))?
    {
        let (key, _) = entry.map_err(|error| backend("read node replica", error))?;
        let raw = key.value();
        if raw.len() == 48 && raw[32..48] == *device_id.as_uuid().as_bytes() {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

pub(crate) fn remove_device_replica(
    write: &WriteTransaction,
    node_id: NodeId,
    device_id: record_store_core::DeviceId,
    object_id: ObjectId,
) -> CatalogResult<()> {
    remove(
        write,
        NODE_REPLICAS,
        &node_replica_key(node_id, object_id, device_id),
    )
    .map(|_| ())
}

pub(crate) fn node_replica_count(write: &WriteTransaction, node_id: NodeId) -> CatalogResult<u64> {
    let table = write
        .open_table(NODE_REPLICAS)
        .map_err(|error| backend("open node replicas", error))?;
    let prefix = node_id.as_uuid().as_bytes().to_vec();
    let end = prefix_successor(&prefix);
    let mut count = 0_u64;
    for entry in table
        .range(prefix.as_slice()..end.as_slice())
        .map_err(|error| backend("range node replicas", error))?
    {
        entry.map_err(|error| backend("read node replica", error))?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {

    use record_store_core::{Checksum, NodeId, ObjectId, SignedDuration, Timestamp};

    use super::*;
    use crate::catalog::test_support::*;
    use crate::command::{ClusterCommand, ClusterOutcome};
    use crate::replica::{PayloadPlacement, Replica};
    use crate::tasks::{ReplicaTask, ReplicaTaskKind, ReplicaTaskPriority};
    use crate::topology::NodeCapacity;
    use crate::topology::StorageClass;
    use record_store_core::ReplicaTaskId;

    #[tokio::test]
    async fn initialization_is_idempotent_and_refuses_a_foreign_cluster() {
        let (_directory, catalog) = open_catalog().await;
        let first = identity();
        catalog
            .apply(ClusterCommand::InitializeCluster {
                identity: first.clone(),
                config: Box::new(ClusterConfig::default()),
            })
            .await
            .expect("initialize");
        catalog
            .apply(ClusterCommand::InitializeCluster {
                identity: first.clone(),
                config: Box::new(ClusterConfig::default()),
            })
            .await
            .expect("re-initialization with the same identity is a no-op");
        let error = catalog
            .apply(ClusterCommand::InitializeCluster {
                identity: identity(),
                config: Box::new(ClusterConfig::default()),
            })
            .await
            .expect_err("a different cluster identity must be refused");
        assert!(matches!(error, ClusterCatalogError::AlreadyInitialized(_)));
    }

    #[tokio::test]
    async fn registration_assigns_stable_member_identifiers() {
        let (_directory, catalog) = initialized().await;
        let first = registration();
        let node_id = first.node_id;
        let outcome = catalog
            .apply(ClusterCommand::RegisterNode {
                registration: Box::new(first.clone()),
                at: Timestamp::now(),
            })
            .await
            .expect("register");
        let ClusterOutcome::Registration {
            raft_id, created, ..
        } = outcome
        else {
            panic!("registration must return a member identifier");
        };
        assert_eq!(raft_id, 1);
        assert!(created);

        let second = catalog
            .apply(ClusterCommand::RegisterNode {
                registration: Box::new(first),
                at: Timestamp::now(),
            })
            .await
            .expect("re-register");
        let ClusterOutcome::Registration {
            raft_id: again,
            created: created_again,
            ..
        } = second
        else {
            panic!("re-registration must return a member identifier");
        };
        assert_eq!(again, 1, "restart must not change the member identifier");
        assert!(!created_again);

        let other = catalog
            .apply(ClusterCommand::RegisterNode {
                registration: Box::new(registration()),
                at: Timestamp::now(),
            })
            .await
            .expect("register second node");
        let ClusterOutcome::Registration { raft_id, .. } = other else {
            panic!("registration must return a member identifier");
        };
        assert_eq!(raft_id, 2);
        assert!(catalog.node(node_id).await.expect("read").is_some());
        assert!(
            catalog
                .node_by_member(1)
                .await
                .expect("read")
                .is_some_and(|node| node.node_id == node_id)
        );
    }

    #[tokio::test]
    async fn only_the_configured_number_of_nodes_become_voters() {
        let (_directory, catalog) = initialized().await;
        let mut voters = 0;
        for _ in 0..5 {
            let outcome = catalog
                .apply(ClusterCommand::RegisterNode {
                    registration: Box::new(registration()),
                    at: Timestamp::now(),
                })
                .await
                .expect("register");
            if outcome.node().is_some_and(|node| node.metadata_voter) {
                voters += 1;
            }
        }
        assert_eq!(voters, 3, "voter count must follow metadata_voter_target");
    }

    #[tokio::test]
    async fn deleting_a_placement_creates_a_tombstone_for_every_holder() {
        let (_directory, catalog) = initialized().await;
        let first = NodeId::new();
        let second = NodeId::new();
        let object_id = ObjectId::new();
        let now = Timestamp::now();
        let placement = PayloadPlacement::new(
            object_id,
            100,
            Checksum::sha256([1_u8; 32]),
            2,
            StorageClass::default(),
            vec![
                Replica::healthy(first, 100, Checksum::sha256([1_u8; 32]), now),
                Replica::healthy(second, 100, Checksum::sha256([1_u8; 32]), now),
            ],
            now,
        );
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement),
            })
            .await
            .expect("commit placement");
        let usage = catalog.usage().await.expect("usage");
        assert_eq!(usage.payloads, 1);
        assert_eq!(usage.logical_bytes, 100);
        assert_eq!(usage.physical_bytes, 200);

        catalog
            .apply(ClusterCommand::DeletePlacement { object_id, at: now })
            .await
            .expect("delete placement");
        let tombstone = catalog
            .tombstone(object_id)
            .await
            .expect("read tombstone")
            .expect("tombstone must exist");
        assert_eq!(tombstone.pending_nodes.len(), 2);
        assert!(!tombstone.completed());
        let usage = catalog.usage().await.expect("usage");
        assert_eq!(usage.payloads, 0);
        assert_eq!(usage.physical_bytes, 0);
        assert_eq!(usage.tombstones, 1);

        catalog
            .apply(ClusterCommand::AcknowledgeTombstone {
                object_id,
                node_id: first,
                at: now,
            })
            .await
            .expect("acknowledge");
        catalog
            .apply(ClusterCommand::AcknowledgeTombstone {
                object_id,
                node_id: second,
                at: now,
            })
            .await
            .expect("acknowledge");
        let tombstone = catalog
            .tombstone(object_id)
            .await
            .expect("read tombstone")
            .expect("tombstone must exist");
        assert!(tombstone.completed());
    }

    #[tokio::test]
    async fn identical_task_requests_do_not_duplicate_work() {
        let (_directory, catalog) = initialized().await;
        let object_id = ObjectId::new();
        let now = Timestamp::now();
        let first = catalog
            .apply(ClusterCommand::EnqueueTask {
                task: Box::new(ReplicaTask::queued(
                    object_id,
                    ReplicaTaskKind::Repair,
                    ReplicaTaskPriority::High,
                    10,
                    now,
                )),
            })
            .await
            .expect("enqueue")
            .task()
            .expect("task");
        let second = catalog
            .apply(ClusterCommand::EnqueueTask {
                task: Box::new(ReplicaTask::queued(
                    object_id,
                    ReplicaTaskKind::Repair,
                    ReplicaTaskPriority::High,
                    10,
                    now,
                )),
            })
            .await
            .expect("enqueue")
            .task()
            .expect("task");
        assert_eq!(
            first.id, second.id,
            "duplicate repair requests must collapse"
        );
        let usage = catalog.usage().await.expect("usage");
        assert_eq!(usage.active_tasks, 1);
    }

    /// A node's lifecycle is a state machine an operator drives. Every
    /// transition must be durable and readable back, because placement and
    /// read routing both key off it.
    #[tokio::test]
    async fn node_lifecycle_transitions_are_durable() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;

        for state in [
            NodeState::Healthy,
            NodeState::Draining,
            NodeState::Maintenance,
            NodeState::Unreachable,
        ] {
            catalog
                .apply(ClusterCommand::SetNodeState {
                    node_id,
                    state,
                    reason: Some(format!("moved to {state:?}")),
                    at: now,
                })
                .await
                .expect("set state");
            let node = catalog.node(node_id).await.expect("read").expect("node");
            assert_eq!(node.state, state);
            assert!(node.state_reason.is_some());
        }
    }

    /// Registers the node's original data root as an explicit device.
    ///
    /// A node's stored record carries no devices until one is registered; the
    /// legacy directory is synthesized in the topology view, not persisted.
    async fn register_legacy_device(
        catalog: &ClusterCatalog,
        node_id: NodeId,
        now: Timestamp,
    ) -> record_store_core::DeviceId {
        let device = crate::DeviceRecord::legacy_directory(
            node_id,
            Some(std::path::PathBuf::from("/var/lib/record-store")),
            StorageClass::default(),
            crate::DeviceCapacity {
                raw_bytes: 1_000,
                usable_bytes: 900,
                allocated_bytes: 0,
                reserved_bytes: 100,
                available_bytes: 900,
            },
        );
        let device_id = device.id;
        catalog
            .apply(ClusterCommand::RegisterDevice {
                node_id,
                device: Box::new(device),
                at: now,
            })
            .await
            .expect("register the node's data root as a device");
        device_id
    }

    /// A cluster that predates storage policies still resolves every bucket to
    /// something explicit, so introducing them changes no existing placement.
    #[tokio::test]
    async fn the_default_policy_exists_without_being_defined() {
        let (_directory, catalog) = initialized().await;
        let policies = catalog.storage_policies().await.expect("policies");
        assert_eq!(policies.len(), 1);

        let default = &policies[0];
        assert_eq!(default.class, StorageClass::default());
        assert!(
            default.device_filter.is_unrestricted(),
            "the fallback policy must never exclude a device on hardware grounds"
        );
        let config = catalog.config().await.expect("read").expect("config");
        assert_eq!(
            default.durability.replicas(),
            Some(config.replication_factor),
            "the synthesized default must match what the cluster was already doing"
        );

        // A class nobody defined resolves to nothing rather than to the default,
        // so a misconfigured bucket is visible instead of silently reinterpreted.
        let unknown = StorageClass::new("archive").expect("class");
        assert!(
            catalog
                .storage_policy(&unknown)
                .await
                .expect("resolve")
                .is_none()
        );
    }

    /// Policies are durable, replicated, and move the placement epoch, because
    /// changing one changes where data belongs.
    #[tokio::test]
    async fn a_storage_policy_is_durable_and_advances_the_map() {
        use crate::device::DeviceKind;
        use crate::policy::{DeviceFilter, DurabilityStrategy, StoragePolicy};

        let (_directory, catalog) = initialized().await;
        let before = catalog.topology().await.expect("topology").epoch;

        let class = StorageClass::new("hot").expect("class");
        let policy = StoragePolicy {
            class: class.clone(),
            description: Some("solid state only".into()),
            device_filter: DeviceFilter::allowing([DeviceKind::Nvme]).expect("filter"),
            durability: DurabilityStrategy::Replication { replicas: 2 },
            failure_domain: crate::topology::FailureDomainScope::Rack,
            strict_failure_domains: true,
            minimum_free_space_percent: 15,
        };
        catalog
            .apply(ClusterCommand::PutStoragePolicy {
                policy: Box::new(policy.clone()),
                at: Timestamp::now(),
            })
            .await
            .expect("define the policy");

        assert!(
            catalog.topology().await.expect("topology").epoch > before,
            "a placement policy change must advance the cluster map epoch"
        );
        let stored = catalog
            .storage_policy(&class)
            .await
            .expect("resolve")
            .expect("the policy is defined");
        assert_eq!(stored, policy);
        assert_eq!(catalog.storage_policies().await.expect("list").len(), 2);

        catalog
            .apply(ClusterCommand::DeleteStoragePolicy {
                class: class.clone(),
                at: Timestamp::now(),
            })
            .await
            .expect("remove the policy");
        assert!(
            catalog
                .storage_policy(&class)
                .await
                .expect("resolve")
                .is_none()
        );
    }

    /// An invalid policy must not reach durable state, and the default must not
    /// be removable: every unconfigured bucket depends on it.
    #[tokio::test]
    async fn an_unusable_policy_is_refused_and_the_default_cannot_be_removed() {
        use crate::policy::{DeviceFilter, DurabilityStrategy, StoragePolicy};

        let (_directory, catalog) = initialized().await;
        let refused = catalog
            .apply(ClusterCommand::PutStoragePolicy {
                policy: Box::new(StoragePolicy {
                    class: StorageClass::new("broken").expect("class"),
                    description: None,
                    device_filter: DeviceFilter::any(),
                    durability: DurabilityStrategy::Replication { replicas: 0 },
                    failure_domain: crate::topology::FailureDomainScope::Node,
                    strict_failure_domains: false,
                    minimum_free_space_percent: 0,
                }),
                at: Timestamp::now(),
            })
            .await
            .expect_err("a policy asking for zero replicas is not usable");
        assert!(refused.to_string().contains("replication factor"));

        let refused = catalog
            .apply(ClusterCommand::DeleteStoragePolicy {
                class: StorageClass::default(),
                at: Timestamp::now(),
            })
            .await
            .expect_err("the default policy underpins every unconfigured bucket");
        assert!(refused.to_string().contains("default storage policy"));
    }

    /// Registering a device makes it a placement resource and advances the map.
    #[tokio::test]
    async fn a_registered_device_joins_the_cluster_map() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;

        let before = catalog.topology().await.expect("topology").epoch;
        let device = crate::DeviceRecord::legacy_directory(
            node_id,
            Some(std::path::PathBuf::from("/srv/record-store/disk-1")),
            StorageClass::default(),
            crate::DeviceCapacity {
                raw_bytes: 4_000,
                usable_bytes: 3_800,
                allocated_bytes: 0,
                reserved_bytes: 200,
                available_bytes: 3_800,
            },
        );
        let device_id = device.id;
        catalog
            .apply(ClusterCommand::RegisterDevice {
                node_id,
                device: Box::new(device),
                at: now,
            })
            .await
            .expect("register device");

        let topology = catalog.topology().await.expect("topology");
        assert!(
            topology.epoch > before,
            "registering a device must advance the cluster map epoch"
        );
        let node = catalog.node(node_id).await.expect("read").expect("node");
        let stored = node
            .devices
            .iter()
            .find(|candidate| candidate.id == device_id)
            .expect("the device is part of the node's inventory");
        // Discovery never invents telemetry, and registration must not either.
        assert_eq!(stored.health, crate::DeviceHealth::Unknown);
        assert_eq!(stored.hardware.temperature_celsius, None);
    }

    /// Gaining a second drive must not make the first disappear.
    ///
    /// A node with no registered devices is served by an implicit one covering
    /// its data directory, and that is synthesized only while the list is empty.
    /// Registering a drive would otherwise drop the implicit device from
    /// placement while the replicas on it still existed.
    #[tokio::test]
    async fn registering_a_drive_does_not_remove_the_node_s_implicit_device() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;

        // A freshly registered node stores no devices; the topology view
        // synthesizes one.
        assert!(
            catalog
                .node(node_id)
                .await
                .expect("read")
                .expect("node")
                .devices
                .is_empty()
        );

        let mut extra = crate::DeviceRecord::legacy_directory(
            node_id,
            Some(std::path::PathBuf::from("/mnt/second")),
            StorageClass::default(),
            crate::DeviceCapacity {
                raw_bytes: 1_000,
                usable_bytes: 900,
                allocated_bytes: 0,
                reserved_bytes: 0,
                available_bytes: 900,
            },
        );
        extra.id = record_store_core::DeviceId::new();
        let extra_id = extra.id;
        catalog
            .apply(ClusterCommand::RegisterDevice {
                node_id,
                device: Box::new(extra),
                at: now,
            })
            .await
            .expect("register the second drive");

        let node = catalog.node(node_id).await.expect("read").expect("node");
        let ids: Vec<_> = node.devices.iter().map(|device| device.id).collect();
        assert!(
            ids.contains(&crate::DeviceRecord::legacy_id(node_id)),
            "the node's original device was dropped by gaining another"
        );
        assert!(ids.contains(&extra_id));
        assert_eq!(ids.len(), 2);
    }

    /// A drain has to survive a restart.
    ///
    /// Draining can take hours. If the intent lived only in memory, a restart
    /// midway would silently put the device back into service and start filling
    /// a disk somebody is trying to remove.
    #[tokio::test]
    async fn a_device_drain_survives_a_restart() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cluster.redb");
        let now = Timestamp::now();

        let (node_id, device_id) = {
            let catalog = ClusterCatalog::open(path.clone()).await.expect("open");
            catalog
                .apply(ClusterCommand::InitializeCluster {
                    identity: identity(),
                    config: Box::new(ClusterConfig::default()),
                })
                .await
                .expect("initialize");
            let node_id = register(&catalog, now).await;
            let device_id = register_legacy_device(&catalog, node_id, now).await;
            catalog
                .apply(ClusterCommand::SetDeviceState {
                    node_id,
                    device_id,
                    state: crate::DeviceState::Draining,
                    at: now,
                })
                .await
                .expect("drain the device");
            (node_id, device_id)
        };

        let reopened = ClusterCatalog::open(path).await.expect("reopen");
        let node = reopened.node(node_id).await.expect("read").expect("node");
        let device = node
            .devices
            .iter()
            .find(|candidate| candidate.id == device_id)
            .expect("device");
        assert_eq!(device.state, crate::DeviceState::Draining);
        assert!(
            !device.state.accepts_new_placements(),
            "a draining device must not take new data after a restart"
        );
        assert!(
            device.state.contributes_durability(),
            "a draining device still holds real copies until they are moved"
        );
    }

    /// "Safe to remove" is a statement about durability, not about intent.
    ///
    /// The catalog is the only place that can check it, because it is the only
    /// place that knows which replicas the device still owns.
    #[tokio::test]
    async fn a_device_is_only_safe_to_remove_once_it_is_empty() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        // The replica records built by `replica_of` name the node's legacy
        // device, so registering it is what makes them land here.
        let device_id = register_legacy_device(&catalog, node_id, now).await;

        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(
                    object_id,
                    vec![replica_of(node_id, ReplicaState::Healthy, now)],
                    now,
                )),
            })
            .await
            .expect("commit a placement onto the device");

        catalog
            .apply(ClusterCommand::SetDeviceState {
                node_id,
                device_id,
                state: crate::DeviceState::Draining,
                at: now,
            })
            .await
            .expect("drain");
        let refused = catalog
            .apply(ClusterCommand::SetDeviceState {
                node_id,
                device_id,
                state: crate::DeviceState::SafeToRemove,
                at: now,
            })
            .await
            .expect_err("a device still holding a replica cannot be safe to remove");
        assert!(
            refused.to_string().contains("evacuation is incomplete"),
            "unexpected refusal: {refused}"
        );

        // Once the replica is gone the same request is allowed.
        catalog
            .apply(ClusterCommand::RemoveReplica {
                object_id,
                node_id,
                at: now,
            })
            .await
            .expect("release the replica");
        catalog
            .apply(ClusterCommand::SetDeviceState {
                node_id,
                device_id,
                state: crate::DeviceState::SafeToRemove,
                at: now,
            })
            .await
            .expect("an evacuated device is safe to remove");
    }

    /// A heartbeat is how the cluster learns a node is alive and how full it is.
    /// Losing either would make failure detection and placement blind.
    #[tokio::test]
    async fn a_heartbeat_records_liveness_and_capacity() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;

        let later = now + SignedDuration::from_secs(30);
        catalog
            .apply(ClusterCommand::Heartbeat {
                node_id,
                capacity: NodeCapacity {
                    total_bytes: 1_000,
                    available_bytes: 750,
                    replica_bytes: 250,
                    ..NodeCapacity::default()
                },
                activity: crate::topology::NodeActivity::default(),
                at: later,
            })
            .await
            .expect("heartbeat");

        let node = catalog.node(node_id).await.expect("read").expect("node");
        assert_eq!(node.last_heartbeat_at, Some(later));
        assert_eq!(node.capacity.replica_bytes, 250);
        assert_eq!(crate::catalog::silence(&node, later), SignedDuration::ZERO);
    }

    /// A heartbeat from a node the cluster does not know must not implicitly
    /// enrol it, or an unauthorised process could join by simply reporting in.
    #[tokio::test]
    async fn a_heartbeat_from_an_unknown_node_is_refused() {
        let (_directory, catalog) = initialized().await;
        let result = catalog
            .apply(ClusterCommand::Heartbeat {
                node_id: NodeId::new(),
                capacity: NodeCapacity::default(),
                activity: crate::topology::NodeActivity::default(),
                at: Timestamp::now(),
            })
            .await;
        assert!(matches!(result, Err(ClusterCatalogError::NodeNotFound(_))));
    }

    /// The scenario this fencing exists for: a worker's lease expires, the
    /// coordinator returns the task to the queue, and the task is claimed again
    /// — possibly by the same node. The first worker is still running and will
    /// eventually report an outcome. If that report were accepted it would mark
    /// the task finished while the current owner is still copying, and the two
    /// would race to publish contradictory placement for the same payload.
    #[tokio::test]
    async fn a_worker_whose_lease_was_reclaimed_cannot_report_an_outcome() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let task = queued_repair_task(node_id, now);
        catalog
            .apply(ClusterCommand::EnqueueTask {
                task: Box::new(task.clone()),
            })
            .await
            .expect("enqueue");

        let ClusterOutcome::Task(first) = catalog
            .apply(ClusterCommand::ClaimTask {
                task_id: task.id,
                node_id,
                lease_seconds: 60,
                at: now,
            })
            .await
            .expect("first claim")
        else {
            panic!("a claim must return the claimed task");
        };
        let stale_fence = first.fence;

        // The lease expires and the coordinator reclaims the task; a new claim
        // is then granted, which advances the fence.
        catalog
            .apply(ClusterCommand::RequeueTask {
                task_id: task.id,
                reason: Some("execution lease expired".into()),
                at: now,
            })
            .await
            .expect("requeue");
        let ClusterOutcome::Task(second) = catalog
            .apply(ClusterCommand::ClaimTask {
                task_id: task.id,
                node_id,
                lease_seconds: 60,
                at: now,
            })
            .await
            .expect("second claim")
        else {
            panic!("a claim must return the claimed task");
        };
        assert!(
            second.fence > stale_fence,
            "every claim has to advance the fence, or a reclaimed lease would be              indistinguishable from the one it replaced"
        );

        // The original worker finally reports success under its old token.
        catalog
            .apply(ClusterCommand::CompleteTask {
                task_id: task.id,
                node_id: Some(node_id),
                fence: stale_fence,
                at: now,
            })
            .await
            .expect("a stale report is ignored, not an error");
        let current = catalog
            .task(task.id)
            .await
            .expect("read")
            .expect("task still exists");
        assert!(
            matches!(current.state, ReplicaTaskState::Running { .. }),
            "a stale worker must not be able to complete the claim that replaced it"
        );
        assert_eq!(current.fence, second.fence, "the live claim must be intact");

        // A stale failure is refused for the same reason: it would spend the
        // attempt budget and could park a task that is progressing normally.
        catalog
            .apply(ClusterCommand::FailTask {
                task_id: task.id,
                node_id: Some(node_id),
                fence: stale_fence,
                reason: "stale worker gave up".into(),
                maximum_attempts: 1,
                at: now,
            })
            .await
            .expect("a stale failure is ignored, not an error");
        let current = catalog
            .task(task.id)
            .await
            .expect("read")
            .expect("task still exists");
        assert_eq!(
            current.attempts, 0,
            "a stale failure must not consume the live claim's retry budget"
        );

        // The current owner's report, under the live token, is accepted.
        catalog
            .apply(ClusterCommand::CompleteTask {
                task_id: task.id,
                node_id: Some(node_id),
                fence: second.fence,
                at: now,
            })
            .await
            .expect("complete");
        assert!(matches!(
            catalog
                .task(task.id)
                .await
                .expect("read")
                .expect("task")
                .state,
            ReplicaTaskState::Completed { .. }
        ));
    }

    /// A task written before fencing existed decodes with token zero. Accepting
    /// it would reintroduce exactly the unfenced behaviour, so zero is never a
    /// valid claim and such a task is simply reclaimed and re-issued a token.
    #[tokio::test]
    async fn a_task_from_before_fencing_is_not_trusted_on_its_absent_token() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let mut task = queued_repair_task(node_id, now);
        task.state = ReplicaTaskState::Running {
            node_id,
            started_at: now,
            lease_expires_at: now + SignedDuration::from_secs(60),
        };
        assert_eq!(task.fence, 0, "a pre-fencing task carries no token");
        assert!(
            !task.holds_claim(node_id, 0),
            "token zero must never satisfy a claim check"
        );
    }

    fn queued_repair_task(node_id: NodeId, now: Timestamp) -> ReplicaTask {
        ReplicaTask {
            id: ReplicaTaskId::new(),
            object_id: ObjectId::new(),
            kind: ReplicaTaskKind::Repair,
            priority: ReplicaTaskPriority::High,
            source_node: None,
            source_device: None,
            target_node: Some(node_id),
            target_device: None,
            operation_id: None,
            size: 1_024,
            fence: 0,
            state: ReplicaTaskState::Queued,
            attempts: 0,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// A task moves through claim, completion, and purge. Each step has to be
    /// durable so a coordinator restart does not redo finished work.
    #[tokio::test]
    async fn a_task_moves_through_its_lifecycle() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let task = ReplicaTask {
            id: ReplicaTaskId::new(),
            object_id: ObjectId::new(),
            kind: ReplicaTaskKind::Repair,
            priority: ReplicaTaskPriority::High,
            source_node: None,
            source_device: None,
            target_node: Some(node_id),
            target_device: None,
            operation_id: None,
            size: 1_024,
            fence: 0,
            state: ReplicaTaskState::Queued,
            attempts: 0,
            last_error: None,
            created_at: now,
            updated_at: now,
        };
        catalog
            .apply(ClusterCommand::EnqueueTask {
                task: Box::new(task.clone()),
            })
            .await
            .expect("enqueue");

        catalog
            .apply(ClusterCommand::ClaimTask {
                task_id: task.id,
                node_id,
                lease_seconds: 60,
                at: now,
            })
            .await
            .expect("claim");
        assert_eq!(
            catalog
                .task(task.id)
                .await
                .expect("read")
                .expect("task")
                .state,
            ReplicaTaskState::Running {
                node_id,
                started_at: now,
                lease_expires_at: now + SignedDuration::from_secs(60),
            }
        );

        catalog
            .apply(ClusterCommand::CompleteTask {
                task_id: task.id,
                node_id: Some(node_id),
                fence: 1,
                at: now,
            })
            .await
            .expect("complete");
        assert!(
            matches!(
                catalog
                    .task(task.id)
                    .await
                    .expect("read")
                    .expect("task")
                    .state,
                ReplicaTaskState::Completed { .. }
            ),
            "a completed task keeps its completion time"
        );

        catalog
            .apply(ClusterCommand::PurgeTask { task_id: task.id })
            .await
            .expect("purge");
        assert!(catalog.task(task.id).await.expect("read").is_none());
    }

    /// A failed task records why and how many times, so an operator can see a
    /// task that keeps failing rather than one that silently disappears.
    #[tokio::test]
    async fn a_failed_task_records_its_attempts_and_reason() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let task = ReplicaTask {
            id: ReplicaTaskId::new(),
            object_id: ObjectId::new(),
            kind: ReplicaTaskKind::Repair,
            priority: ReplicaTaskPriority::Low,
            source_node: None,
            source_device: None,
            target_node: Some(node_id),
            target_device: None,
            operation_id: None,
            size: 1,
            fence: 0,
            state: ReplicaTaskState::Queued,
            attempts: 0,
            last_error: None,
            created_at: now,
            updated_at: now,
        };
        catalog
            .apply(ClusterCommand::EnqueueTask {
                task: Box::new(task.clone()),
            })
            .await
            .expect("enqueue");
        catalog
            .apply(ClusterCommand::FailTask {
                task_id: task.id,
                node_id: None,
                fence: 0,
                reason: "peer refused".to_owned(),
                maximum_attempts: 3,
                at: now,
            })
            .await
            .expect("fail");

        let stored = catalog.task(task.id).await.expect("read").expect("task");
        assert_eq!(stored.attempts, 1);
        assert_eq!(stored.last_error.as_deref(), Some("peer refused"));

        catalog
            .apply(ClusterCommand::RequeueTask {
                task_id: task.id,
                reason: None,
                at: now,
            })
            .await
            .expect("requeue");
        assert_eq!(
            catalog
                .task(task.id)
                .await
                .expect("read")
                .expect("task")
                .state,
            ReplicaTaskState::Queued
        );

        catalog
            .apply(ClusterCommand::CancelTask {
                task_id: task.id,
                reason: "operator cancelled".to_owned(),
                at: now,
            })
            .await
            .expect("cancel");
        assert!(
            matches!(
                catalog
                    .task(task.id)
                    .await
                    .expect("read")
                    .expect("task")
                    .state,
                ReplicaTaskState::Cancelled { .. }
            ),
            "cancellation records why"
        );
    }

    /// A join token is single-use by policy. Consuming it past its ceiling, or
    /// after revocation, would let one leaked token enrol many nodes.
    #[tokio::test]
    async fn a_join_token_is_bounded_by_its_use_count_and_revocation() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let token = join_token(now, 1);
        catalog
            .apply(ClusterCommand::IssueJoinToken {
                token: Box::new(token.clone()),
            })
            .await
            .expect("issue");

        catalog
            .apply(ClusterCommand::ConsumeJoinToken {
                token_id: token.id,
                at: now,
            })
            .await
            .expect("first use");
        let stored = catalog
            .join_token(token.id)
            .await
            .expect("read")
            .expect("token");
        assert_eq!(stored.uses, 1);

        catalog
            .apply(ClusterCommand::RevokeJoinToken {
                token_id: token.id,
                at: now,
            })
            .await
            .expect("revoke");
        assert!(
            catalog
                .join_token(token.id)
                .await
                .expect("read")
                .expect("token")
                .revoked
        );

        catalog
            .apply(ClusterCommand::PurgeJoinToken { token_id: token.id })
            .await
            .expect("purge");
        assert!(catalog.join_token(token.id).await.expect("read").is_none());
    }

    #[tokio::test]
    async fn consuming_a_token_that_was_never_issued_is_refused() {
        let (_directory, catalog) = initialized().await;
        assert!(matches!(
            catalog
                .apply(ClusterCommand::ConsumeJoinToken {
                    token_id: record_store_core::JoinTokenId::new(),
                    at: Timestamp::now(),
                })
                .await,
            Err(ClusterCatalogError::JoinTokenNotFound(_))
        ));
    }

    /// Single use is a security property, so it has to hold where the decision
    /// is replicated rather than only where the request is handled. The
    /// admission handler validates a token against its own unbarriered local
    /// state; two nodes presenting the same token concurrently would both see
    /// `uses = 0` there and both proceed. Only the state machine sees the
    /// commands in a single order, so it is the state machine that must refuse
    /// the second one.
    #[tokio::test]
    async fn a_single_use_token_cannot_be_consumed_twice_even_when_both_requests_are_valid() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let issued = JoinToken::issue(3_600, 1, "one node".to_owned(), now);
        catalog
            .apply(ClusterCommand::IssueJoinToken {
                token: Box::new(issued.record.clone()),
            })
            .await
            .expect("issue");

        // Both requests validated against a view in which the token was unused.
        issued
            .record
            .verify(issued.token.expose(), now)
            .expect("the token is valid for the first joiner");
        issued
            .record
            .verify(issued.token.expose(), now)
            .expect("and for the second, which is the whole problem");

        catalog
            .apply(ClusterCommand::ConsumeJoinToken {
                token_id: issued.record.id,
                at: now,
            })
            .await
            .expect("the first join consumes the token");
        let second = catalog
            .apply(ClusterCommand::ConsumeJoinToken {
                token_id: issued.record.id,
                at: now,
            })
            .await;
        assert!(
            matches!(second, Err(ClusterCatalogError::JoinTokenNotFound(_))),
            "a spent single-use token must not admit a second node"
        );
        assert_eq!(
            catalog
                .join_token(issued.record.id)
                .await
                .expect("read")
                .expect("token")
                .uses,
            1,
            "the refused attempt must not be counted as a use either"
        );
    }

    /// Expiry is evaluated against the timestamp carried in the committed
    /// command, not each member's own clock, so a node with a fast or slow clock
    /// cannot admit a joiner the rest of the cluster would refuse.
    #[tokio::test]
    async fn an_expired_token_is_refused_on_the_committed_timestamp() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let issued = JoinToken::issue(60, 1, "short lived".to_owned(), now);
        catalog
            .apply(ClusterCommand::IssueJoinToken {
                token: Box::new(issued.record.clone()),
            })
            .await
            .expect("issue");

        let after_expiry = now + SignedDuration::from_secs(120);
        assert!(matches!(
            catalog
                .apply(ClusterCommand::ConsumeJoinToken {
                    token_id: issued.record.id,
                    at: after_expiry,
                })
                .await,
            Err(ClusterCatalogError::JoinTokenNotFound(_))
        ));
    }

    /// Revocation has to bind at the same place, or a token revoked while a join
    /// was in flight would still be honoured by the state machine.
    #[tokio::test]
    async fn a_revoked_token_is_refused_by_the_state_machine() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let issued = JoinToken::issue(3_600, 1, "revoked".to_owned(), now);
        catalog
            .apply(ClusterCommand::IssueJoinToken {
                token: Box::new(issued.record.clone()),
            })
            .await
            .expect("issue");
        catalog
            .apply(ClusterCommand::RevokeJoinToken {
                token_id: issued.record.id,
                at: now,
            })
            .await
            .expect("revoke");

        assert!(matches!(
            catalog
                .apply(ClusterCommand::ConsumeJoinToken {
                    token_id: issued.record.id,
                    at: now,
                })
                .await,
            Err(ClusterCatalogError::JoinTokenNotFound(_))
        ));
    }

    /// A long-running operation is what an operator watches during a drain, so
    /// its progress and terminal state have to be readable throughout.
    #[tokio::test]
    async fn a_cluster_operation_reports_progress_until_it_finishes() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let record = operation(crate::tasks::ClusterOperationKind::Drain, node_id, now);

        catalog
            .apply(ClusterCommand::StartOperation {
                operation: Box::new(record.clone()),
            })
            .await
            .expect("start");
        assert_eq!(catalog.operations(10).await.expect("list").len(), 1);

        catalog
            .apply(ClusterCommand::UpdateOperation {
                operation_id: record.id,
                state: crate::tasks::ClusterOperationState::Completed,
                progress: crate::tasks::OperationProgress {
                    objects_moved: 5,
                    ..crate::tasks::OperationProgress::default()
                },
                message: Some("done".to_owned()),
                at: now,
            })
            .await
            .expect("update");

        let stored = catalog
            .operation(record.id)
            .await
            .expect("read")
            .expect("operation");
        assert_eq!(stored.state, crate::tasks::ClusterOperationState::Completed);
        assert_eq!(stored.progress.objects_moved, 5);
        assert!(stored.completed_at.is_some());
    }

    /// A node credential is how a peer proves who it is, so revoking one has to
    /// take effect in the catalog every other node reads.
    #[tokio::test]
    async fn a_node_credential_is_stored_and_addressable_two_ways() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let credential = crate::credentials::NodeCredential {
            id: record_store_core::NodeCredentialId::new(),
            node_id,
            secret_digest: [3_u8; 32],
            created_at: now,
            rotated_at: None,
            disabled: false,
        };

        catalog
            .apply(ClusterCommand::PutNodeCredential {
                credential: Box::new(credential.clone()),
            })
            .await
            .expect("store credential");

        let by_node = catalog
            .node_credential(node_id)
            .await
            .expect("read")
            .expect("credential");
        let by_id = catalog
            .node_credential_by_id(credential.id)
            .await
            .expect("read")
            .expect("credential");
        assert_eq!(by_node.id, credential.id);
        assert_eq!(by_id.node_id, node_id);
    }

    /// Configuration changes are replicated commands like any other, and the
    /// topology view every scheduler reads has to reflect them.
    #[tokio::test]
    async fn a_configuration_change_reaches_the_topology_view() {
        let (_directory, catalog) = initialized().await;
        let mut config = catalog.config().await.expect("read").expect("config");
        config.replication_factor = 3;

        catalog
            .apply(ClusterCommand::UpdateConfig {
                config: Box::new(config),
                at: Timestamp::now(),
            })
            .await
            .expect("update config");

        let topology = catalog.topology().await.expect("topology");
        assert_eq!(topology.config.replication_factor, 3);
    }

    #[tokio::test]
    async fn usage_counters_are_readable_and_refreshable() {
        let (_directory, catalog) = initialized().await;
        let usage = catalog.usage().await.expect("usage");
        assert_eq!(usage.payloads, 0);
        catalog
            .refresh_durability_counters()
            .await
            .expect("refresh");
        catalog.check_ready().await.expect("ready");
    }

    fn replica_of(node_id: NodeId, state: ReplicaState, now: Timestamp) -> Replica {
        Replica {
            node_id,
            device_id: crate::DeviceRecord::legacy_id(node_id),
            state,
            location: "opaque".to_owned(),
            size: 1_024,
            checksum: Some(Checksum::sha256([4_u8; 32])),
            created_at: now,
            verified_at: None,
            generation: 0,
        }
    }

    fn placement_of(
        object_id: ObjectId,
        replicas: Vec<Replica>,
        now: Timestamp,
    ) -> PayloadPlacement {
        PayloadPlacement {
            object_id,
            size: 1_024,
            checksum: Checksum::sha256([4_u8; 32]),
            desired_replicas: 3,
            storage_class: StorageClass::new("standard").expect("class"),
            placement_epoch: crate::ClusterMapEpoch::default(),
            replicas,
            created_at: now,
            updated_at: now,
        }
    }

    /// Placement is the record of where a payload actually lives. Committing it
    /// and reading it back is the contract every durability decision rests on.
    #[tokio::test]
    async fn placement_is_committed_and_readable() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();

        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(
                    object_id,
                    vec![replica_of(node_id, ReplicaState::Healthy, now)],
                    now,
                )),
            })
            .await
            .expect("put placement");

        let stored = catalog
            .placement(object_id)
            .await
            .expect("read")
            .expect("placement");
        assert_eq!(stored.replicas.len(), 1);
        assert_eq!(stored.replicas[0].node_id, node_id);
        assert_eq!(catalog.node_replica_count(node_id).await.expect("count"), 1);
    }

    /// A replica record is upserted as its state changes during a transfer, and
    /// each change has to replace the previous record rather than accumulate.
    #[tokio::test]
    async fn a_replica_record_is_replaced_rather_than_duplicated() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(object_id, Vec::new(), now)),
            })
            .await
            .expect("put placement");

        for state in [
            ReplicaState::Pending,
            ReplicaState::Repairing,
            ReplicaState::Healthy,
        ] {
            catalog
                .apply(ClusterCommand::UpsertReplica {
                    object_id,
                    replica: Box::new(replica_of(node_id, state, now)),
                    at: now,
                })
                .await
                .expect("upsert replica");
            let stored = catalog
                .placement(object_id)
                .await
                .expect("read")
                .expect("placement");
            assert_eq!(stored.replicas.len(), 1, "{stored:?}");
            assert_eq!(stored.replicas[0].state, state);
        }
    }

    /// Reporting a verification result is how a scrub records what it found, and
    /// the observed checksum has to be kept for the next comparison.
    #[tokio::test]
    async fn a_verification_result_updates_the_replica_state() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(
                    object_id,
                    vec![replica_of(node_id, ReplicaState::Healthy, now)],
                    now,
                )),
            })
            .await
            .expect("put placement");

        catalog
            .apply(ClusterCommand::SetReplicaState {
                object_id,
                node_id,
                state: ReplicaState::Corrupt,
                checksum: Some(Checksum::sha256([8_u8; 32])),
                verified: true,
                at: now,
            })
            .await
            .expect("set replica state");

        let stored = catalog
            .placement(object_id)
            .await
            .expect("read")
            .expect("placement");
        assert_eq!(stored.replicas[0].state, ReplicaState::Corrupt);
        assert!(stored.replicas[0].verified_at.is_some());
    }

    /// Removing a replica has to release the node's accounting too, or the
    /// placement scheduler keeps believing the node is fuller than it is.
    #[tokio::test]
    async fn removing_a_replica_releases_the_nodes_accounting() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(
                    object_id,
                    vec![replica_of(node_id, ReplicaState::Healthy, now)],
                    now,
                )),
            })
            .await
            .expect("put placement");
        assert_eq!(catalog.node_replica_count(node_id).await.expect("count"), 1);

        catalog
            .apply(ClusterCommand::RemoveReplica {
                object_id,
                node_id,
                at: now,
            })
            .await
            .expect("remove replica");
        assert_eq!(catalog.node_replica_count(node_id).await.expect("count"), 0);
    }

    /// Raising the desired count is how an operator increases durability, and
    /// the new target has to be what the repair scheduler later reads.
    #[tokio::test]
    async fn the_desired_replica_count_can_be_changed() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(object_id, Vec::new(), now)),
            })
            .await
            .expect("put placement");

        catalog
            .apply(ClusterCommand::SetDesiredReplicas {
                object_id,
                desired: 5,
                at: now,
            })
            .await
            .expect("set desired");
        assert_eq!(
            catalog
                .placement(object_id)
                .await
                .expect("read")
                .expect("placement")
                .desired_replicas,
            5
        );
    }

    /// A tombstone is how a delete reaches a node that was offline when it
    /// happened. It may only be purged once every holder has acknowledged it,
    /// otherwise the returning node would keep bytes nobody can reach.
    #[tokio::test]
    async fn a_tombstone_survives_until_every_holder_acknowledges_it() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();
        catalog
            .apply(ClusterCommand::PutPlacement {
                placement: Box::new(placement_of(
                    object_id,
                    vec![replica_of(node_id, ReplicaState::Healthy, now)],
                    now,
                )),
            })
            .await
            .expect("put placement");

        catalog
            .apply(ClusterCommand::DeletePlacement { object_id, at: now })
            .await
            .expect("delete placement");
        let pending = catalog.pending_tombstones(10).await.expect("pending");
        assert!(
            pending
                .iter()
                .any(|tombstone| tombstone.object_id == object_id),
            "{pending:?}"
        );

        catalog
            .apply(ClusterCommand::AcknowledgeTombstone {
                object_id,
                node_id,
                at: now,
            })
            .await
            .expect("acknowledge");

        catalog
            .apply(ClusterCommand::PurgeTombstone { object_id })
            .await
            .expect("purge");
        assert!(catalog.tombstone(object_id).await.expect("read").is_none());
    }

    /// Commands naming a payload the cluster has no placement for must be
    /// refused rather than creating one implicitly.
    #[tokio::test]
    async fn replica_commands_against_an_unknown_placement_are_refused() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        let node_id = register(&catalog, now).await;
        let object_id = ObjectId::new();

        assert!(matches!(
            catalog
                .apply(ClusterCommand::UpsertReplica {
                    object_id,
                    replica: Box::new(replica_of(node_id, ReplicaState::Healthy, now)),
                    at: now,
                })
                .await,
            Err(ClusterCatalogError::PlacementNotFound(_))
        ));
        assert!(matches!(
            catalog
                .apply(ClusterCommand::SetDesiredReplicas {
                    object_id,
                    desired: 2,
                    at: now,
                })
                .await,
            Err(ClusterCatalogError::PlacementNotFound(_))
        ));
    }

    /// Listing placements is how the coordinator sweeps for repair work, so it
    /// has to page rather than hand back the whole cluster at once.
    #[tokio::test]
    async fn placements_are_listed_in_pages() {
        let (_directory, catalog) = initialized().await;
        let now = Timestamp::now();
        for _ in 0..3 {
            catalog
                .apply(ClusterCommand::PutPlacement {
                    placement: Box::new(placement_of(ObjectId::new(), Vec::new(), now)),
                })
                .await
                .expect("put placement");
        }

        let page = catalog.list_placements(None, 2).await.expect("list");
        assert_eq!(page.placements.len(), 2, "{page:?}");
        assert!(page.next_object_id.is_some(), "{page:?}");

        let rest = catalog
            .list_placements(page.next_object_id, 10)
            .await
            .expect("list");
        assert_eq!(rest.placements.len(), 1, "{rest:?}");
    }
}
