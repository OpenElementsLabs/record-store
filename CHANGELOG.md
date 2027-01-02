# Changelog

Notable changes to Record Store. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Record Store uses
[semantic versioning](https://semver.org/spec/v2.0.0.html).

The section for a released version is what the GitHub Release for that version
publishes, so keep it factual and written for the people upgrading.

## [Unreleased]

## [0.4.0] - 2027-01-02

A minor release that fixes several ways an upload could be lost or damaged: completing a
multipart upload twice, repairing storage while clients upload, and disk or database
errors at the wrong moment. It also closes a permission gap for auditors. The metadata
schema is unchanged, and 0.3.0 can still open the data.

One known security problem is still open. Read **Known issues** before you expose a
deployment to the internet.

### Upgrading

- **From 0.3.0, replace the image or binary.** Nothing is migrated on first start, and a
  standalone deployment moves back to 0.3.0 by the same swap. From an older release,
  upgrade through each minor release in turn and start each one once.
- **If you run the binary directly, check the working directory for a `.env` file.** The
  server and the CLI now read one; see **Added**. The container image and the systemd
  unit turn this off.
- **Clustered deployments restart every member together.** The internal protocol
  moves to major version 2 because metadata consensus now runs on openraft 0.10,
  whose messages differ from 0.9's. A member on this release refuses peers on an
  older one, and the other way round, so a rolling upgrade is not possible: stop
  every member, replace the binary or image, then start them all. The consensus
  log, vote, applied position and snapshots on disk are read unchanged; nothing is
  migrated. Moving a cluster back to 0.3.0 is not supported, because its log can contain
  commands that 0.3.0 does not know. Standalone deployments are not affected.

### Known issues

- **Requests without credentials can use up the server's memory**
  ([GHSA-3xw2-8qg4-c52p](https://github.com/OpenElementsLabs/record-store/security/advisories/GHSA-3xw2-8qg4-c52p),
  high severity). Every rejected request is written to the audit log, and the queue in
  front of it has no limit. 0.3.0 and earlier have the same problem. Until a release
  fixes it, limit request rates and concurrent connections per client at the
  [reverse proxy](docs/deployment/reverse-proxy.md) in front of the S3 API, and keep the
  management API off public networks.

### Changed

- **Metadata consensus moves from openraft 0.9 to 0.10.** Members still send
  snapshots in chunks over the existing internal RPC. A newly elected leader
  only accepts writes once a quorum has acknowledged it; writes that arrive in
  that window, usually one heartbeat long, wait for it and then proceed instead of
  failing.
- **Timestamps are handled by `jiff` instead of `chrono`.** Every stored and
  transmitted form is unchanged: JSON in stored records and the management API,
  RFC 3339 in S3 listings, ISO 8601 with milliseconds in Object Lock XML, HTTP
  dates in headers, and the microseconds the audit chain hashes. Two edge cases
  differ: a leap second (`:60`) in an incoming date is read as `:59`, and the
  latest representable time is the end of the year 9999.
- **The console image runs on Node.js 24 again**, the version the console is
  tested with in CI and the one the documentation names. Its base image had been
  moved to Node.js 26 by an automated update.
- **The binaries are built with Rust 1.101.0**, up from 1.97.1. The server image's build
  stage now uses the release that `rust-toolchain.toml` pins. Before, the image named a
  newer one and downloaded the pinned release on every build.
- **The embedded database library moves from `redb` 4 to 5.** Database files keep their
  format, and 0.3.0 can still open them.

### Added

- **`record-store version` names the compiler that built the binary**, on a new
  `rustc` line (and a `rustc` field with `--json`). The server's startup log line
  carries it too.
- **Settings can come from a `.env` file** in the working directory, for local
  development. Variables in the process environment take precedence. A malformed file, or
  one that every user can write to, stops the start. `RECORD_STORE_DOTENV=false` turns it
  off. See [Environment Variables](docs/reference/environment-variables.md#env-file).

### Security

- **An auditor token can no longer read objects through their names**
  ([GHSA-r7pg-9xw7-3663](https://github.com/OpenElementsLabs/record-store/security/advisories/GHSA-r7pg-9xw7-3663)).
  The management API decided what a role may do by matching text in the request
  path, which includes bucket and object names. Some names, such as a bucket
  called `object-lock-archive` or an object called `object-lock-report.pdf`, let
  an auditor download object content, list the bucket and read its versions.
  Roles are now checked against the route a request matched. Every route an
  auditor was meant to reach still works, and the storage administrator's checks
  are unchanged.
- `chrono` is no longer used, which closes RUSTSEC-2026-0543 (`chrono` is
  unmaintained). It came both from Record Store's own crates and through
  openraft 0.9.
- `serde_json` moves to 1.0.157, which closes RUSTSEC-2026-0649,
  RUSTSEC-2026-0650 and RUSTSEC-2026-0659, and `serde` moves to 1.0.230, off
  the yanked 1.0.229.
- `url` moves from 2.5.8 to 2.5.9 (with `form_urlencoded` 1.2.3), closing
  RUSTSEC-2026-0592, and `quinn-udp` from 0.5.15 to 0.5.16, closing
  RUSTSEC-2026-0538. `pin-project-lite` moves from the yanked 0.2.17 to 0.2.19.
- `rustix` moves from 1.1.4 to 1.1.6, closing RUSTSEC-2026-0486, and `pulldown-cmark`
  from 0.13.5 to 0.13.6, closing RUSTSEC-2026-0433. Both are used only at build time and
  are not in the binaries.
- The console moves from Next.js 16.4.2 to 16.5.3, closing seven moderate advisories:
  GHSA-7qx7-33qx-rqx2, GHSA-f3mh-rxg3-f5g2, GHSA-mfr8-8qww-v76h, GHSA-pc58-hwjq-p385,
  GHSA-rhh4-g77r-r9qj, GHSA-vc7v-qv4w-wrv8 and GHSA-vvgp-ww4w-46vf. `es-toolkit` moves
  from 1.51.0 to 1.54.0 (GHSA-mc5p-3gj7-h877, high severity), and `semver` from 7.8.5 to
  7.8.6 (GHSA-rfgr-cjwv-66j6).

### Fixed

- **Storage repair no longer deletes the file of a running upload.** An upload's file
  is in place shortly before its metadata is saved. `record-store storage repair
  --apply` and the console's **Reclaim** took such a file for an orphan, and the upload
  then succeeded for an object without its bytes. Repair now skips uploads that are not
  finished, so it can run while clients are uploading. Files left by an interrupted
  upload are skipped too; the next restart settles them.

  Inspection and repair count the skipped files in the new field `unsettled_payloads`.
  They are no longer part of `data_without_metadata`.

- **Completing a multipart upload twice no longer loses the object.** When two
  `CompleteMultipartUpload` requests for one upload overlapped, which happens when an
  SDK retries after a timeout, both could publish the same file. In a bucket without
  versioning the second commit then deleted it, although a client had been told the
  upload succeeded. In a versioned bucket, a retry after an overwrite could rewrite the
  older version's file and put it back on top. An upload is now completed once:
    - A second completion waits for the one in progress and gets the same result.
    - A retry gets the saved result for 24 hours, even if the key has been overwritten
      or deleted. A retry with a different part list gets `InvalidPart`.
    - An abort waits for a completion in progress. If the completion succeeds, the
      abort gets `NoSuchUpload` and the object stays. Before, the abort could succeed
      while the object was published anyway.

  Results are kept in a new table of the metadata catalog. Nothing is migrated and the
  schema version stays the same.

- **A failed multipart part upload no longer leaves its file on disk.** A disk
  error, crash or cancelled request after the part was moved into place could leave
  a file that nothing would ever remove. Parts now get the same recovery record as
  ordinary uploads: a failed part is removed at once where possible, and otherwise
  at the next start. Files already left behind by earlier versions are found by
  `record-store storage repair`.

- **An upload whose commit fails in the metadata database keeps its file until the
  next start.** Such a failure does not say whether the change was saved, and the
  file used to be removed regardless. Start-up recovery now checks the catalog and
  removes the file only if nothing refers to it.

- **A range read always returns bytes of the version it describes.** The range was
  worked out from the object's size before the object was opened, so an overwrite
  in between could return a slice of the new object at positions that belonged to
  the old one. The range is now resolved against the version that is opened, and
  `Content-Range` and `Content-Length` come from that same version. This covers S3
  reads, including `versionId` and the null version, console previews, share links
  and embeds. A range read of the null version no longer fails when an overwrite
  replaces that version mid-request.

- **Shutdown finishes within `server.shutdown_grace_period_seconds`.** The setting
  used to bound only HTTP draining, so a batch of slow webhook deliveries could keep
  the process running until the service manager killed it. It now covers the whole
  shutdown: each background worker finishes the item it is on and starts no other.
  An unfinished webhook delivery is sent again after the restart, so a receiver may
  see it twice.

- **Storage discovery no longer blocks server threads.** Reading the mount table and
  measuring each mount now run off the async runtime, with a five-second deadline.
  At most four mounts are measured at once. A mount that fails or does not answer
  in time, such as an unreachable NFS share, is reported with health `unavailable`
  instead of stalling other requests, and it is not measured again until its
  earlier check returns. Each such mount holds one server thread until the share
  recovers or the server restarts. While four of them are stuck, other mounts are
  listed with health `unknown` and no capacity.

- **In cluster mode, only the leader runs lifecycle expiration.** Every member
  used to scan and expire the same objects. Scans now run only on the member that
  leads with a confirmed quorum. If leadership moves during a scan, the old leader
  finishes the expiry it has started and stops before the next one; the new
  leader picks up the rest. Clustered deployments are still experimental;
  standalone servers are unaffected.

## [0.3.0] - 2026-10-29

A minor release: a written compatibility promise, a start-up check that refuses
clustered deployment modes nobody chose, and security fixes in the server's and the
console's dependencies. The on-disk format, the metadata schema and the S3 API are
unchanged from 0.2.1.

### Upgrading

- **From 0.2.0 or 0.2.1, replace the image or binary.** Nothing is migrated on first
  start, and moving back to 0.2.1 is the same swap. From 0.1.3, upgrade to 0.2.1 and
  start it once first, as the [0.2.0 notes](#020---2026-09-25) describe.
- **Standalone deployments need no change.** A deployment whose `server.mode` is
  `cluster` or `control` no longer starts unless `server.unsupported_cluster_mode`
  (`RECORD_STORE_UNSUPPORTED_CLUSTER_MODE`) is `true`. Run `doctor` with the new
  version before starting it, as [Upgrading](docs/deployment/upgrading.md) shows; the
  `deployment_mode` check reports whether this applies. 0.2.1 does not know the
  setting and refuses a configuration file that contains it, so remove it before
  moving back.

### Added

- **A compatibility promise.** [Compatibility and Support](docs/reference/compatibility.md)
  states which interfaces are covered, what a patch, minor and major release may
  change, the supported upgrade path, how long a deprecation lasts, and which
  releases receive fixes. It applies from 1.0.0; until then it records how 0.x
  releases already behave.

### Changed

- **Undocumented deployment modes are refused at start-up.** A `server.mode` other
  than `standalone` now fails the `deployment_mode` start-up check, and `doctor`
  reports it, unless `server.unsupported_cluster_mode` acknowledges that the mode is
  unsupported and outside the compatibility promise. Standalone deployments are
  unaffected. The `cluster` and `node` CLI commands are hidden from `--help`.

### Fixed

- **The weekly release-gate run was always blocked.** Its fuzzing stage ran seven
  targets for 300 seconds each, which with the build exceeded the 30-minute gate
  timeout, so `SEC-FUZZ` timed out on every scheduled run since 0.2.1 without
  finding anything. The scheduled stage now gives all targets 30 minutes together,
  split evenly, after building them, under a 45-minute timeout (gate matrix
  2026.10.08-1). `tests/fuzz-smoke.sh` takes `FUZZ_TOTAL_SECONDS` for this. The same
  run also failed its repository job by asking for two gates the scheduled stage
  does not include; that job now runs only the gates the stage selects.
- The README described the tamper-evident audit history as in development; it
  shipped in 0.2.0.

### Security

Dependency updates only; none needs action beyond upgrading.

- `ctutils` moves from 0.4.2 to 0.4.5, closing RUSTSEC-2026-0385: mask generation
  and `u128` comparisons were not constant-time. It is used through `aes-gcm` in
  the auth, events and sharing crates.
- `rustls` moves from 0.23.45 to 0.23.46 (RUSTSEC-2026-0346 to RUSTSEC-2026-0349),
  `rustls-webpki` from 0.103.14 to 0.103.16 (RUSTSEC-2026-0382), `webpki-roots`
  from 1.0.9 to 1.0.10 (RUSTSEC-2026-0381), and `quinn-proto` from 0.11.17 to
  0.11.19 (RUSTSEC-2026-0338, -0340 and -0343). All four arrive through `reqwest`.
- `tokio` moves from 1.53.1 to 1.54.1, closing RUSTSEC-2026-0386: its safe
  `AsyncFd` constructors could lead to a use-after-free. Record Store does not call
  `AsyncFd`.
- The console moves from Next.js 16.3.5 to 16.4.2, closing GHSA-2464-fhr4-w9xw,
  GHSA-673q-mjm6-r5xr and GHSA-p3m5-59mp-jv5r (two of them critical) and the six
  high-severity advisories fixed in 16.3.8. `sharp` moves from 0.35.4 to 0.35.5
  and `source-map-js` from 1.2.1 to 1.2.2, both for high-severity advisories.
- `pulldown-cmark` moves from 0.13.4 to 0.13.5, closing RUSTSEC-2026-0414. It is
  used only at build time, through `prost-build`, and is not in the binary.

## [0.2.1] - 2026-09-25

The first complete publication of 0.2. Upgrade from 0.1.3 as the
[0.2.0 notes](#020---2026-09-25) describe; everything there applies unchanged. A
deployment running the 0.2.0 image can move to 0.2.1 by replacing the image: the
data format, configuration and API are the same.

### Fixed

- **0.2.0 was never released in full.** Its container images, provenance and Helm
  chart were published, but the release workflow then refused the x86_64 static
  binaries as "not statically linked" — `file` describes an x86_64 musl build as
  `static-pie linked`, and the check matched the words — so no GitHub Release,
  binary archive, Debian or RPM package, or checksum file was published for it. The
  check now reads the property from the ELF headers: no program interpreter and no
  shared-library dependency. The 0.2.0 image and chart stay published and are never
  rebuilt; 0.2.1 supersedes them.

## [0.2.0] - 2026-09-25

A minor release: Object Lock, coordinated backup and restore, a tamper-evident audit
trail, proof bundles, Debian and RPM packages and a Helm chart, and stricter S3
request handling. Read **Upgrading** first — this release changes the on-disk
format, cannot be rolled back by swapping the binary, and refuses some requests and
some deployments that 0.1.3 accepted.

### Upgrading

- **Upgrade from 0.1.3, and only from 0.1.3.** redb moves from 2.6.3 to 4.x, which
  reads only file format v3. 0.1.3 converts each database to v3 the first time it
  opens it, so a deployment on 0.1.2 or earlier must upgrade to 0.1.3 and start it
  once before upgrading to this release. A database still in v2 is refused at start-up
  with a message naming 0.1.3.
- **Stop, back up, then upgrade.** Stop the server, take a backup with this release's
  `record-store server backup` (0.1.3 has none), verify it, then start this release on
  the same data directory. [Upgrading](docs/deployment/upgrading.md) gives the exact
  commands for containers.
- **There is no downgrade.** The metadata schema moves from version 4 to 6 on the first
  start, and 0.1.3 cannot open the upgraded data: it exits with a panic and leaves the
  directory unchanged. Rolling back means restoring the pre-upgrade backup and running
  0.1.3 on it; anything written after the upgrade is not in that backup.
- **Start-up checks the machine first, and refuses three states 0.1.3 accepted:** a
  data directory writable by every local user (`chmod 0700` it), a
  `temporary_directory` on another filesystem than the data directory (payloads are
  published by rename), and a data directory holding an unfinished restore. Run
  `record-store server doctor` with the new binary before switching; it reports every
  precondition without starting anything.
- **S3 clients that relied on lenient handling are now refused.** Unsigned `x-amz-*`
  headers, write-time Object Lock without the lock permissions, copies of a named
  version without `s3:GetObjectVersion`, a body digest that does not match,
  `x-amz-checksum-crc64nvme`, and CopyObject with server-side encryption, tagging, ACL
  or conditional (`x-amz-copy-source-if-*`) headers. The AWS SDKs sign every header they
  send and use only supported checksums by default; see **Security** and **Changed**
  for each case and what to do.
- **Connections are closed after 30 seconds without a request head** — a client still
  sending its headers, or a kept-alive connection sitting idle. Set
  `server.header_read_timeout_seconds` to change it. Clients and SDKs reconnect as they
  do after any idle close.
- **Metadata memory is bounded, and smaller by default.** 0.1.3 let each metadata
  database cache up to 1 GiB, so memory grew with the database files. The catalog,
  audit trail and event journal now share `storage.metadata_cache_mib` (default 128);
  raise it for catalogs with millions of objects.
- **Scripts:** a configuration that does not load now exits `2` from `check-config`,
  `doctor`, `backup` and `restore` (it was `1`), with a JSON error under `--json`.
  `record-store version` prints the commit on a second line; `record-store --version`
  is unchanged.


### Added

- **Coordinated backup and restore.** `record-store server backup <dir>` copies a
  stopped deployment — every database, the payloads and the system records — under the
  data directory's exclusive lock, so the copy is one point in time. A backup carries a
  manifest with a SHA-256 per file and is marked incomplete until it is finished; it
  never overwrites a completed backup and checks the destination's free space first.
  `verify-backup --level manifest|checksums|full` says exactly what each level proves,
  and `restore` restores only a verified backup into an empty directory. An interrupted
  restore stops the server from starting until it is re-run, and cannot itself be
  backed up. A restore under a different credential master key is refused before
  anything is written, whether or not payloads are encrypted, because the key also
  seals credentials, share links and webhook secrets. Exit codes are stable and
  documented. 0.1.3's `backup-metadata` and `restore-metadata` remain, with a warning
  that they copy metadata only. See [Backup and Restore](docs/operations/backup-and-restore.md).

- **`record-store server doctor`, and the same checks at start-up.** Data and temporary
  directories (existence, permissions, one filesystem), free space, the storage format,
  the credential master key against encrypted payloads, and an unfinished restore are
  checked before anything is opened. `doctor` reports all of them without starting
  anything and exits `7` when one fails; start-up refuses the fatal ones by name.

- **Admission control.** At most `limits.maximum_concurrent_operations` operations run
  at once, and one that has waited `limits.admission_wait_limit_seconds` (default 15)
  for a slot is refused as retryable — `503 SlowDown` on S3, `503 TOO_MANY_OPERATIONS`
  on the management API — instead of queueing without bound under overload.
  `record_store_operations_rejected_total` counts refusals.

- **Guarantees that survive a crash.** A whole-object read verifies the payload's length
  before the first byte and its SHA-256 before the last, so a damaged payload fails the
  read instead of completing as a successful download. A mutating request writes an
  audit intent before the change and its outcome after, and is refused if the intent
  cannot be made durable. The audit log is hash-chained with gapless sequence numbers
  (`record-store audit-export verify-chain`). Storage events are journalled inside the
  transaction that commits the change and handed to the webhook outbox all-or-nothing,
  so a crash no longer drops an event; delivery is at-least-once. Filtered audit
  queries that stop scanning say so (`scan_truncated`) rather than returning an empty
  last page.

- `server.header_read_timeout_seconds` (default 30,
  `RECORD_STORE_HEADER_READ_TIMEOUT_SECONDS`): see **Security**.

- `storage.metadata_cache_mib` (default 128, `RECORD_STORE_STORAGE_METADATA_CACHE_MIB`):
  the page cache shared by the catalog, audit trail and event journal. See **Fixed**.

- **Binaries name the commit they were built from**: `record-store version` (and
  `--json version`), `commit` in `GET /api/v1/system/info`, the start-up log line, and
  `record_store_commit` in a backup manifest. `record-store --version` keeps its
  one-line form for scripts.

- **Release gates decide releases.** `release/gates.toml` defines every check a
  release must pass: the guarantee it protects, its workload and failure
  injection, what it measures against which limit and why, where its evidence is
  kept, and whether it blocks. The gates run on every change (`pr` and
  `integration` stages), nightly and weekly (`scheduled`), and for a release
  candidate, and one evaluator turns their results into a decision. A gate that
  failed, was skipped, never ran, ran an older definition of itself, ran a lighter
  workload, or ran binaries other than the candidate's blocks. Exceptions are
  reviewed, expiring files; nothing waives a gate automatically.

  New real-binary gates start the built server, damage or interrupt it the way a
  crash, a bad disk or an operator mistake would, and check final bytes and state
  rather than status codes: crash recovery under SIGKILL, backup and restore with
  every refusal the recovery guide promises, upgrade from the real 0.1.3 binaries
  and the documented rollback, integrity on read, refusal of unsupported S3
  operations, overload and slow clients, and secret redaction across logs, APIs,
  CLI output, the data directory and backups.

  A release now runs the gates on the tag commit before publishing, runs the
  candidate gates again against the binaries extracted from the published image,
  smoke-tests both `linux/amd64` and `linux/arm64` (non-root, clean SIGTERM exit,
  persistence across a restart), and attaches the decision to the release as
  `record-store-<version>-release-gates.json` and `.md`. See
  [Release Gates](docs/contributing/release-gates.md).


- **Releases ship their provenance as an asset, not only as an API record.**
  The build already produced SLSA provenance for every binary archive, but it
  existed only in GitHub's attestation service. A downloader could verify with
  `gh attestation verify` while online, and had nothing to keep: no file to
  archive next to the bytes, nothing checkable in an air-gapped environment or
  after this repository is gone, and nothing on the release page for a supply
  chain scanner to find.

  The same bundle is now attached to the release as
  `record-store-<version>-provenance.intoto.jsonl`, covering every archive, and
  verified against a downloaded copy with
  `gh attestation verify <archive> --bundle <bundle> --repo <repo>`.

  The release refuses to publish unless that bundle decodes and names every
  archive by digest — a separate check from the service lookup, because "the
  service has provenance" and "the release ships provenance" are different
  claims and only the second one survives being archived.

  **`0.1.3` and earlier have no provenance and never will.** Attestation was
  turned on after `0.1.3` was cut, and generating provenance now for a build
  nobody observed then would be manufacturing evidence.

- **The audit Merkle tree binds its own size, and the root has its own domain.**
  Two changes to the checkpoint and tree layer, made before anything writes a
  checkpoint to disk, because changing a hash preimage after signed checkpoints
  exist costs a format version and a migration.

  A checkpoint now carries `leaf_count`, and it is inside the checkpoint hash
  preimage — fixed-width big-endian, in a defined position — and inside the signed
  bytes of a proof bundle. Path verification takes the leaf count as a required
  argument and **rejects** a path whose length is not the one that leaf index in a
  tree of that size must produce. Odd nodes are promoted rather than duplicated,
  which is the right choice, but it makes path length vary by leaf position: a
  verifier that does not know the leaf count cannot tell a legitimate path from one
  built against a tree of a different size. A checkpoint whose `leaf_count`
  disagrees with the range it claims is reported as a failure — that disagreement is
  what a record dropped from the tree looks like from outside, and every proof for
  the records that remain still folds to the published root.

  The root is now hashed under a third domain prefix (`0x02`), distinct from the
  leaf (`0x00`) and node (`0x01`) prefixes and applied once at the top, including
  for a single-leaf tree. Without it a one-record tree roots at its own leaf, so any
  record hash could be presented as a root that an empty inclusion path verifies
  against. **A tree over zero leaves has no root and a checkpoint covering no
  records is never written**; one is refused at construction rather than left to
  whatever falls out.

  Known-answer vectors for trees of 1, 2, 3, 5, 8 and 9 leaves are committed as data
  files under `crates/record-store-audit/tests/vectors/merkle/`, computed by a
  separate implementation of the written rules rather than printed from the encoder,
  so an independent verifier can reproduce them from the specification alone.

  Documentation: [Audit Chain and Checkpoints](docs/reference/audit-chain.md), which
  specifies the three prefixes and where each applies, the promotion rule, the root
  rule including the single-leaf and zero-leaf cases, the checkpoint preimage field
  order with widths and endianness, and the inclusion-path encoding including the
  direction bit per step.

  The proof bundle format gains `checkpoint.leaf_count` in the JSON and in the
  canonical encoding signatures cover. No format version bump: the history and
  checkpoint sections have never been emitted as anything but `unavailable`, so no
  bundle in existence carries a checkpoint.

- **Auditor-facing audit export.** `record-store audit-export export --from <ts>
  --to <ts> --format json|csv --out <dir>` writes a directory holding the records, a
  manifest, the covering checkpoint roots, and a `SHA256SUMS` over all three. Records
  are paged from the store and streamed to disk on both sides, so the range is never
  held in memory.

  The range is `[from, to)`. Adjacent exports therefore tile: January and February
  together contain every record exactly once, with nothing duplicated at the boundary
  and nothing lost. The underlying audit query treats its upper bound as inclusive,
  so the export filters the boundary itself rather than relying on timestamp
  precision.

  `--format json` is a single streamed JSON array that parses with any JSON reader;
  `--format csv` is RFC 4180 with a pinned column order and metadata in one JSON
  column, so the column set never depends on the data.

  Requesting an export writes an audit record naming who asked, the range, the format,
  and an export id. It is written when the export is **authorized**, not when the
  bytes finish, and an export that cannot be recorded is refused rather than performed
  untracked. An export whose range includes the present will contain the record of
  itself.

- **Retention report.** `record-store audit-export retention-report` reports which
  buckets have Object Lock, which versions are currently held, and when each retention
  expires. It distinguishes `held` from `elapsed` — a lock record outlives the
  retention it describes, and reporting an expired retention as active would overstate
  what is protected. The scan walks the Object Lock table, which holds only locked
  versions, so a deployment with a million objects and ten locks pays for ten. Bounded,
  with truncation reported rather than silent.

- Both are readable with the existing **auditor** management role and available over
  the management API (`GET /api/v1/audit/export`, `/api/v1/audit/export/manifest`,
  `/api/v1/reports/retention`), not only the CLI.

- Documentation: [Audit Export](docs/administration/audit-export.md), including what an
  export does and does not prove. `SHA256SUMS` establishes that the copy reached you
  unaltered; it does not establish that the log was not edited before the copy was
  taken. **`checkpoints.json` is always written and currently reports
  `chain_not_enabled`**, because the tamper-evident audit chain is not built yet — an
  explicit status rather than an omitted file, so an unanchored copy is not mistaken
  for an anchored one.

- `GET /api/v1/system/metrics/history` returns the last hour of counter readings, taken
  by the server every 15 seconds and held in a bounded in-memory ring (240 samples, a
  few tens of kilobytes). Samples are counters rather than rates, the way a scraper
  sees them.

- **Portable proof bundles.** `record-store verify object <bucket> <key>
  [--version-id ID] --proof <out.json>` emits a signed JSON document describing one
  immutable object version: its identity, the SHA-256 recorded at write time, the
  deployment's public verification key, and a bundle format version. It carries no
  capability tokens, no credentials, and not the payload.

  `record-store verify proof <out.json> --object ./file` checks one **offline** —
  no server, no network, no credential. It streams the file past SHA-256 rather
  than loading it, verifies the Ed25519 signature, and prints every check it
  performed alongside every one it could not, so a passing result never implies
  more than it established. It exits non-zero on failure.

  The signing key is derived from `RECORD_STORE_CREDENTIAL_MASTER_KEY` under the
  domain separation string `record-store/proof-signing/v1`, so it is distinct from
  the credential, capability, webhook, and object-encryption keys and survives a
  restore from backup. Without a master key the deployment reports bundles as
  unavailable rather than emitting an unsigned one, which would be mistaken for a
  signed one.

  The format is specified in [`docs/reference/proof-bundle.md`](docs/reference/proof-bundle.md),
  including the canonical byte encoding signatures cover, the Merkle rules, the key
  derivation, and a worked example, so an independent implementation is possible.

  **The audit history, checkpoint, and anchor sections are defined in the format but
  are reported as `unavailable` in this release**, because the tamper-evident audit
  chain they draw on is not built yet. They are an explicit `status` rather than an
  omitted field: a missing section reads as "nothing happened", where this reads as
  "this was not checked". Bundles issued now stay parseable by later verifiers.

  A bundle is not a certificate of authenticity. The signing key derives from the
  deployment's own master key, so it is evidence against alteration in transit and
  against a third-party forgery, not against the deployment's own operator. Without
  the deployment's public key obtained out of band, the verifier reports the
  deployment's identity as **not established** rather than passing that check.

- **Object Lock, with AWS semantics.** `GOVERNANCE` and `COMPLIANCE` retention, legal
  holds, per-bucket default retention, and a governance bypass that needs its own policy
  permission. The S3 surface adds `CreateBucket` with
  `x-amz-bucket-object-lock-enabled: true`, `Put`/`GetObjectLockConfiguration`,
  `Put`/`GetObjectRetention`, `Put`/`GetObjectLegalHold`, the
  `x-amz-object-lock-{mode,retain-until-date,legal-hold}` request headers on `PutObject`
  and `CreateMultipartUpload`, and the matching response headers on `GetObject` and
  `HeadObject`.

  Enforcement runs inside the metadata transaction that would remove the version, so a
  retention placed concurrently cannot be raced. A `COMPLIANCE` retention may only be
  extended, never shortened or removed, by anyone including the root credential. A
  `GOVERNANCE` retention yields only to `x-amz-bypass-governance-retention: true`
  presented by a credential holding the new `s3:BypassGovernanceRetention` permission,
  and every bypass — successful or refused — writes an audit record. A legal hold blocks
  deletion independently of retention in both modes, and has no bypass at all.

  Deleting a *version* under retention returns `403 AccessDenied`; placing a delete
  marker over it stays allowed, because the marker destroys nothing. Overwriting a key
  publishes a new version and never mutates a locked one.

- New policy actions: `s3:GetObjectRetention`, `s3:PutObjectRetention`,
  `s3:GetObjectLegalHold`, `s3:PutObjectLegalHold`, and `s3:BypassGovernanceRetention`.
  Bucket-level Object Lock configuration sits under the existing `s3:ManageBucket`,
  alongside versioning and CORS. Existing stored policies are unaffected.

- An `[object_lock]` configuration section, with
  `RECORD_STORE_OBJECT_LOCK_CLOCK_WATERMARK_INTERVAL_SECONDS` (default 60) and
  `RECORD_STORE_OBJECT_LOCK_CLOCK_BACKWARDS_TOLERANCE_SECONDS` (default 5). Record Store
  persists a monotonic high-water mark of observed wall-clock time and refuses
  retention-*releasing* operations with `503 ServiceUnavailable` while the clock is
  behind it, logging a warning. Reads, ordinary writes, and operations that only add
  protection keep working. The mark is not substituted for the wall clock, because a
  single bogus forward jump would then become a permanent licence to delete early.

  The worker that refreshes the mark races each observation against the shutdown signal
  rather than awaiting it. In a cluster that observation is a consensus proposal, and a
  node mid-join has no leader to accept one, so awaiting it would make graceful shutdown
  wait for a write that might never land. It also skips the immediate first tick a tokio
  interval delivers, which kept a replicated write out of the boot window.

- `record-store bucket object-lock show|set-default|status`, and the management API
  routes behind them. Per-object lock state is read-only on the management plane by
  design: placing or releasing a retention is an S3 action governed by S3 policy, and a
  second door on port 7601 would make `s3:BypassGovernanceRetention` meaningless. The
  auditor role may read lock state; the storage-administrator role may set the bucket
  default.

- Documentation: [Object Lock](docs/administration/object-lock.md) and
  [Object Lock and Trust](docs/security/object-lock.md). The second says plainly what a
  retention date does and does not prove — it is enforced by Record Store, not by the
  filesystem, and it is not evidence against an operator with access to the data
  directory.

- Debian and RPM packages for `amd64` and `arm64`, published with every release.
  They install the server and CLI, a hardened systemd unit, a configuration file
  that upgrades never overwrite, and generate credentials unique to the machine
  on first install. Nothing starts until an operator enables it. The binaries
  inside are statically linked, so the packages declare no libc dependency and
  install on Debian 11 and RHEL 8 onwards.

- Statically linked Linux binary archives (`…-musl.tar.gz`) beside the existing
  glibc ones. The glibc archives come from the container image and need a
  distribution at least as new as Debian 12; these run anywhere.

- A Helm chart, published to `ghcr.io/openelementslabs/charts/record-store` and
  attached to each release for air-gapped installs. It runs one standalone
  server as a StatefulSet on its own volume and the console as a Deployment, and
  keeps the management API `ClusterIP`-only — a rule CI asserts. Setting
  `replicaCount` fails the install, so a request for more servers is never
  silently ignored.

### Changed

- redb moves from 2.6.3 to 4.x, which reads only file format v3. A database still in v2
  — one that 0.1.3 never opened — is refused at start-up with a message naming 0.1.3
  rather than a file format number.

- **CopyObject refuses what PutObject refuses.** Server-side encryption, ACL, tagging,
  website-redirect and unknown `x-amz-object-lock-*` headers on a copy were silently
  ignored, as in 0.1.3; they now return `501 NotImplemented` without writing anything,
  as they already did on a PUT. So do `x-amz-tagging-directive` and every
  `x-amz-copy-source-*` header: a conditional copy whose precondition was ignored could
  overwrite the object it was meant to protect. The Object Lock headers are honoured on
  a copy and applied to the new version.

- **ListMultipartUploads pages the way S3 does.** A truncated page now carries
  `NextKeyMarker` as well as `NextUploadIdMarker`, `key-marker` is honoured (alone it
  resumes after that key's uploads), and a marker outside the requested prefix no
  longer widens the listing past it. A marker upload completed or aborted between
  pages restarts at its key rather than failing the listing. Requests that send only
  `upload-id-marker`, which 0.1.3 resumed from, still work.

- Configuration that does not load is exit `2` from `check-config`, `doctor`, `backup`
  and `restore`, with a JSON error under `--json`; it was an unexpected failure (`1`)
  with no JSON. `record-store version` prints `commit <sha>` on a second line.

- `GET /api/v1/system/metrics/history` also returns the server's clock (`now`), and the
  console uses it to place server readings on the browser's clock. Coming to Metrics
  from Overview now shows the server's history too, and a clock difference between the
  two machines no longer distorts the rates.

- The console tells a server that answers "not ready" (`503`) apart from one it cannot
  reach, and reports an upload refused for quota as failed rather than as "outcome
  unknown". Dropping files onto the object list while a Find is shown no longer
  uploads them: they landed at the bucket root, checked for overwrites against the
  find results instead of the root's listing.

- **The console's metrics charts draw immediately instead of filling in over minutes.**
  Record Store exposes counters, so a rate can only come from comparing two readings.
  The console did all of that comparing itself, which meant it could only show a rate
  it had personally watched happen: nothing on the first paint, one point after the
  second poll, a trend that took minutes to fill, and a page reload that threw the
  whole window away. It now seeds its window from the server's readings, so the waiting
  happens in the background before anyone opens the page.

  The data path was never the problem — that endpoint answers in about five
  milliseconds and does not get slower as the store grows.

  Seeding is a convenience and is treated as one: a server too old to know the path, or
  any unrecognisable response, leaves the screen working exactly as it did before
  rather than failing. The history is in memory only and resets on restart, which the
  endpoint reports through `started_at` rather than hiding.

- The metadata schema moves from version 4 to 6: version 5 adds the Object Lock and
  clock tables, version 6 the storage-event journal. The migration runs once, at the
  first start, in one transaction, and only creates tables: nothing is rewritten, a v4
  bucket decodes with no Object Lock configuration, and a v4 version decodes as
  unlocked. An existing v4 deployment starts, migrates, and keeps serving every object
  unchanged.

- The lifecycle worker skips any version under retention or a legal hold, writes an audit
  record naming the rule and the reason, and continues the scan rather than aborting.
  `LifecycleRunResult` gains a `skipped` count, kept separate from `failures` because
  nothing went wrong. A lifecycle scan never carries a governance bypass.

- Bucket versioning can no longer be suspended while Object Lock is enabled
  (`409 InvalidBucketState`). Suspending it would make the next write replace the null
  version in place, which is the history a retained version is meant to be safe from.

- Object Lock cannot be enabled on an existing bucket. This is deliberate and stricter
  than current AWS: enabling it later would claim protection over versions that were
  written without it.

- `x-amz-object-lock-mode`, `x-amz-object-lock-retain-until-date`, and
  `x-amz-object-lock-legal-hold` are now honoured rather than rejected. Any *other*
  `x-amz-object-lock-*` header is still an unimplemented semantic and still returns
  `NotImplemented`.

- Lock errors reaching the S3 surface through the delete path now return their intended
  status. They previously would have surfaced as `500 InternalError`, telling a client to
  retry something meant never to succeed.

- **Every body digest a client sends is verified.** `Content-MD5` and
  `x-amz-checksum-crc32`, `-crc32c` and `-sha1` were accepted and ignored — as
  in 0.1.3 — so a client that sent one believed a comparison had happened when
  none had. They are now verified on uploads, multipart parts and every XML
  request body, and a mismatch is refused with `400 BadDigest` without storing
  anything; `x-amz-checksum-sha256` is also checked on XML bodies. A verified
  `x-amz-checksum-*` is echoed in the response. **A request carrying
  `x-amz-checksum-crc64nvme` is now refused with `NotImplemented`** instead of
  being stored unverified; configure the client to use CRC32, CRC32C, SHA-1 or
  SHA-256. Two different `x-amz-checksum-*` algorithms on one request are
  refused, as S3 refuses them.

- The release workflow builds, installs and runs the Linux packages before it
  publishes anything, and CI lints the Helm chart, validates every render shape
  against the Kubernetes schemas, and installs it on a throwaway kind cluster.

### Fixed

- **Memory no longer grows with the size of the metadata.** Every redb database was
  opened with redb's default page cache of 1 GiB, filled as pages are read and written,
  and the audit trail and event journal grow with every request — so resident memory
  climbed with the database files until each cache reached a gibibyte, as in 0.1.3.
  Measured on Linux under a steady mixed workload, 0.1.3's behaviour grew about 1.2 KB
  per request and was killed by a 384 MiB container limit after 14 minutes; with the
  cache bounded, the same workload ran for over an hour and a million requests under
  that limit, levelling off near 230 MiB — and near 100 MiB with the allocator setting
  below. The catalog, audit trail and event journal now share
  `storage.metadata_cache_mib`; the other databases keep 16 MiB each. **The container
  image also sets `MALLOC_ARENA_MAX=2`**: glibc otherwise keeps memory in up to eight
  arenas per core, and two held resident memory at half with no change in
  throughput. Set it yourself when running the glibc binary archive directly; the
  static binaries and the packages use musl's allocator. See
  [Capacity Planning](docs/operations/capacity-planning.md#memory).

- **Concurrent small writes no longer queue behind one another's fsync.** Each catalog
  change was its own durable transaction through redb's single writer, so small-write
  throughput stopped at one commit per sync however many clients were writing, as in
  0.1.3. Changes that arrive together are now committed together, in arrival order, and
  each caller is answered only once its change is durable; a refused change is decided
  alone and never fails its neighbours. Measured on Linux with fresh 4 KiB objects, 64
  concurrent writers went from 173 to about 460 PUTs per second, and their p99 latency
  from over 2 s to about 0.5 s; one to four writers are unchanged.

- **The upgrade guide can now be followed from 0.1.3.** It told operators to run
  `record-store server backup` before stopping the server, which a backup refuses;
  used commands that 0.1.3 does not ship; and passed `record-store server
  check-config` to an image whose entrypoint is already `record-store server`, so
  the configuration check always failed. The guide now stops first, backs up and
  verifies with the new image, and explains that 0.1.3 refuses an upgraded data
  directory by exiting with a panic that leaves the directory unchanged.

- **A crash can no longer leave the server unable to start.** A process killed
  between creating and writing a publication record under `tmp/` left an empty
  record, and every later start refused it with `storage publication record
  encoding failed` — as 0.1.3 does. Records are now written under a temporary
  name and renamed into place, and one that cannot be read is recovered by the
  object id in its file name: its payload is only ever moved into place after
  the record is complete, so recovery is exact. If a 0.1.3 deployment is stuck
  this way, upgrading clears it.
- **Paging through storage events no longer skips events.** Each page's cursor
  named the first event it did *not* return, so the next page began after it
  and one event was lost at every page boundary — also in 0.1.3. Webhook
  delivery was never affected.

### Security

- **A client can no longer hold a connection by never finishing its request.** Both
  listeners close a connection whose request headers have not arrived within
  `server.header_read_timeout_seconds` (default 30) — trickled a line at a time, or
  never sent — and a kept-alive connection idle for as long. 0.1.3 kept such a
  connection, a descriptor and a task, for as long as the client liked.
- **Every `x-amz-*` header must now be signed.** A request could carry `x-amz-*`
  headers its signature did not cover, and the server acted on them. That mattered
  most for presigned URLs, whose holder could add terms the signer never approved.
  Such a request is now refused with `403 AccessDenied` (`There were headers present
  in the request which were not signed`), as AWS does. For header authentication this
  includes `x-amz-date` and `x-amz-content-sha256`. `Content-MD5` may still be left
  unsigned.
- **Setting Object Lock at write time needs the Object Lock permissions.**
  `x-amz-object-lock-mode` and `x-amz-object-lock-retain-until-date` on a PUT, copy,
  or multipart initiation now require `s3:PutObjectRetention`, and
  `x-amz-object-lock-legal-hold` requires `s3:PutObjectLegalHold`. Before, `s3:PutObject`
  alone was enough to write a `COMPLIANCE` version nobody could delete. A bucket's
  default retention still needs only `s3:PutObject`.
- **Copying a named version needs `s3:GetObjectVersion`.** A copy source with
  `?versionId=` was checked against `s3:GetObject`, so an account that could read only
  current objects could read any version by copying it.

**Potentially breaking.** A client that sent unsigned `x-amz-*` headers is now
refused. The AWS SDKs sign every such header, so this affects hand-built requests and
presigned URLs whose holder adds headers: sign the URL with them. An account that
set locks at write time with only `s3:PutObject`, or copied named versions with only
`s3:GetObject`, needs the permissions above. See
[Policies](docs/administration/policies.md).

## [0.1.3] - 2026-09-16

A patch release that prepares every database for the next one. It changes no
configuration and no API, and it is worth installing promptly: the release that
follows cannot read a database this one has not opened.

### Changed

- Every redb database is migrated from file format v2 to v3 when it is opened.
  redb 3.0 dropped the ability to read v2, and every release up to 0.1.2 wrote
  it, so a later redb 4 upgrade would otherwise meet a file it cannot open. The
  migration runs once per database on first start, is a no-op afterwards, and
  the redb version shipped here still reads a migrated file — this release
  remains one you can go back to. **Upgrade to this release before any release
  that carries redb 4.**

## [0.1.2] - 2026-09-16

A patch release. The S3 layer accepts the AWS SDK for Java v2's defaults, and a
rustls advisory is closed. No configuration or data changes are required.

### Added

- AWS SDK for Java v2 compatibility tests (Java 21, SDK 2.54.12), run by
  `tests/compatibility/run.sh` and in CI alongside the boto3, JavaScript, and Go
  suites, and a Java client setup page. Java was the only major SDK without
  coverage, and the only one whose defaults the suite could not otherwise exercise.

- Fuzz targets for the parsers that run before a request is authenticated, in the
  new `fuzz/` workspace: the S3 XML request bodies, the `Authorization` header, the
  presigned-URL query, the `Range` header, the ListObjectsV2 query, and bucket-name
  and object-key validation. Each target asserts an invariant rather than only the
  absence of a panic. CI builds and briefly runs all of them.

### Changed

- `tests/rust-audit.sh` now runs `cargo audit --deny warnings` with no exceptions.
  The RUSTSEC-2026-0235 exception is gone, and so is the finding it covered:
  `rust_decimal` 1.43.0 dropped the optional `rkyv` 0.7 backend that had put the
  crate in `Cargo.lock`, and `chacha20` moved off a yanked 0.10.1. `--deny warnings` makes a yanked crate a
  failure rather than a note.
- The documentation toolchain is pinned by hash. `requirements-docs.txt` now records
  an exact version and every artifact SHA-256 for each package, direct and
  transitive, and is installed with `pip install --require-hashes`.

### Fixed

- A PUT authenticated with a SigV4 `Authorization` header was refused when it
  carried `x-amz-content-sha256: UNSIGNED-PAYLOAD`, which is a valid SigV4 value
  and the AWS SDK for Java v2 default. Such requests are now accepted; the
  signature, credentials, and any supplied checksum are still verified, and only
  the body is left uncovered by the signature.
- Unsupported AWS streaming payloads — `aws-chunked` framing and trailing
  checksums — returned a generic `400 InvalidRequest`. They now return
  `501 NotImplemented`, as the documentation promises for unsupported operations,
  with a message naming the encoding and the setting to change. A malformed
  `x-amz-content-sha256` likewise names the header it rejected instead of
  reporting `Invalid Request`.

- A `Range` header naming a last byte past the end of the object returned a range
  reaching past EOF from `parse_range`. Responses were unaffected — the range was
  truncated again before the body or the `Content-Range` header were built — but the
  value was valid only because of that later call. It is now clamped where it is
  parsed, as the `bytes=-N` suffix form already was. Found by the `s3_range_header`
  fuzz target.

### Security

- `rustls` moves from 0.23.43 to 0.23.45, closing RUSTSEC-2026-0285: releases
  before 0.23.45 accept TLS 1.3 handshake messages across encryption level
  boundaries. It reaches Record Store transitively through `reqwest`, so only the
  lockfiles changed.

### Documentation

- Added `SECURITY.md`: which versions receive security fixes, how to report a
  vulnerability privately through GitHub private vulnerability reporting, what a
  report should contain, and what is in and out of scope. The security and
  contributing pages now link to it instead of naming an unspecified contact.

## [0.1.1] - 2026-08-29

First release published as container images. Everything before this was built
from a repository checkout.

### Added

- Object sharing: share links, capability tokens, and unlock tickets, in the new
  `record-store-sharing` crate, with a share viewer and embed links in the console.
- Safe inline object preview for images, text, PDFs, and media, in the management
  API and the console.
- Per-bucket CORS configuration across the domain model and the S3 protocol layer.
- A documentation site built with MkDocs Material, covering getting started,
  concepts, guides, SDKs, administration, deployment, cluster operation, security,
  operations, reference, and troubleshooting, published to GitHub Pages.
- Console screens for metrics, durability, rebalance, service account detail, and
  bucket lifecycle rules; a command palette with entity commands and keyboard
  navigation; audit filtering by source IP and request ID; and a collapsible sidebar.
- A Compose file for Coolify deployments at `deploy/docker/docker-compose.yaml`.
- Container images published to the GitHub Container Registry for `linux/amd64`
  and `linux/arm64`, with SPDX SBOMs per image and architecture, and SHA-256
  checksums covering every release asset. Images are published unsigned; see
  [Verifying a Release](https://openelementslabs.github.io/record-store/deployment/verifying-releases/).

### Changed

- Renamed the product from OES to Record Store throughout: crate and binary names,
  the `RECORD_STORE_` environment variable prefix, Protobuf packages under
  `proto/record-store/`, Dockerfiles, Compose files, the example configuration file
  (now `record-store.example.toml`), documentation, and the compatibility tests.
  Deployments carrying the old environment variable prefix must be updated.
- Reworked object storage onto a streaming local filesystem backend.
- Rebuilt the console's visual language on design tokens, with accessibility and
  focus-visible improvements throughout, and a redesigned login page.
- The console now labels the deployment mode and checks cluster capability before
  offering cluster-only views.

### Fixed

- Cluster membership no longer fails outright when quorum is momentarily
  unavailable; the membership barrier waits instead.
- The console tolerates a browser that refuses `localStorage` access rather than
  failing to render the theme toggle.

### Documentation

- README documents AWS response checksum validation and path-style addressing.
- Added installation, container image, release verification, and maintainer
  release documentation for the published images.

## [0.1.0] - 2026-08-22

First tagged release, distributed as source.

[unreleased]: https://github.com/OpenElementsLabs/record-store/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/OpenElementsLabs/record-store/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/OpenElementsLabs/record-store/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/OpenElementsLabs/record-store/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/OpenElementsLabs/record-store/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/OpenElementsLabs/record-store/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/OpenElementsLabs/record-store/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/OpenElementsLabs/record-store/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/OpenElementsLabs/record-store/releases/tag/v0.1.0
