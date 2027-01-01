//! Receiver durability, exact byte identities and sender/owner separation.
//! Ported from `tests/test_artifact_transfers.py`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;

use super::{attach, code, object_files, storage_disabled, Node, PEER_BASE};
use crate::catalog::ArtifactFilter;
use crate::error::{Error, Result};
use crate::http::{PeerHead, PeerRequest, PeerTransport};
use crate::models::{
    Artifact, ArtifactState, ContentKind, DestinationRef, OutagePolicy, Transfer, TransferManifest,
    TransferState, Validate, MAX_CHUNK_BYTES,
};
use crate::service::{ArtifactOptions, StorageService};
use crate::transfers::{artifact_filename, hooks, sha256_hex, TransferReceiver};

fn manifest(owner: &Node, payload: &[u8]) -> TransferManifest {
    let destination =
        json!({"node_id": owner.service.node_id, "location_id": owner.default_location()});
    TransferManifest::validate(&json!({
        "artifact": {
            "artifact_id": Uuid::new_v4().to_string(),
            "owner_node_id": owner.service.node_id,
            "origin_node_id": Uuid::new_v4().to_string(),
            "kind": "snapshot",
            "size_bytes": payload.len(),
            "sha256": sha256_hex(payload),
            "created_at": 1, "updated_at": 1,
            "requested_destination": destination,
            "policy_revision": 1,
        },
        "destination": destination,
        "idempotency_key": Uuid::new_v4().to_string(),
    }))
    .unwrap()
}

fn append(
    receiver: &TransferReceiver,
    transfer: &Transfer,
    offset: i64,
    data: &[u8],
) -> Result<Transfer> {
    receiver.append(&transfer.transfer_id, offset, data, &sha256_hex(data))
}

fn put(node: &Node, data: &[u8]) -> Result<Artifact> {
    node.service.put_bytes(ContentKind::Snapshot, data, None, &ArtifactOptions::default())
}

fn read(service: &StorageService, artifact: &Artifact) -> Vec<u8> {
    std::fs::read(service.resolve(&artifact.artifact_id).unwrap()).unwrap()
}

fn listed(service: &StorageService) -> usize {
    service.catalog.list(&ArtifactFilter::default()).unwrap().len()
}

fn reserved(service: &StorageService) -> i64 {
    service.locations.describe(None).unwrap().reserved_bytes
}

/// Send everything to `owner`, spooling up to five bytes locally if it is out.
fn spool_policy(source: &Node, owner: &Node, spool_max_bytes: i64) {
    let mut policy = source.service.get_policy().unwrap();
    policy.default_destination = DestinationRef::node(owner.service.node_id.clone());
    policy.spool_max_bytes = spool_max_bytes;
    policy.outage_policy = OutagePolicy::LocalSpool;
    source.service.set_policy(&policy, None).unwrap();
}

fn send_to(source: &Node, owner: &Node) {
    let mut policy = source.service.get_policy().unwrap();
    policy.default_destination = DestinationRef::node(owner.service.node_id.clone());
    source.service.set_policy(&policy, None).unwrap();
}

#[test]
fn chunk_retry_restart_and_idempotent_commit() {
    let owner = Node::new("owner");
    let declaration = manifest(&owner, b"abcdef");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&declaration).unwrap();
    assert_eq!(transfers.begin(&declaration).unwrap().transfer_id, transfer.transfer_id);
    assert_eq!(reserved(&owner.service), 6);
    assert_eq!(append(transfers, &transfer, 0, b"abc").unwrap().offset, 3);
    // A retry of acknowledged bytes is accepted and changes nothing.
    assert_eq!(append(transfers, &transfer, 0, b"abc").unwrap().offset, 3);
    assert_eq!(append(transfers, &transfer, 1, b"bc").unwrap().offset, 3);
    let restarted = owner.restarted();
    assert_eq!(restarted.transfers.status(&transfer.transfer_id).unwrap().offset, 3);
    append(&restarted.transfers, &transfer, 3, b"def").unwrap();
    let committed = restarted.transfers.commit(&transfer.transfer_id).unwrap();
    assert_eq!(restarted.transfers.commit(&transfer.transfer_id).unwrap(), committed);
    assert_eq!(read(&restarted, &committed), b"abcdef");
    assert_eq!(listed(&restarted), 1);
    assert_eq!(reserved(&restarted), 0);
    // Stored under an opaque name, with nothing left over.
    let names: Vec<String> = std::fs::read_dir(owner.media())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != crate::locations::MARKER)
        .collect();
    assert_eq!(names, [format!(".tailcam-object-{}.jpg", committed.artifact_id)]);
    assert_eq!(committed.owner_node_id, owner.service.node_id);
    assert_eq!(committed.state, ArtifactState::Committed);
    assert_eq!(committed.owner_online, Some(true));
    assert_eq!(code(append(&restarted.transfers, &transfer, 6, b"x")), "transfer_closed");
    assert_eq!(code(restarted.transfers.cancel(&transfer.transfer_id)), "already_committed");
}

#[test]
fn unacknowledged_tail_truncated_on_resume() {
    let owner = Node::new("tail");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&manifest(&owner, b"abcdef")).unwrap();
    append(transfers, &transfer, 0, b"abc").unwrap();
    let incoming = owner.media().join(format!(".tailcam-incoming-{}", transfer.transfer_id));
    {
        use std::io::Write;
        let mut stream = std::fs::OpenOptions::new().append(true).open(&incoming).unwrap();
        stream.write_all(b"unacknowledged interrupted write").unwrap();
    }
    append(transfers, &transfer, 3, b"def").unwrap();
    let artifact = transfers.commit(&transfer.transfer_id).unwrap();
    assert_eq!(read(&owner.service, &artifact), b"abcdef");
}

#[test]
fn invalid_chunks_never_advance_offset() {
    let oversized = vec![b'x'; MAX_CHUNK_BYTES + 1];
    let cases: [(i64, &[u8], &str); 5] = [
        (1, b"x", "offset_mismatch"),
        (0, b"1234567", "offset_mismatch"),
        (-1, b"x", "invalid_chunk"),
        (0, b"", "invalid_chunk"),
        (0, &oversized, "invalid_chunk"),
    ];
    for (offset, data, expected) in cases {
        let owner = Node::new("invalid-chunk");
        let transfers = &owner.service.transfers;
        let transfer = transfers.begin(&manifest(&owner, b"abcdef")).unwrap();
        assert_eq!(code(append(transfers, &transfer, offset, data)), expected);
        assert_eq!(transfers.status(&transfer.transfer_id).unwrap().offset, 0);
    }
}

#[test]
fn a_retry_must_carry_the_acknowledged_bytes() {
    let owner = Node::new("retry-bytes");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&manifest(&owner, b"abcdef")).unwrap();
    append(transfers, &transfer, 0, b"abcd").unwrap();
    assert_eq!(code(append(transfers, &transfer, 0, b"abXd")), "chunk_conflict");
    // A retry that reaches past the acknowledged offset is not a retry.
    assert_eq!(code(append(transfers, &transfer, 2, b"cdef")), "offset_mismatch");
    assert_eq!(transfers.status(&transfer.transfer_id).unwrap().offset, 4);
    // Acknowledged bytes that are no longer on disk cannot be built on.
    let incoming = owner.media().join(format!(".tailcam-incoming-{}", transfer.transfer_id));
    std::fs::OpenOptions::new().write(true).open(&incoming).unwrap().set_len(2).unwrap();
    assert_eq!(code(append(transfers, &transfer, 4, b"ef")), "transfer_damaged");
    assert_eq!(code(transfers.status("not-a-uuid")), "transfer_missing");
    assert_eq!(code(transfers.status(&Uuid::new_v4().to_string())), "transfer_missing");
}

#[test]
fn checksum_errors_preserve_recoverable_transfer() {
    let owner = Node::new("checksum");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&manifest(&owner, b"right")).unwrap();
    let wrong_digest = transfers.append(&transfer.transfer_id, 0, b"wrong", &"0".repeat(64));
    assert_eq!(code(wrong_digest), "checksum_mismatch");
    assert_eq!(code(transfers.commit(&transfer.transfer_id)), "transfer_incomplete");
    append(transfers, &transfer, 0, b"wrong").unwrap();
    assert_eq!(code(transfers.commit(&transfer.transfer_id)), "checksum_mismatch");
    assert_eq!(listed(&owner.service), 0);
    assert_eq!(transfers.status(&transfer.transfer_id).unwrap().state, TransferState::Receiving);
    // The wrong bytes are still only under the incoming name.
    assert!(object_files(&owner.media()).is_empty());
    let cancelled = transfers.cancel(&transfer.transfer_id).unwrap();
    assert_eq!(cancelled.state, TransferState::Cancelled);
    assert_eq!(reserved(&owner.service), 0);
    assert_eq!(std::fs::read_dir(owner.media()).unwrap().count(), 1); // the marker
}

#[test]
fn manifest_identity_conflicts() {
    let owner = Node::new("conflict");
    let transfers = &owner.service.transfers;
    let declaration = manifest(&owner, b"x");
    let transfer = transfers.begin(&declaration).unwrap();
    let mut changed = declaration.clone();
    changed.artifact.sha256 = "0".repeat(64);
    assert_eq!(code(transfers.begin(&changed)), "transfer_conflict");
    // Delivery observations may differ between attempts.
    let mut observed = declaration.clone();
    observed.artifact.updated_at = 99.0;
    observed.artifact.owner_online = Some(false);
    assert_eq!(transfers.begin(&observed).unwrap().transfer_id, transfer.transfer_id);
    // Another node's transfer is not this node's to receive.
    let mut elsewhere = manifest(&owner, b"x");
    elsewhere.destination.node_id = Uuid::new_v4().to_string();
    assert_eq!(code(transfers.begin(&elsewhere)), "owner_mismatch");
    // Nor is one larger than the policy allows.
    let mut policy = owner.service.get_policy().unwrap();
    policy.artifact_max_bytes = 3;
    owner.service.set_policy(&policy, None).unwrap();
    assert_eq!(code(transfers.begin(&manifest(&owner, b"four"))), "artifact_too_large");
}

#[test]
fn crash_after_atomic_rename_before_database_commit() {
    let owner = Node::new("crash");
    let declaration = manifest(&owner, b"durable");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&declaration).unwrap();
    append(transfers, &transfer, 0, b"durable").unwrap();
    hooks::fail_after_rename(true);
    let interrupted = transfers.commit(&transfer.transfer_id);
    hooks::fail_after_rename(false);
    assert!(matches!(interrupted, Err(Error::Internal(_))));
    // The file is published under its final name, but nothing lists it yet.
    let final_name = artifact_filename(&declaration.artifact);
    assert!(owner.media().join(&final_name).exists());
    assert!(!owner.media().join(format!(".tailcam-incoming-{}", transfer.transfer_id)).exists());
    assert_eq!(listed(&owner.service), 0);
    assert_eq!(transfers.status(&transfer.transfer_id).unwrap().state, TransferState::Receiving);
    // After a restart the commit finds the final file, verifies it and records it.
    let restarted = owner.restarted();
    let artifact = restarted.transfers.commit(&transfer.transfer_id).unwrap();
    assert_eq!(read(&restarted, &artifact), b"durable");
    assert_eq!(reserved(&restarted), 0);
}

#[test]
fn recovery_refuses_a_final_file_with_the_wrong_bytes() {
    let owner = Node::new("crash-wrong");
    let declaration = manifest(&owner, b"durable");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&declaration).unwrap();
    append(transfers, &transfer, 0, b"durable").unwrap();
    hooks::fail_after_rename(true);
    let _ = transfers.commit(&transfer.transfer_id);
    hooks::fail_after_rename(false);
    std::fs::write(owner.media().join(artifact_filename(&declaration.artifact)), b"tampered")
        .unwrap();
    assert_eq!(code(transfers.commit(&transfer.transfer_id)), "checksum_mismatch");
    assert_eq!(listed(&owner.service), 0);
    // And with no file at all, the declared bytes are simply missing.
    std::fs::remove_file(owner.media().join(artifact_filename(&declaration.artifact))).unwrap();
    assert_eq!(code(transfers.commit(&transfer.transfer_id)), "transfer_damaged");
}

#[test]
fn unmounted_root_rejects_chunk_without_boot_disk_write() {
    let owner = Node::new("unmounted");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&manifest(&owner, b"abc")).unwrap();
    let root = owner.media();
    std::fs::rename(&root, root.with_file_name("detached")).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert!(append(transfers, &transfer, 0, b"abc").is_err());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn directory_handle_anchors_write_during_root_replacement() {
    let owner = Node::new("anchor");
    let transfers = &owner.service.transfers;
    let transfer = transfers.begin(&manifest(&owner, b"abc")).unwrap();
    let root = owner.media();
    let detached = root.with_file_name("detached");
    // The drive is swapped after the identity check, just before the open.
    let (from, to) = (root.clone(), detached.clone());
    hooks::on_next_open(move |_| {
        std::fs::rename(&from, &to).unwrap();
        std::fs::create_dir(&from).unwrap();
    });
    append(transfers, &transfer, 0, b"abc").unwrap();
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    let incoming = detached.join(format!(".tailcam-incoming-{}", transfer.transfer_id));
    assert_eq!(std::fs::read(incoming).unwrap(), b"abc");
}

#[cfg(unix)]
#[test]
fn linked_transfer_targets_are_refused() {
    let owner = Node::new("links");
    let transfers = &owner.service.transfers;
    let victim = owner.scratch.path("victim");
    std::fs::write(&victim, b"someone else's file").unwrap();
    // A symbolic link under the incoming name: the open itself fails.
    let transfer = transfers.begin(&manifest(&owner, b"abc")).unwrap();
    let incoming = owner.media().join(format!(".tailcam-incoming-{}", transfer.transfer_id));
    std::os::unix::fs::symlink(&victim, &incoming).unwrap();
    assert!(matches!(append(transfers, &transfer, 0, b"abc"), Err(Error::Io(_))));
    // A hard link: the file opens, and is refused for having a second name.
    std::fs::remove_file(&incoming).unwrap();
    std::fs::hard_link(&victim, &incoming).unwrap();
    assert_eq!(code(append(transfers, &transfer, 0, b"abc")), "invalid_file");
    assert_eq!(std::fs::read(&victim).unwrap(), b"someone else's file");
    assert_eq!(transfers.status(&transfer.transfer_id).unwrap().offset, 0);
}

#[test]
fn remote_bytes_and_catalog_live_at_selected_owner() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    let transport = attach(&source.service, &owner.service);
    let mut policy = source.service.get_policy().unwrap();
    policy.default_destination = DestinationRef::node(owner.service.node_id.clone());
    policy.zero_local_media = true;
    source.service.set_policy(&policy, None).unwrap();
    let artifact = put(&source, b"remote picture").unwrap();
    assert_eq!(artifact.owner_node_id, owner.service.node_id);
    assert_eq!(read(&owner.service, &artifact), b"remote picture");
    let cached = source.service.catalog.get(&artifact.artifact_id).unwrap().unwrap();
    assert_eq!(cached.owner_node_id, owner.service.node_id);
    assert!(object_files(&source.media()).is_empty());
    assert!(!source.scratch.path("storage-workspace").exists());
    assert!(transport.requests.lock().iter().all(|url| url.starts_with(PEER_BASE)));
    // The source cannot serve bytes it does not hold.
    assert_eq!(code(source.service.resolve(&artifact.artifact_id)), "remote_owner");
    // Zero local media: nothing may be planned onto this node.
    policy.default_destination = DestinationRef::node(source.service.node_id.clone());
    source.service.set_policy(&policy, None).unwrap();
    assert_eq!(code(put(&source, b"x")), "local_media_forbidden");
}

#[test]
fn destination_required_does_not_fallback_or_leak_peer_errors() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    attach(&source.service, &owner.service).fail_chunk.store(true, Ordering::Relaxed);
    send_to(&source, &owner);
    let failure = put(&source, b"bytes");
    let Err(Error::Storage(refusal)) = &failure else { panic!("{failure:?}") };
    assert_eq!((refusal.code, refusal.status_code), ("owner_unavailable", 503));
    assert!(!refusal.detail.contains("secret.invalid"));
    assert!(object_files(&source.media()).is_empty());
    // An owner nobody can resolve is unavailable too.
    source.service.set_resolve_peer(Arc::new(|_| None));
    assert_eq!(code(put(&source, b"bytes")), "owner_unavailable");
    source.service.set_resolve_peer(Arc::new(|_| Some("http://user:pw@owner.test".to_string())));
    assert_eq!(code(put(&source, b"bytes")), "owner_unavailable");
}

/// A peer whose content answer is scripted.
struct ContentPeer {
    encoded: bool,
    body_reads: std::sync::atomic::AtomicUsize,
}

impl PeerTransport for ContentPeer {
    fn send(
        &self,
        request: PeerRequest<'_>,
        on_head: &mut dyn FnMut(&PeerHead) -> Result<()>,
        on_body: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let accepts = request.headers.iter().find(|(name, _)| *name == "Accept-Encoding");
        assert_eq!(accepts.map(|(_, value)| value.as_str()), Some("identity"));
        let head = PeerHead::new(200);
        on_head(&if self.encoded { head.with_header("Content-Encoding", "gzip") } else { head })?;
        self.body_reads.fetch_add(1, Ordering::Relaxed);
        on_body(b"wei")?;
        on_body(b"ghts")
    }
}

#[test]
fn materialize_requests_identity_and_rejects_encoding_before_body() {
    for encoded in [false, true] {
        let (source, owner) = (Node::new("source"), Node::new("owner"));
        let artifact = owner
            .service
            .put_bytes(ContentKind::ModelOutput, b"weights", None, &ArtifactOptions::default())
            .unwrap();
        source
            .service
            .catalog
            .import_artifacts(&owner.service.node_id, std::slice::from_ref(&artifact))
            .unwrap();
        source.service.set_resolve_peer(Arc::new(|_| Some(PEER_BASE.to_string())));
        let peer = Arc::new(ContentPeer { encoded, body_reads: Default::default() });
        source.service.set_transport(peer.clone());
        let lease = source.service.workspace_for_artifact(&artifact.artifact_id, 100).unwrap();
        let outcome = source.service.materialize(&artifact.artifact_id, &lease);
        if encoded {
            assert_eq!(code(outcome), "invalid_peer_response");
            assert_eq!(peer.body_reads.load(Ordering::Relaxed), 0);
            assert_eq!(std::fs::read_dir(&lease.path).unwrap().count(), 0);
        } else {
            assert_eq!(std::fs::read(outcome.unwrap()).unwrap(), b"weights");
            assert_eq!(peer.body_reads.load(Ordering::Relaxed), 1);
        }
        lease.release(true).unwrap();
    }
}

#[test]
fn bounded_spool_and_recovery_preserve_artifact_identity() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    spool_policy(&source, &owner, 5);
    let artifact = put(&source, b"12345").unwrap();
    assert_eq!(artifact.state, ArtifactState::PendingTransfer);
    assert_eq!(artifact.owner_node_id, source.service.node_id);
    // The spool is a budget, and it is spent.
    assert_eq!(code(put(&source, b"x")), "spool_full");
    attach(&source.service, &owner.service);
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 1);
    let delivered = source.service.catalog.get(&artifact.artifact_id).unwrap().unwrap();
    assert_eq!(delivered.owner_node_id, owner.service.node_id);
    assert_eq!(read(&owner.service, &artifact), b"12345");
    assert!(object_files(&source.media()).is_empty());
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 0);
    // The handoff went out on the source's change feed.
    let changes = source.service.catalog.changes(0, 100).unwrap();
    let last = Artifact::from_json(changes.artifacts.last().unwrap().get()).unwrap();
    assert_eq!(last.owner_node_id, owner.service.node_id);
    for limit in [0, 101] {
        assert_eq!(code(source.service.retry_pending(None, limit)), "invalid_page");
    }
}

#[test]
fn source_retries_same_artifact_id_without_duplicate_owner_files() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    let transport = attach(&source.service, &owner.service);
    transport.fail_chunk.store(true, Ordering::Relaxed);
    send_to(&source, &owner);
    let options =
        ArtifactOptions { artifact_id: Some(Uuid::new_v4().to_string()), ..Default::default() };
    let retry = || source.service.put_bytes(ContentKind::Snapshot, b"retry", None, &options);
    assert!(retry().is_err());
    let first_transfer = owner.service.transfers.list(50, 0).unwrap().remove(0);
    transport.fail_chunk.store(false, Ordering::Relaxed);
    let result = retry().unwrap();
    assert_eq!(retry().unwrap(), result);
    assert_eq!(
        owner.service.transfers.list(50, 0).unwrap()[0].transfer_id,
        first_transfer.transfer_id
    );
    assert_eq!(listed(&owner.service), 1);
    // The same id with other bytes is a different artifact, and refused.
    let other = source.service.put_bytes(ContentKind::Snapshot, b"other", None, &options);
    assert_eq!(code(other), "artifact_conflict");
}

#[test]
fn spools_if_owner_disconnects_after_admission() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    let transport = attach(&source.service, &owner.service);
    transport.fail_chunk.store(true, Ordering::Relaxed);
    spool_policy(&source, &owner, 5);
    let artifact = put(&source, b"12345").unwrap();
    assert_eq!(artifact.state, ArtifactState::PendingTransfer);
    assert_eq!(artifact.owner_node_id, source.service.node_id);
    transport.fail_chunk.store(false, Ordering::Relaxed);
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 1);
    assert_eq!(read(&owner.service, &artifact), b"12345");
    assert_eq!(owner.service.transfers.list(50, 0).unwrap().len(), 1);
}

#[test]
fn secondary_owner_handoff_updates_both_catalogs() {
    let (source, primary, secondary) =
        (Node::new("source"), Node::new("primary"), Node::new("secondary"));
    attach(&source.service, &secondary.service);
    let mut policy = source.service.get_policy().unwrap();
    policy.default_destination = DestinationRef::node(primary.service.node_id.clone());
    policy.secondary_destination = Some(DestinationRef::node(secondary.service.node_id.clone()));
    policy.outage_policy = OutagePolicy::Secondary;
    policy.zero_local_media = true;
    source.service.set_policy(&policy, None).unwrap();
    let artifact = put(&source, b"secondary bytes").unwrap();
    assert_eq!(artifact.state, ArtifactState::Committed);
    assert_eq!(artifact.owner_node_id, secondary.service.node_id);
    assert_eq!(artifact.requested_destination.node_id, primary.service.node_id);
    // The primary comes back; the secondary can reach it and hands over.
    attach(&secondary.service, &primary.service);
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 1);
    assert_eq!(read(&primary.service, &artifact), b"secondary bytes");
    let owner_at = |node: &Node| {
        node.service.catalog.get(&artifact.artifact_id).unwrap().unwrap().owner_node_id
    };
    assert_eq!(owner_at(&secondary), primary.service.node_id);
    assert_eq!(owner_at(&source), primary.service.node_id);
    assert!(object_files(&source.media()).is_empty());
    assert!(object_files(&secondary.media()).is_empty());
}

#[test]
fn a_replaced_source_file_is_never_cleaned_up() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    attach(&source.service, &owner.service);
    let artifact = put(&source, b"original bytes").unwrap();
    let old_path = source.service.resolve(&artifact.artifact_id).unwrap();
    let target = DestinationRef::node(owner.service.node_id.clone());
    // The user put something else at the artifact's path.
    std::fs::write(&old_path, b"replacement user data").unwrap();
    let moved = source.service.transfer_artifact(&artifact.artifact_id, &target, true, None);
    assert_eq!(code(moved), "source_changed");
    assert_eq!(std::fs::read(&old_path).unwrap(), b"replacement user data");
    assert_eq!(listed(&owner.service), 0);
    std::fs::write(&old_path, b"original bytes").unwrap();
    let result =
        source.service.transfer_artifact(&artifact.artifact_id, &target, true, None).unwrap();
    assert_eq!(result.artifact_id, artifact.artifact_id);
    assert!(!old_path.exists());
    assert_eq!(owner.service.transfers.list(50, 0).unwrap().len(), 1);
    // Asking again for what is already so is not a second transfer.
    let again =
        source.service.transfer_artifact(&artifact.artifact_id, &target, true, None).unwrap();
    assert_eq!(again.owner_node_id, owner.service.node_id);
    assert_eq!(owner.service.transfers.list(50, 0).unwrap().len(), 1);
}

#[test]
fn a_copy_keeps_the_source_as_a_replica() {
    let node = Node::new("replica");
    let artifact = put(&node, b"two places").unwrap();
    let first = node.default_location();
    let second = node
        .service
        .register_location(
            node.scratch.path("second").to_str().unwrap(),
            &crate::locations::Registration {
                create: true,
                make_default: false,
                ..Default::default()
            },
        )
        .unwrap();
    let target =
        DestinationRef::new(node.service.node_id.clone(), Some(second.location_id.clone()));
    let copied =
        node.service.transfer_artifact(&artifact.artifact_id, &target, false, None).unwrap();
    assert_eq!(copied.state, ArtifactState::Replicated);
    assert_eq!(copied.location_id.as_deref(), Some(second.location_id.as_str()));
    assert_eq!(
        copied.replicas,
        [DestinationRef::new(node.service.node_id.clone(), Some(first.clone()))]
    );
    assert_eq!(object_files(&node.media()).len(), 1);
    assert_eq!(read(&node.service, &copied), b"two places");
    // A policy of two copies keeps the sources even when a move is asked for.
    let mut retention = copied.retention.clone();
    retention.min_replicas = 2;
    node.service.set_retention(&artifact.artifact_id, &retention).unwrap();
    let third = node
        .service
        .register_location(
            node.scratch.path("third").to_str().unwrap(),
            &crate::locations::Registration {
                create: true,
                make_default: false,
                ..Default::default()
            },
        )
        .unwrap();
    let onward = DestinationRef::new(node.service.node_id.clone(), Some(third.location_id.clone()));
    let moved = node.service.transfer_artifact(&artifact.artifact_id, &onward, true, None);
    assert_eq!(code(moved), "replicas_required");
    assert_eq!(object_files(&node.media()).len(), 1);
    assert_eq!(object_files(&node.scratch.path("second")).len(), 1);
    // As in 1.10: an artifact cannot be sent back to a location that received
    // it before. The earlier transfer there is matched as "the same transfer"
    // and answers with the artifact's present location, which is not the one
    // asked for. Kept as it is; see the port report.
    let back = DestinationRef::new(node.service.node_id.clone(), Some(first));
    let returned = node.service.transfer_artifact(&artifact.artifact_id, &back, false, None);
    assert_eq!(code(returned), "invalid_commit");
}

#[test]
fn transfer_listing_has_common_public_shape() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    spool_policy(&source, &owner, 10);
    put(&source, b"bytes").unwrap();
    let records = source.service.list_transfers(50, 0).unwrap();
    let directions: Vec<&str> =
        records.iter().map(|item| item["direction"].as_str().unwrap()).collect();
    assert!(directions.contains(&"receiver") && directions.contains(&"outbound"));
    let keys = [
        "transfer_id",
        "artifact_id",
        "location_id",
        "offset",
        "size_bytes",
        "state",
        "created_at",
        "updated_at",
        "error_code",
        "direction",
        "requested_destination",
        "actual_owner_node_id",
    ];
    for item in &records {
        let item = item.as_object().unwrap();
        assert_eq!(item.keys().map(String::as_str).collect::<Vec<_>>(), keys);
        assert!(Transfer::validate(&Value::Object(item.clone())).is_ok());
    }
    let outbound = records.iter().find(|item| item["direction"] == "outbound").unwrap();
    assert_eq!(outbound["state"], "receiving");
    assert_eq!(outbound["requested_destination"]["node_id"], json!(owner.service.node_id));
    for (limit, offset) in [(0, 0), (1001, 0), (1, -1)] {
        assert_eq!(code(source.service.list_transfers(limit, offset)), "invalid_page");
    }
}

#[test]
fn zero_byte_transfers_still_obey_queue_limit() {
    let owner = Node::new("queue");
    let transfers = &owner.service.transfers;
    transfers.set_max_active_transfers(2);
    let first = transfers.begin(&manifest(&owner, b"")).unwrap();
    transfers.begin(&manifest(&owner, b"")).unwrap();
    assert_eq!(code(transfers.begin(&manifest(&owner, b""))), "transfer_queue_full");
    transfers.cancel(&first.transfer_id).unwrap();
    let third = transfers.begin(&manifest(&owner, b"")).unwrap();
    // An empty artifact commits without ever receiving a chunk.
    let artifact = transfers.commit(&third.transfer_id).unwrap();
    assert_eq!(read(&owner.service, &artifact), b"");
}

fn outbound_job(service: &StorageService) -> (String, serde_json::Map<String, Value>) {
    service
        .catalog
        .with(|conn| {
            let (id, data): (String, String) =
                conn.query_row("SELECT id,data FROM storage_outbound", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            Ok((id, serde_json::from_str(&data)?))
        })
        .unwrap()
}

#[test]
fn expired_spool_stops_retrying_and_explicit_deletion_frees_budget() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    spool_policy(&source, &owner, 5);
    let artifact = put(&source, b"12345").unwrap();
    let (id, mut job) = outbound_job(&source.service);
    // The job is the dictionary Python writes, key for key.
    assert_eq!(
        job.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "id",
            "artifact_id",
            "destination",
            "state",
            "created_at",
            "updated_at",
            "attempts",
            "error_code",
            "spooled",
            "spool_token",
            "source_cleanup",
            "expires_at",
            "next_attempt",
            "source_location_id",
        ]
    );
    assert_eq!(job["spool_token"], json!(format!("spool:{}", artifact.artifact_id)));
    assert_eq!(job["next_attempt"], json!(0));
    job.insert("expires_at".to_string(), json!(1));
    source
        .service
        .catalog
        .with(|conn| {
            conn.execute(
                "UPDATE storage_outbound SET data=?1 WHERE id=?2",
                rusqlite::params![Value::Object(job).to_string(), id],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 0);
    let state = |id: &str| source.service.catalog.get(id).unwrap().unwrap().state;
    assert_eq!(state(&artifact.artifact_id), ArtifactState::Failed);
    let (_, job) = outbound_job(&source.service);
    assert_eq!(
        (&job["state"], &job["error_code"], &job["attempts"]),
        (&json!("failed"), &json!("spool_expired"), &json!(1))
    );
    // An expired job is left alone by later passes, but can be asked for by id.
    assert_eq!(source.service.retry_pending(None, 10).unwrap(), 0);
    assert_eq!(outbound_job(&source.service).1["attempts"], json!(1));
    assert_eq!(source.service.retry_pending(Some(&id), 10).unwrap(), 0);
    assert_eq!(outbound_job(&source.service).1["attempts"], json!(2));
    assert_eq!(read(&source.service, &artifact), b"12345");
    assert!(source.service.delete(&artifact.artifact_id).unwrap());
    assert_eq!(outbound_job(&source.service).1["state"], json!("cancelled"));
    let next_artifact = put(&source, b"12345").unwrap();
    assert_eq!(next_artifact.state, ArtifactState::PendingTransfer);
}

#[test]
fn pending_local_spool_pauses_when_storage_role_is_disabled() {
    let (source, owner) = (Node::new("source"), Node::new("owner"));
    spool_policy(&source, &owner, 5);
    let artifact = put(&source, b"12345").unwrap();
    let restarted = source.restarted_with(storage_disabled());
    let transport = attach(&restarted, &owner.service);
    assert_eq!(restarted.retry_pending(None, 10).unwrap(), 0);
    assert!(transport.requests.lock().is_empty());
    assert_eq!(read(&restarted, &artifact), b"12345");
    let outbound: Vec<Value> = restarted
        .list_transfers(50, 0)
        .unwrap()
        .into_iter()
        .filter(|record| record["direction"] == "outbound")
        .collect();
    assert_eq!(outbound[0]["error_code"], json!("role_disabled"));
    assert_eq!(outbound[0]["state"], json!("failed"));
    // The delay before the next attempt grows: 2 s after the first failure.
    let (_, job) = outbound_job(&restarted);
    let wait = job["next_attempt"].as_f64().unwrap() - job["updated_at"].as_f64().unwrap();
    assert!((1.9..2.1).contains(&wait), "{wait}");
}
