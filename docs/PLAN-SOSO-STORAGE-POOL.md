# Soso Storage Pool — architecture, roadmap and tracking

Status: experimental in-memory allocator started (2026-12-21); no persistent format or kernel integration.
Scope: shared persistent storage for SosoFS, SosoMFS and a proposed SosoLogFS.
This is a separate workstream from [SosoFS v12 A2](PLAN-SOSOFS-V12-ROG.md).
The name and on-disk format version are provisional; do not imply that
SosoFS v13 or a production storage format has been approved.

## Motivation and current baseline

The current documented live/installed disk layout is GPT with an EFI system
partition, SosoFS and SosoMFS. SosoFS serves ordinary files; /models is
routed to SosoMFS, a read-only model catalogue with a separate atomic import
path (SYS_SOM_*). The existing soso-resize tool grows the root filesystem
by taking free space from the end of the models partition.

Sources to audit: README.md, crates/sosofs, crates/sosomfs,
crates/sosomfs/src/{lib,volume_set,import,layout,fs}.rs, block-dev,
the VFS and boot/storage paths, tools/mkfs-soso and mkfs-sosomfs,
soso-install, soso-resize, soso-update and the migration roadmap.
SosoMFS already exposes VolumeSet, SingleDev, BlockCache and ImportSession.
These are starting points, not proof that its current on-disk layout supports
arbitrary extent relocation or discard.

Goal: let multiple independent filesystem instances draw from and return
space to a common pool, without resizing GPT partitions during normal use.

## Target layering

```mermaid
flowchart TD
    VFS[VFS and service interfaces]
    VFS --> FS[SosoFS: general files]
    VFS --> MFS[SosoMFS: model catalogue]
    VFS --> LOG[SosoLogFS: logs and events]
    FS --> API[Pool volume / extent interface]
    MFS --> API
    LOG --> API
    API --> POOL[Transactional allocator and volume metadata]
    POOL --> DEV[Physical block devices]
```

A pool is not a filesystem. It owns physical extents, volume identities,
allocation accounting and the metadata necessary to recover mappings.
Each filesystem owns its own semantic metadata. The VFS retains mount and
permission boundaries. Initial target: one pool on one GPT data partition,
with EFI remaining outside the pool. Other disks, RAID, encryption,
deduplication and cross-volume sharing are not required for the first release.

### Two-stage approach

1. Compatibility layer: expose sparse logical block devices backed by the
   pool. Preserve existing filesystem formats and stable logical LBAs.
   Explicitly distinguish logical capacity from committed physical usage.
   A fixed logical size may remain necessary for legacy filesystems;
   physical allocations grow on demand. A volume can return space only when
   its filesystem supplies a trustworthy discard/reclaim contract.
2. Native integration: evaluate direct extent allocation interfaces for
   SosoFS, SosoMFS and SosoLogFS to avoid redundant maps and improve
   allocation locality. Native format changes require explicit review,
   migration plans and independent version negotiation.

Do not silently enable thin overcommit for root/OTA. Sparse allocation alone
does not make the legacy filesystem grow or shrink its logical address space.
Compare the compatibility layer against direct extent integration before
freezing a production format.

## Allocation, durability and interfaces

- Versioned pool superblocks, persistent volume table, extent map and free
  space accounting; explicit feature flags and format compatibility.
- Aligned extent allocation with size/alignment hints, contiguous preference
  and a bounded fragmentation strategy. No requirement for a single
  contiguous physical range per logical volume.
- Stable volume IDs and logical block addresses; define read/write/flush,
  allocate, discard, query usage, reserve/release and error semantics.
  Validate all ranges and arithmetic. Never permit access to another
  volume's extents through a volume-local address.
- Zero-on-first-read for unmapped blocks; prevent stale data exposure on
  reallocation. Define ordering between zeroing, data persistence and
  publishing new mappings.
- Atomic pool metadata publication with checksums and durable commit
  boundaries. Specify ordering with filesystem transactions and flushes.
  Recover the old or new consistent state after each interrupted operation;
  no double allocation, leaked reachable blocks or lost acknowledged writes.
- Reserved metadata/recovery headroom, per-volume hard limits, optional
  guarantees and admission control. Distinguish reservations from consumed
  extents; report both. ENOSPC must be explicit and must not corrupt another
  volume. Retention runs outside critical allocator locks.
- SMP: document locking and I/O lifetime rules, concurrent allocation,
  discard versus outstanding I/O, lock ordering and bounded memory use.
  No discard before a durable filesystem update and all relevant references
  and in-flight I/O are gone. Device TRIM is optional and separate from
  logical reclamation.
- Observability: physical versus logical usage, reserved/free/reclaimable
  extents, high-water marks, fragmentation, latency and allocation failures.
  Provide read-only inspection/checking before repair tooling.

## Filesystem-specific design

### SosoFS

Preserve v11/v12 compatibility, CoW and checksum semantics, permissions,
hard/symbolic links and existing application behavior. Audit allocator,
geometry assumptions, flush ordering and free-space reporting. Integrate
discard only for blocks no longer reachable from any committed root,
including retained recovery state. Initial volume must be usable without
changing the SosoFS disk format; evaluate direct extent ownership later.
OTA must reserve staging and rollback capacity before publishing any change.

### SosoMFS

Keep /models and catalogue/import semantics. Audit VolumeSet and model
extent/layout assumptions, model shard alignment, cache and any physical
address assumptions in read or GPU paths. Prefer large aligned extents and
coalesced I/O; allow fragmentation where necessary without breaking stable
logical addresses. Measure model load/stream throughput and memory.
Catalogue publication must remain atomic; a failed import must reclaim
unpublished storage safely. Model deletion/replacement must defer reclamation
until readers are finished. A read-only VFS mount does not mean the underlying
catalogue and import path never write.

### SosoLogFS (new, provisional)

A log store with an optional filesystem-compatible /var/log facade:
append records into bounded segments, rotate/seal, checksum records and
segments, index by time and optionally service/source, compress sealed
segments when beneficial. Define crash recovery for partial records and
durable acknowledgements; define ordering under concurrent producers and
clock changes. Support retention by age and byte budget; drop only eligible
sealed segments, never active or pinned audit segments. Explicit policies
for backpressure, loss counters, protected logs and low-space operation.
Deletion returns complete safe-to-reclaim extents to the pool. Provide
sequential reads, tail and time-range queries; specify POSIX compatibility
rather than promising arbitrary mutation. Start uncompressed with a simple
index and benchmark before introducing compression or per-CPU buffering.

## Roadmap / checklist

A gate is complete only with evidence recorded below. A design decision is
not an implementation or a passing test.

### P0 — audit and architecture decision
- [ ] P0.1 Inventory current block device traits, SosoFS allocation/CoW,
  SosoMFS VolumeSet/import/layout, GPT/installer/resize, boot and OTA.
  Record relevant file paths and commit SHA.
- [ ] P0.2 Identify logical/physical addressing, alignment, discard and
  ordering constraints and existing format compatibility boundaries.
- [ ] P0.3 Compare thin virtual block devices vs native extent APIs,
  including amplification, memory, fragmentation, reclaim, boot and
  migration; document chosen first prototype and non-goals.
- [ ] P0.4 Specify pool format and recovery state machine, admission control,
  volume identities and accounting invariants; review before implementation.

### P1 — host-only pool prototype
- [ ] P1.1 New no_std-capable pool crate/interface; host test block device;
  define errors and alignment/range checks.
- [ ] P1.2 Persistent volume registry, sparse extent mapping and free map.
- [ ] P1.3 Durable transaction protocol, mount/recovery, consistency checker.
- [ ] P1.4 Reservations, per-volume quotas, ENOSPC and discard.
- [ ] P1.5 Model-based allocator tests, randomized operations, injected
  short I/O and power cuts at every durable boundary; concurrent stress.

### P2 — virtual devices and existing filesystems
- [ ] P2.1 Integrate pool-backed block device into kernel behind an
  explicit experimental option; keep legacy GPT paths working.
- [ ] P2.2 Mount existing SosoFS formats; safe reclamation and logical
  capacity handling; validate CoW recovery, metadata and user workloads.
- [ ] P2.3 Mount SosoMFS; atomic model import/deletion, alignment, concurrent
  readers, cache invalidation and reclamation.
- [ ] P2.4 QEMU with both volumes competing for a common pool; demonstrate
  allocation/release/reuse without partition resizing and isolation under
  ENOSPC; compare throughput and RAM to legacy GPT.

### P3 — SosoLogFS
- [ ] P3.1 Format/API and retention policies; record/segment CRC and rotation.
- [ ] P3.2 Append/read/index/recovery; durable ack and concurrent producers.
- [ ] P3.3 Integrate /var/log facade and logging services; explicit limits
  and fallback behavior; no unbounded memory buffers.
- [ ] P3.4 Segment eviction and pool reclaim; test retention, pinned logs,
  pressure, partial writes and reboot. Add compression only if measured.

### P4 — integration, boot and migration
- [ ] P4.1 Offline mkpool/inspect/check and experimental installer layout;
  boot discovery by explicit IDs and independent EFI recovery path.
- [ ] P4.2 Migration on disposable images from existing separate GPT
  filesystems, full verified backup/restore and failure recovery. Prefer
  copy-based migration first; no in-place repartitioning by default.
- [ ] P4.3 Integrate with stable v12 OTA contract; prove reservation,
  root/kernel trial boot, confirmation and rollback under pool pressure.
  Blocked on a stable A2 over a plain v12 root. Nothing to change in
  soso-update before that: no installed system boots from the pool. Then:
  - [ ] P4.3a Space. soso-update checks SYS_FSINFO, which only knows the free
    blocks of SosoFS. Report what the volume can really obtain (the smaller
    of filesystem free and pool space available to it) and hold a pool
    reservation for staging, backups and rollback before the first write.
    Models and logs must not consume it; release it when the operation closes.
  - [ ] P4.3b Root identity. The kernel finds the root as the second GPT
    partition and fences A2 root writes to that LBA window. Locate it by pool
    and volume ID instead, and replace the window with a lease that also
    covers relocated extents and pool metadata but no other volume.
  - [ ] P4.3c Compatibility. The release `compat` record declares `fs` only.
    Add the supported pool format and reject an update when the new kernel or
    the retained one cannot read the pool in use. Never change the pool
    format while a rollback may still need the previous kernel.
  - [ ] P4.3d Reclaim. When a superseded operation leaves the A2 history,
    discard its blocks so the pool gets them back, only after the filesystem
    commit is durable and never for anything the current EFI decision names.
  - The ESP, the decision records and the kernel slots stay outside the pool,
    so the shim should need little or no change. Confirm it in P4.1.
- [ ] P4.4 QEMU end-to-end including legacy boot, pool boot, three
  filesystems, reboot, upgrade, rollback and power-loss recovery.
- [ ] P4.5 Evaluate native extent API, snapshots/clones and shared block
  references as optional subsequent design; no cross-volume sharing until
  durable ownership/reference accounting is proven.

### P5 — stabilization and release decision
- [ ] P5.1 Host tests, full CI matrix, deterministic crash tests and QEMU
  passed on the exact candidate SHA; no relaxed gates.
- [ ] P5.2 Benchmark against baseline (random/sequential I/O, model
  throughput, append p95/p99, recovery, write amplification, fragmentation,
  CPU/RAM); record workloads and hardware, then set regression thresholds.
- [ ] P5.3 Validate on disposable NVMe with full backup and recovery.
- [ ] P5.4 Review format stability, migration and compatibility, docs,
  support tooling and release policy before any production enablement.

## Acceptance examples

- Two existing volumes grow into a common pool; deleting/reclaiming a
  model or eligible log segment makes its extents reusable by SosoFS.
  Verify physical allocation counters and data integrity, not just df.
- Reads of unmapped or newly assigned space return zero and never another
  volume's old data; malformed metadata and out-of-range I/O fail closed.
- Randomized mixed operations and interrupted commits preserve extent
  ownership, mapping consistency and recovery; verify after every remount.
- Filling logs/models cannot consume reserved root/OTA/recovery headroom.
  Existing data remains readable; writes return defined errors.
- SosoMFS model load/stream behavior and atomic import are preserved,
  including failed imports and concurrent reads during replacement.
- Log acknowledgement durability, tail ordering, retention, pinned segments
  and loss accounting remain correct during pressure and crash recovery.
- Legacy GPT install and v11/v12 tests remain green; no production OTA,
  disk migration or ROG deployment is enabled by this workstream.

## Initial code audit (2026-12-21)

Baseline PR head: f99cec079054dc3aabcd25ba670dec450026be4f.
Partial P0.1 findings, not a closed architecture gate:

- `crates/block-dev/src/lib.rs`: 4 KiB blocks, mutable block device
  methods, flush, cache invalidation and grouped reads. BlockError has
  Io/OutOfRange only; there is no discard or ENOSPC variant. Keep the
  existing trait unchanged until error and reclamation semantics are reviewed.
- `crates/sosofs/src/{lib,fs,write}.rs`: CoW, dual superblocks, internal
  free bitmap and allocation runs; mount checks logical geometry against
  device size, grow is explicit. Audit all retained roots and bitmap
  publication before issuing any discard.
- `crates/sosomfs/src/{volume_set,layout,import}.rs`: SingleDev tracks
  logical capacity, supports batched reads; model layout contains LBAs,
  8 MiB segments, 4 KiB / 64 KiB / 2 MiB alignment classes. Import uses
  next_free_lba and dual-superblock publication. No safe arbitrary
  hole reuse is assumed; audit all catalogue references and readers.
- `crates/soso-log-core/src/lib.rs`: existing native log ring, flow,
  rotation, sectors and text logic, with /var/log currently on SosoFS.
  Reuse these policies and test fixtures rather than duplicate logging.
- Remaining audit: concrete NVMe/virtio and partition adapters, kernel
  VFS and mount paths, install/resize, boot/OTA integration and cache/DMA
  lifetime behavior. Review complete source and call sites before P0 closes.

### Prototype A: volatile allocator

`crates/soso-storage-pool` is a dependency-free no_std prototype.
A BTreeMap of free physical runs and per-volume logical extent maps support
first-fit aligned allocation, whole-extent release/coalescing, translation,
logical bounds and accounting. The physical data range is supplied by the
caller; the crate does not expose a block device or write data. Mutation
requires exclusive access. Logical capacities may exceed physical space;
the prototype remains volatile and must not be used for root or OTA.
This is a reversible experiment, not a chosen on-disk format.

Tests authored: inter-volume reuse, alignment and coalescing, invalid
operations leaving accounting intact, deterministic mixed-operation ownership
and accounting checks. Run `cargo test --locked -p soso-storage-pool`,
`cargo check --locked -p soso-storage-pool`, and
`cargo fmt -p soso-storage-pool -- --check`. No local Rust toolchain is
available in the authoring environment; these commands have not been run.
No P0/P1 acceptance checkbox is marked complete.

The original tests remain unexecuted. See the follow-up prototype below.

### Prototype B: capacity guarantees and recoverable metadata model (2026-12-22)

- Per-volume physical hard limit and minimum guarantee, independent of
  logical address capacity. Default limit is logical capacity; default
  guarantee is zero. For each volume, outstanding guarantee is
  max(guarantee - used, 0). Global shared free equals physical free minus
  the sum of outstanding guarantees. An allocation can consume shared
  free and its own outstanding guarantee, never another volume's.
- Reject policy changes that violate capacity, current usage, or admission
  accounting. Reject requests beyond quota, physical space, or protected
  reservations with distinct errors. A release reinstates an unmet
  guarantee automatically. The policy guarantees block counts, not
  contiguous/aligned runs; large model reads may require multiple extents.
  Metadata/recovery regions must be excluded from this data allocator.
- Snapshot exports geometry, volume IDs, logical capacity, policy and
  extent mappings. Restore requires trusted geometry independent of the
  image, rebuilds free runs and accounting from ownership, and checks
  duplicate volumes, logical/physical overlap, invalid ranges, quotas and
  impossible guarantees. It applies policies after restoring usage.
  This is an in-memory representation, not a byte codec or durable commit.
- Added 3 policy tests and 2 snapshot tests (9 tests total), including
  model/log pressure against a root guarantee, atomic policy rejection,
  fragmentation, exact mapping roundtrip and malformed metadata rejection.
  Rust toolchain remains unavailable in this environment; none executed.

### Proposed bounded persistent metadata experiment (P0.4, not frozen)

Start with a fixed, bounded pair of independent metadata slots outside the
data allocator; each slot contains a versioned header, generation,
trusted-geometry binding, payload length and checksum covering the header
and payload. Encode authoritative mappings and volume policy in canonical
little-endian form. Check lengths, counts, arithmetic and maximum memory
before allocating; reject unknown mandatory features and duplicate or
overlapping records. Use a fixed test geometry first, not a production
format or an unbounded full-map rewrite strategy.

Proposed durable publication:
1. Mount selects a fully validated committed slot; a checksum is for
   accidental corruption, not authenticity. A same-generation conflicting
   image or ambiguous I/O failure must not silently select arbitrary data.
2. Stage a new metadata image without changing the active slot. Before a
   mapping becomes visible, initialize all newly exposed blocks, persist
   data, then flush; holes read zero. A failed operation must not return
   acknowledged success. No in-place update of live metadata.
3. Persist payload in the inactive slot and flush; publish its commit
   header with generation and checksum, then flush. Do not reuse a slot's
   prior header as a commit marker. Generation overflow is an error.
4. Retain ownership of blocks needed by every eligible recovery image.
   A release is not physically reusable while an old committed mapping
   can be selected on mount or any reader/I/O can still access it. Model
   pending-free quarantine separately from the free map; validate the
   transition that retires a recovery root before releasing its blocks.
   Never fall back to a generation whose data was reclaimed.
5. On uncertain commit outcome, stop mutation and remount/reconcile.
   Test each flush and write boundary with torn, dropped and reordered
   writes and verify both mapping and payload integrity, not just CRC.
   Do not rely on an atomic 4 KiB physical write.

Open: exact slot geometry and commit protocol, device flush guarantees,
fallback/retirement protocol, bounded scalable metadata structure,
transactional coupling with the filesystem roots, and deferred frees.
The bounded image codec is now implemented experimentally (below).
A host-only metadata transaction model is now implemented below. No real
device integration until recovery and data ordering are proven.

### Prototype C: bounded metadata image codec (2026-12-22)

`crates/soso-storage-pool/src/image.rs` implements a little-endian image
with magic SOSPIMG1, version 1, required-feature bits (currently zero),
nonzero generation, trusted data geometry, volume count and total byte
length. Volume records carry ID, capacity, quota, guarantee and extent
count; each extent carries logical start, physical start and block count.
CRC32C covers the complete image except its four-byte checksum footer.

Limits: 1 MiB image, 1024 volumes and 32768 extents; encoder rejects
oversize maps and decoder validates byte and record counts before
allocation. Canonical increasing IDs and logical extent order are
required. Decoder checks checksum, version, unknown feature bits, geometry,
length, range and ownership via the allocator restore path; no trailing
bytes are permitted. These limits are prototype limits, not promised
production capacity. Allocation failure/OOM handling, scalable metadata,
dual-slot durability and quarantine of retired extents remain open.

Four codec tests authored: CRC32C reference vector, canonical roundtrip,
truncation/corruption/geometry/size rejection and valid-CRC malformed
records. Total crate tests authored: 13; none executed. The image is NOT
a commit marker. Next: host fake-device two-slot publication and recovery,
with retained-root/pending-free design and failure injection. P0 audit
and all acceptance checkboxes remain open.

### Prototype D: two-slot metadata transaction model (2026-12-22)

`crates/soso-storage-pool/src/commit.rs` adds a host-model SlotIo contract
with two independent payload regions and independent 32-byte commit markers.
This is not a physical BlockDevice adapter. Each marker binds its slot,
generation, image length and image-body CRC32C, with its own CRC32C.
The marker checksum is not computed over the already checksummed full image
(which would have a constant CRC residue).

- Initialize explicitly only with two blank markers and no allocated data.
  Recovery never formats automatically. Validate both slots, choose the
  newest valid generation, reject equal or nonadjacent generations and
  incompatible ownership. A blank/torn marker is unpublished; a valid
  marker with bad payload or a read error fails closed.
- Prepare checks expected generation, geometry, bounded serialization and
  compatibility with the current active mappings. Only an identical extent
  owned by the same volume may overlap a retained physical extent; no
  partial remap or same-transaction transfer is allowed. Check generation
  overflow before touching slots.
- Durably clear the inactive marker before staging. The Prepared token
  exclusively borrows SlotIo, so it cannot publish twice; dropping the
  token leaves the current generation intact. Publish writes payload,
  flushes, writes marker and flushes before acknowledging.
- Deferred reuse model: release in generation N+1, then retire N before
  a later generation can repurpose its blocks. A candidate may represent
  future reuse on paper, but no real data write is permitted by this
  prototype. Free counters in an allocator snapshot do not account for
  blocks retained by another recoverable generation. A future I/O adapter
  must expose allocatable vs quarantined space, account for guarantees
  during retirement, drain readers/DMA and initialize/persist new data
  before publishing. Retained mappings do not provide data snapshot
  isolation for in-place filesystem writes.
- On I/O failure, caller must discard the session and reopen/reconcile;
  poisoning is a contract, not yet enforced by a device wrapper. The
  model assumes successful flush makes all preceding writes durable and
  independent slot regions are not overwritten together. Hardware faults,
  reordered/dropped writes violating flush, and actual data ordering remain
  outside the validation completed here.

Six new tests authored: 12 crash outcomes across six publication steps
(torn write prefixes or failed flush with/without persistence), reject
premature cross-volume reuse, release/retire/reuse, fallback after reuse,
generation overflow/nonadjacent images, and stale/conflicting/corrupt/read
error rejection. Total authored tests: 19; no Rust compiler or Cargo found
in the current environment. No claim of passing tests or durable device
behavior. No checklist gate is closed.

Next: enforce retirement/quarantine in an I/O-capable session, add
data-block initialization and flush ordering on a fault-injected fake
block device (including actual data integrity checks), and finish P0 audit.
Run the focused Rust checks before relying on this code. Keep the two-slot
format experimental until the recovery and scalability gates are reviewed.

### Prototype E: exclusive data session and quarantine (2026-12-23)

`commit.rs` now has a host-model DataIo interface (synchronous 4 KiB
blocks) and DataSession that owns the device, active allocator and generation.
There is no production BlockDevice adapter and no public mutable allocator
or device handle. The backing implementation must provide exclusive access,
disjoint metadata/data regions, and a flush covering both.

- On open, reconstruct the quarantined block count from the previous
  recoverable image, after validating transition compatibility. Report
  logical free, quarantined, immediately free, outstanding reservations
  and conservative immediately shared capacity separately. Logical free
  may be larger than immediately allocatable space; fulfilling a guarantee
  can require retiring the older image. Guarantees remain counts, not
  promises of immediate contiguous allocation.
- Validate a complete candidate, expected generation, ownership, image
  bounds and optional data-write list before mutating anything. Writes to
  existing mapped blocks, holes and duplicate new blocks are rejected.
  Only exact retained extents are supported; no in-place updates or partial
  remaps. The candidate may plan to use space released by older generation
  retirement, but cannot repurpose an extent in the active generation.
- Clear and flush the older marker first, then initialize every newly
  mapped data block with zero or the supplied full-block content. Flush
  all data before publishing metadata with the existing A/B protocol.
  Reads of holes return zero; failed reads clear the caller buffer.
  No stale bytes are made visible by a newly published mapping.
- Once mutation starts, a failed I/O permanently poisons the session.
  Its public read, snapshot, space, generation and apply operations
  reject further use; a failed data read also poisons it. Reopening must
  be from a device recovered/reset by its owner, not unresolved volatile
  state. The prototype does not implement a production reset or DMA drain.

Three new tests extend MemSlots with volatile/durable data blocks and
nonzero unwritten media: holes and invalid writes, quarantine accounting
after remount and zeroed reuse, and 18 injected interruption outcomes
(nine data/metadata write and flush boundaries, with/without persistence).
The last test checks actual data patterns for both new and unaffected
volumes, old data when its generation remains eligible, and poisoning.
Total authored tests: 22. No Rust compiler/Cargo available locally; no
tests have been executed and no acceptance gate is closed.

Limitations: candidate maps are full in-memory copies, writes are
synchronous whole-block initialization only, and writes to existing
logical blocks are not supported. No scalable I/O batching, OOM handling,
hardware validation, reader/DMA lifetime management, production
device geometry, or filesystem transaction coupling yet. Reservation
accounting is conservative while retired blocks remain quarantined.
Do not mount an actual SosoFS/SosoMFS volume on this prototype.

Next: compile/test the crate; review crash/fallback assumptions, including
torn marker detection vs genuine media corruption; implement bounded
physical-device slot layout and test adapter with real block geometry,
then design existing-block writes and safe discard before integrating
legacy filesystems. Finish the P0 storage/boot audit.

### Prototype F: block-addressed image adapter (2026-12-23)

Branch synchronized with main at 65282d672663163f04e95bd56d28ffbff24aa84d
(main 963a629404f577e9efbccd8955a7fcac809caee8). Existing pool commits
were preserved by PR #253. The common block-dev trait is unchanged.

`crates/soso-storage-pool/src/device.rs` adds an experimental adapter
over block_dev::BlockDevice with checked geometry and independent slots:
each contains a dedicated 4 KiB marker block and up to 256 payload
blocks (1 MiB); two slots occupy 514 blocks. The data region follows.
The bounded region may start at a nonzero LBA and must fit the supplied
device with at least one data block. Metadata and data I/O cannot access
the surrounding region. Data mappings use absolute device LBAs.
Multi-block metadata payloads are read/written in order, and the final
partial block is zero-padded. The adapter invalidates underlying cache
entries on access and delegates durable flush to the device.

Explicit initialization checks that allocator geometry matches the data
region and uses the existing blank-marker/empty-allocation rule. Opening
a session supplies the same independently validated geometry. A blank
marker pair does NOT establish that an actual disk is safe to format.
No discovery, production mkfs, partition changes, kernel mounts or real
hardware I/O are added. The prototype is for disposable images only.
A real device must guarantee exclusive ownership, disjoint slots and
durable flush, and the current cache invalidation/flush behavior still
requires audit on actual NVMe/virtio implementations.

Four new tests written: checked geometry and boundary rejection; full
1 MiB payload spanning blocks without touching the other slot and partial
block padding; image remount, release/quarantine/reuse and guard blocks;
and block-addressed volatile/durable image with 18 fault outcomes across
nine write/flush boundaries, checking payload contents, holes, poisoning
and guard blocks. This is separate from the earlier abstract SlotIo
simulator. Total authored tests: 26. None executed; rustc and cargo are
not available on PATH in the current environment. No claim of passing
compilation or crash validation. Workspace lock entry updated to include
the local block-dev dependency.

Next: compile/test and fix findings; add multi-block payload interruption
tests and review marker corruption/fallback assumptions, then implement
existing-block writes and safe range discard semantics before a virtual
BlockDevice view. Complete P0 audit of real device, boot, VFS and OTA
call sites before integrating SosoFS or SosoMFS. No acceptance gate
is closed.

### Prototype G: range discard, block CoW and virtual volume view (2026-12-23)

The in-memory allocator supports release_range, including partial extents
and holes. Retained fragments preserve their existing physical mapping.
All range validation occurs before mutation; released free runs coalesce.

Adjacent recoverable images may now share a subrange of one earlier
extent, provided its owner and logical-to-physical translation are
unchanged. Merging across earlier extent boundaries remains deliberately
unsupported. New data initialization skips retained fragments; quarantine
counts removed blocks rather than comparing extent identities. An active
generation's physical blocks cannot be repurposed in the same commit.

DataSession::write replaces a mapped logical block by CoW, choosing from
the active free map before removing the old mapping; at least one shared
spare block is required even if the volume is at its quota. A hole uses
normal quota/reservation admission. The old block is quarantined until
a subsequent durable retirement. This means overwrites may fail under
pool pressure even though logical usage would not increase. The policy
is intentionally conservative and needs a dedicated CoW reserve design.
DataSession::discard publishes a partial release, or returns zero without
publishing if the requested range is already a hole. Actual filesystem
discard callers must first establish durability of their own deletion
and drain references; there is still no kernel integration.

DataSession::volume returns an exclusive borrowed VolumeDevice implementing
the existing block_dev::BlockDevice trait. It exposes only that volume's
logical capacity and mapping. Reads are bounded; grouped reads reject
malformed ranges and clear output on failure. Each successful write is a
complete synchronous CoW transaction, so flush only checks session health.
No concurrent mounts or batched transactions, and no filesystem-level
atomicity implied. The existing BlockError has only Io and OutOfRange;
quota, physical ENOSPC and reservation failures are mapped to Io in the
compatibility view. The native session API retains distinct errors.
This view is for disposable host tests, not production mounts.

Five new tests authored: range splitting/holes/coalescing, CoW at quota
and neighbor preservation, 16 interrupted CoW write outcomes, 16
interrupted multi-block metadata publication outcomes, and virtual volume
isolation/bounds. Total authored tests: 31; 80 fault outcomes specified
across the prototype tests. None executed; rustc and cargo are absent
from PATH in the current authoring container. No acceptance gate is closed.

Next: compile/test and address failures; prototype host-only SosoFS and
SosoMFS integration with independent logical geometry and volume-specific
workloads. Audit filesystem flush/CoW ordering and durable discard
semantics, model import/deletion readers, and kernel cache/DMA lifetimes.
Before production use, resolve fallback behavior under genuine media
corruption, bounded scalable metadata, CoW headroom, error translation,
batching, concurrent handles and all remaining P0 audit items.

### Prototype H: host filesystem compatibility (2026-12-23)

Added host-only dev-dependencies on sosofs, sosomfs and sosomodel and
updated the lockfile. No kernel, installer or filesystem production code
changed. The integration suite is in
`crates/soso-storage-pool/tests/filesystems.rs`.

- Legacy SosoFS v11 and SosoMFS builders target the same pool through
  exclusive borrowed VolumeDevice handles. Logical capacities 256 and
  512 blocks share a 160-block physical data area (plus 514 metadata
  blocks). The test exercises root file creation and commit, strict
  SosoMFS mount, CRC-checked reads across logical block boundaries,
  successful import of a second synthetic model, and successive remounts.
  Root mutations must not alter model mappings. Fixtures contain synthetic
  packed shards, not runnable LLMs.
- Native SosoFS v12 builder and read-only integrity checker on a pool
  volume, including remount and isolation of the empty model volume.
  This does not yet test v12 mounted writable operations.
- A disposable scratch volume fills the shared headroom, verifies that
  allocation cannot consume the root guarantee, releases the scratch
  mappings and exercises root access and file creation after pressure.
  This is a raw test volume, not a mounted log/model filesystem; no live
  filesystem discard authorization is implied. The raw root allocation
  used to exercise the reservation is at unused high logical LBAs.

Important audit finding: SosoMFS fs::write_image currently writes the
catalog at its existing logical address, then both superblocks and flushes.
ImportSession::commit uses that path. The current pool publishes each
individual block write independently; it does not make the entire
multi-block catalog publication atomic. The successful-import test is
not proof of crash-safe model import. A future host transaction/batching
interface must preserve old data and old mappings until the complete
catalog and superblocks are ready, with explicit flush and failure
semantics, or SosoMFS must adopt its own durable publication protocol.
SosoFS commit also needs upper/lower-layer ordering and fault tests,
especially for v12. The current physical allocations are retained even
when a filesystem marks blocks free internally: safe reclaim requires a
filesystem-specific ownership/lifetime contract. No simultaneous mounts,
DMA, or production storage deployment is supported.

Three integration tests authored; total 34 tests (31 unit plus 3
integration), 80 previously specified fault outcomes. No Rust or Cargo
available on PATH in the authoring container; none executed. Run
`cargo test --locked -p soso-storage-pool` and
`cargo check --locked -p soso-storage-pool --lib` before advancing
acceptance. No gates closed. Next: host validation, buffered atomic
multi-block publication, fault injection at filesystem transaction
boundaries, safe filesystem reclaim, and remaining P0 audit.

### Prototype I: bounded flush-atomic block batches (2026-12-23)

DataSession::buffered_volume adds a separate, exclusive BlockDevice
view. It buffers up to a caller-selected limit of 256 distinct blocks
(1 MiB payload plus map overhead), provides read-your-writes, replaces
repeated staged writes, and commits all dirty mappings/data in one pool
generation on flush. Empty flush is a no-op on a healthy session; Drop
never publishes staged data. A rejected write or failed flush fences
the view so that a caller cannot publish a successful prefix by ignoring
an error. A durable I/O failure also poisons the underlying session.
The original synchronous VolumeDevice remains available.

Batch admission first allocates holes with normal quota/guarantee checks,
then chooses all replacement destinations from the remaining active-free
runs before releasing any active mapping. The batch requires enough
shared CoW headroom for every replacement; it cannot consume other
volumes' guarantees or reassign a block reachable by the active image.
Data initialization and A/B publication use DataSession::apply.
Only one volume and one flush boundary are covered, not arbitrary
transactions spanning multiple filesystem flushes. Buffer allocation
failure/OOM handling, scalable maps and streaming large imports remain
open. No silent splitting of a batch on memory pressure.

Three unit tests added: read-your-writes/one generation/drop abort;
batch limit and quota admission failure without prefix publication;
20 simulated interruption outcomes on a three-block batch with two
replacements and one new mapping. One host integration test adds a
successful buffered SosoMFS import and enumerates every actual physical
write/flush boundary of that fixture, with two persistence outcomes
per boundary. It checks catalog visibility, checked shard reads for
both models when published, and unchanged SosoFS content after remount.
The count of integration fault cases is derived from a successful
baseline at runtime, not yet measured. This import path uses no flush
until write_image publishes the catalog and both superblocks; the
specific small import therefore fits one buffered transaction.
Ordinary large model imports must not use this bounded RAM approach
unchanged. A future streaming transaction can stage unreachable model
data durably and publish only the final mappings/catalog in one commit.

Total authored tests: 38 (34 unit, 4 integration). 100 explicitly
enumerated fault outcomes, plus the dynamically enumerated import
cases. No Rust toolchain on PATH in the authoring container; none
executed. No acceptance gate closed. Run the focused cargo checks
and test suite; then validate SosoFS flush boundaries, aborted imports,
streaming/atomic catalog publication and safe filesystem reclaim before
production integration. P0 audit and SosoLogFS remain pending.

### Prototype J: streaming unpublished data (2026-12-23)

DataSession::streaming_volume supplies an exclusive BlockDevice view
that writes full blocks directly to unpublished storage, without a RAM
payload buffer. It retains a candidate allocator and the active map.
Each first write retires the inactive marker durably before any data
reuse; destinations must be free in BOTH the active and candidate maps.
Replacement destinations cannot consume outstanding guarantees; new
logical blocks must pass quota/reservation admission. The candidate may
contain newly released active blocks, but these are not available as
destinations. Repeated staged writes use their unpublished destination.
Sequential contiguous mappings are coalesced only with other staged
mappings, never across retained active extent boundaries. The codec's
extent limit is checked while staging, and complete image bounds and
transition validation are checked before publication.

Read-your-writes uses the candidate map; flush persists all staged data
before publishing one new generation. No payload is reinitialized or
rewritten during publication: every candidate new block was supplied
through a successful full-block write. Empty flush does not publish.
Explicit abort drains pending writes without publishing the candidate.
A failed write fences the view; an uncertain I/O error poisons the
session. Dropping a started unflushed view also poisons the session
and requires reopening a recovered device. No commit in Drop.
A cancelled transaction may have retired the older fallback image;
the active generation remains unchanged. Stale bytes in unpublished
free blocks are never readable through committed mappings.

Added four unit tests: sequential staging of 288 blocks in one extent,
read-your-writes/repeated writes, abort/drop fencing, active-block and
reservation protection, and 20 interruption outcomes (ten boundaries,
two persistence choices). Added one host integration test building a
SosoMFS image from a synthetic shard larger than the RAM batch limit,
remounting and checking shard data, then importing a second small model
through the streaming view. No changes to SosoMFS source or production
mount paths. Existing builder reads source files by segment; existing
ImportSession::put_file still accepts a whole input slice, so the new
view alone does NOT make the entire runtime import path memory-bounded.

Total authored tests: 43 (38 unit, 5 integration), 120 explicitly
enumerated fault outcomes plus the dynamically enumerated buffered
import cases. No Rust/Cargo on PATH in the authoring environment;
no tests executed and no acceptance gate closed. The prototype
still rewrites bounded metadata (1 MiB / 32768 extents) and holds
maps in memory; per-block lookup/accounting, fragmentation, true
streaming source API, I/O batching, OOM handling and large-scale
measurements are open. Do not claim support for hundred-GB models
or production durability. Next: compile/test; integrate a source-side
streaming importer and reclaim contract; address filesystem crash
boundaries and start SosoLogFS host prototype.

### Prototype K: source-side SosoMFS streaming (2026-12-23)

`crates/sosomfs/src/import.rs` adds ImportSession::put_file_stream for
non-manifest/index payload files. The no_std API takes a declared byte
length and an exact-read callback (fill the requested slice or report
an ImportError). It writes through the existing BlockDevice trait, with
one 4 KiB scratch block, incremental CRC32C per 8 MiB segment, a whole
shard CRC, and identical alignment/zero padding to the existing slice
writer. No complete source payload is retained by the new method.
It retains extent metadata; the manifest and index continue to use
put_file and are retained for catalog/flag generation.

Admission checks nonempty length, path components, duplicate names
within the session, checked padding arithmetic, scratch floor/device
bounds, and a per-shard extent-count/catalog-area bound before reading
the source. A source or device failure fences the ImportSession so
put_file/put_file_stream and commit cannot publish a successful prefix.
The enclosing StreamingVolume must be explicitly aborted or recovered
after a failed import; do not flush a failed import independently.
No device flush is performed by put_file_stream. On ordinary block
devices this API alone does not make catalog publication atomic.
The existing put_file slice API and kernel/syscall paths are retained.

Three SosoMFS unit tests authored: parity against the previous writer
over an 8 MiB segment boundary and a 2 MiB alignment tail, short source
fencing, and invalid path/geometry rejected before invoking the source.
One pool integration test uses a generated source larger than the RAM
batch limit, aborts a short-read attempt, checks unchanged committed
metadata, retries successfully, remounts, and validates CRC-checked
payload and zero padding. No full generated source is allocated in
that integration test.

Tracked authored tests: 47 total (44 storage-pool: 38 unit, 6
integration; 3 new SosoMFS unit tests). Existing 120 enumerated fault
outcomes plus dynamic buffered import cases remain unexecuted. Checked
the local environment: cargo and rustc are not available. Run
`cargo test --locked -p soso-storage-pool` and
`cargo test --locked -p sosomfs --features std` before closing any gate.
The current full-map pool codec and fixed SosoMFS catalog still impose
scalability limits; this is not yet a production large-model importer.
No syscall/user-space import plumbing or production integration added.

Next: finish host validation, design safe upper-filesystem reclaim
and begin SosoLogFS host prototype; audit the model import syscall
pipeline and scalability before connecting streaming to production.
No P0/P1/P2 acceptance gate closed.

### Prototype L: native-sector publication (2026-12-23)

The branch was synchronized with main at c1438858188f40ca9e138e4b735e69af685d9c96
(main 23fc9708b00d4a2accadc4e856dff7c14464beba, PR #254).
BlockDevice remains 4096 bytes; the new NVMe OTA ordered-record
path supports 512-byte and 4096-byte logical sectors without requiring
atomic 4 KiB writes on 512-byte media.

The pool's device.rs now includes SectorDevice and SectorAdapter.
The native transport must advertise evidence-backed atomic sector
writes, fixed geometry, exclusive ownership, durable flush, and no
cross-page failure damage. The adapter rejects unsupported sector sizes
and absent atomicity evidence. Geometry::from_native_sectors rejects
unaligned region starts/lengths and namespace escapes. A partial
trailing namespace page is inaccessible. Data/payload blocks remain
4 KiB, translated into eight 512-byte sectors or one 4096-byte sector.
The existing 32-byte marker fits wholly inside the first native
sector of its dedicated 4 KiB page. Retirement and publication each
write only that sector, followed by the existing ordered flush.
No format change, no read-modify-write, no new metadata placement.
The reserved tail of the marker page is ignored. The legacy Adapter
remains for host images and is not a production atomicity admission path.

Added AtomicEvidence::permits_ordered_region in soso-update-core as a
reusable necessary NVMe admission check for arbitrary aligned regions:
native LBA size, one power-fail-atomic LBA, namespace bounds, and
supported boundary offset. Existing OTA admission/callers remain
unchanged. This helper is not yet wired to a kernel pool transport;
the reported Identify evidence is not hardware accreditation.
A production binding must enforce the lease/fence, native command
completion, flush/FUA durability and independent failure regions.
No direct use of the OTA lease or production OTA enabled.

Four new pool unit tests authored: geometry/evidence rejection,
single-sector marker write and reserved tail isolation, legacy/native
format interchange, and fault injection for every native write and
flush in a deferred-reuse transaction. 30 operations at 512 bytes
and nine at 4096, each with eager/volatile completed writes and both
persistence outcomes of the failed operation (156 cases). Tests check
generation, mappings, zero holes, new/unchanged data, old-root data
before durable retirement, and out-of-region guards. One additional
NVMe evidence unit test checks one-sector atomic admission and bounds.

Tracked authored tests: 52 (48 pool: 42 unit, six integration;
three SosoMFS and one NVMe evidence unit test). 276 explicitly
enumerated fault outcomes plus dynamic buffered import cases.
No cargo/rustc available in the authoring environment; no tests
executed. Run focused pool/SosoMFS/update-core tests; then add QEMU
512/4096 logical-sector coverage using a disposable pool image and a
real transport binding before claiming actual NVMe support. Current
fault model assumes atomic native sectors and correct flush; it does
not certify firmware, 512e power-loss behavior or physical hardware.
No kernel mount, partition changes, production OTA or ROG deployment.

### Prototype M: dedicated native NVMe guest smoke matrix (2026-12-23)

(Executed later the same day; see the ledger. The notes below are as authored.)

Added optional kernel feature storage-pool-nvme-test (not in any normal
profile), with kernel-local dependency and lockfile. It runs immediately
after NVMe discovery, before other storage drivers, root mounts or
userspace, and exits through QEMU debug-exit. No installed root, OTA
writer or normal VFS path is activated. The dedicated test path accepts
only an emulated NVMe with the exact fixture serial, expected PCI IDs,
hypervisor indication, one initialized controller, namespace 1, an
exact-size 4 MiB namespace and valid first/last-page guards. These are
disposable-fixture selectors, not cryptographic device authentication.
The private SectorDevice binding uses native single-sector NVMe
read/write commands plus namespace flush. It checks Identify evidence
via permits_ordered_region and never writes either guard page.
Exclusivity relies on the isolated early-boot test, not a production
lease; no DMA/recovery or runtime mount handle is exposed.

New opt-in command: `cargo xtask test-storage-pool-nvme`.
It creates fresh regular files, starts QEMU with separate nvme-ns
logical/physical block sizes of 512 and 4096, and for each geometry
checks refusal of an untagged controller (no bytes changed), seeds
a pool, exercises write/discard/quarantine and two-block batch reuse,
then reboots to read/verify generation 5 and payloads. The second
boot must leave the entire image byte-for-byte unchanged. Logs are
under target/test-pool-nvme-<pid>. The two positive seed/reboot pairs
and two negative boots are functional smoke tests, NOT QEMU power-cut
or hardware accreditation. Earlier 276 sector/transaction fault
outcomes remain host-model tests.

No test executed: cargo, rustc and qemu-system-x86_64 absent from
PATH in authoring environment. Compile/test the host crates and this
kernel feature, then run the matrix and address any QEMU/firmware
property or build failures. Add real command-boundary interruption
coverage after smoke validation. No CI dispatch, production mounts,
partition changes, OTA activation or ROG deployment. The production
binding still needs an independent ownership/fencing design, hardware
evidence and failure testing. Filesystem reclaim and SosoLogFS remain
pending; no acceptance gate closed.

### Prototype N: giving space back (2026-12-24)

Deleting a model or a file now returns its blocks to the pool, on the host.
Three pieces, none of them used by an installed system:

- `sosomfs::reclaim::live_ranges` and `sosofs::live::live_ranges` (v11 and v12)
  list the blocks that *either* superblock can still lead to. The current
  generation must be sound; an older one that no longer parses is ignored.
- `sosomfs::reclaim::settle` publishes the same catalog once more, so that the
  older superblock stops listing a removed model. SosoFS needs no equivalent:
  the next ordinary commit does it.
- `DataSession::retain_only` takes back everything of a volume outside those
  ranges in one pool generation. As with `discard`, blocks are quarantined
  until the following transaction and read as zero when reused.

Tests: a 40-block model is removed and the root then writes where it did not
fit, with a cut at every write and flush, both outcomes; a removed file on
v11 and v12 roots. After each cut both volumes are whole, a model that is
still listed reads back entirely, and repeating the operation completes it.

Conditions for a kernel user, not enforced here: no import or commit under
construction, and no reader holding a removed model. The kernel already
refuses to remove a model that is open or mapped. A root that can still go
back to v11 is refused (`ReadOnly`). Growing a volume beyond its logical
capacity and mapping granularity for large models remain open.

### Prototype O: filesystems in the kernel, and mapping size (2026-12-24)

`cargo xtask test-storage-pool-nvme` also boots a pool with a v12 root and two
models made by the host. The kernel, through its own NVMe driver, sees that a
file does not fit, removes the big model, reclaims both volumes and writes the
file. The host kills the virtual machine at 12 sector writes spread over the
work, for 512 and 4096 byte sectors, boots again and checks both volumes.
Compiled; not run in QEMU yet.

Mapping size, measured with `cargo run -p soso-storage-pool --example extents`
on the 6 GiB root of the installation tests (read only):

| Unit | Just installed | After a conversion and updates |
| --- | --- | --- |
| 4 KiB | 15 extents, 830 MiB | 1272 extents, 857 MiB |
| 64 KiB | 8 extents, 830 MiB | 40 extents, 865 MiB |
| 1 MiB | 1 extent, 832 MiB | 10 extents, 887 MiB |

With 4 KiB units a few operations multiplied the extents by 80. The image
format allows 32768 for all volumes and rewrites them all at every commit, so
a root in daily use would run out. These numbers do not count the extents that
the pool adds by relocating every overwritten block.

Decided by the owner on 2026-12-24: no limits other than those of the disk.
Prototype P does it.

### Prototype P: format 2, bounded only by the disk (2026-12-24)

Replaces the code and the on-disk format of prototypes A to M; no disk used
them. `crates/soso-storage-pool`:

- **Units of 64 KiB**, given to a volume when it first writes to them. Blocks of
  a new unit that were not written are zeroed before the commit that maps it.
- **One copy-on-write tree inside the pool** (`tree.rs`) with volumes, extents,
  free runs and which blocks hold nodes. It is read as needed (at most 1024
  clean nodes stay in memory), so there is no maximum of extents or volumes.
  A few units are kept back so that giving space back works in a full pool.
- **Writes in place** to units that a volume already has. The pool commits only
  when a mapping changes: nodes, flush, the older superblock, flush. Each
  superblock has a second copy. Every node carries its CRC, its own address and
  the commit that wrote it.
- A volume behaves like a disk: `flush` makes what precedes it durable, and a
  power cut may lose or keep any later write. What a commit gives up is not
  written to until that commit is durable.
- `Pool::check` verifies that every unit has exactly one owner and that every
  counter agrees. `Region` puts a pool in part of a disk.

Host tests: 720 lives of random work on a disk with a volatile cache, whose
unflushed writes survive a cut in any combination, some torn, checking the tree
and every block after each; every write and flush of one mixed change; a full
pool; stale data; 3000 volumes with 42000 extents. That one found a node used
twice when a commit had to look for free nodes while recording the used ones.
Over the pool: import and removal of a model, cut at their first and last writes
and flushes and at a sample of those in between (the data of the model),
and removal of a file in v11 and v12 roots. The QEMU matrix and its kernel side
were ported and compile; not run yet.

**A full pool** is reported as such. SosoFS always writes to blocks it has just
allocated, so its allocator asks the device for them first
(`BlockDevice::reserve`, a no-op on a disk): it gets ENOSPC with nothing
written, and is not fenced. If the volume still has free blocks in units of its
own, the allocator is sent there, so that files can be deleted in a full pool.
Imports of models fail with `NoSpace` as well (`BlockError::NoSpace`).

**Several filesystems at once**: `SharedVolume` owns a handle to the pool behind
the lock of the caller. Operations take turns, reads included, and a flush of
one makes durable what all have written.

Open: kernel mount of root and models over the pool; boot, `soso-update` A2 and
`soso-resize`, which address the root partition directly; moving existing
partitions into a pool in place; no measurements of speed.

## Working rules and progress ledger

Use incremental commits with [skip ci] during early design/development;
this skips eligible CI triggers, not local tests. Do not edit global workflow
configuration merely to suppress CI. Run focused tests as changes land.
At stabilization create a candidate commit without the skip marker and
verify the complete relevant CI on its exact SHA. Record failures honestly.
Do not merge without explicit approval. Do not enable production pool/OTA,
change the ROG disk, or disrupt the separate v12 A2 workstream.

For every completed block record date, ID, commit SHA, changed files,
commands/results, remaining risks, next concrete task. Keep the checklist
and ledger updated together; unresolved decisions remain marked open.

| Date | Block | State | Evidence / next action |
| --- | --- | --- | --- |
| 2026-12-21 | Planning | Draft | README and SosoMFS public module exports reviewed; roadmap created. | 
| 2026-12-21 | P0.1 / P1 prototype | Partial, untested | Baseline f99cec0; allocator eebbe20b04d71b157fff4e5a649e6f2328790910, crate manifest 7844059b793b0ee9b40d510aca2250bb16363937; workspace/lock registration. Four tests authored, none executed. Continue remaining audit and run host tests. |
| 2026-12-22 | P1.2 / P1.4 prototype | Partial, untested | d2048dd716999792da88e9422c13e6883fe218ae quotas/guarantees; ebb3101982ce0f3d58567d8d93b68abb996f0985 snapshot/restore; 5 additional tests authored. Next: bounded codec, recovery model, remaining P0 audit and Rust verification. |
| 2026-12-22 | P1.2 / P1.3 image prototype | Partial, untested | 91adccd86ba45168bcf6958efd759677918e8a3a codec; e809a0d02d44e3b64a397bcee883ecba5d4e7f68 module registration. Four additional tests; next two-slot recovery model and deferred frees. |
| 2026-12-22 | P1.3 / P1.5 transaction prototype | Partial, untested | 9b4a1b5 shared CRC; 57bff13 two-slot model; 6d709e4 retirement/overflow tests; ee269f0 module registration. Six new tests authored. Next: fake data-device I/O ordering and quarantine accounting, focused Rust checks and remaining P0 audit. |
| 2026-12-23 | P1.3 / P1.4 / P1.5 data prototype | Partial, untested | 34318ba3521f283d7847c2791d37ac3b9b4652a1 exclusive data session and quarantine; b08ee0fe856e63bcd6d9694a89461dd0b181cdf6 fake-device tests. Three tests authored (18 data/metadata cut outcomes). Next: focused Rust checks, physical slot adapter, fallback review and remaining P0 audit. |
| 2026-12-23 | P1.3 / P1.5 block adapter | Partial, untested | 249cca1 dependency; 740dedc lock; c41a96e adapter; 308fd7e module registration; 5376c69 fault tests. Four tests authored (18 additional fault outcomes). Next: focused Rust checks, multi-block crash tests, existing-block writes and safe discard design. |
| 2026-12-23 | P1.4 / P2 prototype | Partial, untested | 9334ecb range release; 9a2d730 CoW and discard; 6504aa9 multi-block fault cases; 747101b virtual BlockDevice view. Five new tests authored. Next: focused Rust checks and host filesystem compatibility prototypes. |

| 2026-12-23 | P2 host compatibility | Partial, untested | 558efc6 dev dependencies; ee2763b lock; 0c2e4bc shared v11/model and v12 tests; ac2a5f7 pressure test. Three integration tests authored. Next: compile/test, multi-block transaction semantics and filesystem crash tests. |
| 2026-12-23 | P2 buffered publication | Partial, untested | 45e007b bounded buffered view; 7974dd3 batch tests; 4378509 complete import crash test. Four new tests authored. Next: compile/test, streaming import protocol, filesystem reclaim and SosoLogFS. |
| 2026-12-23 | P2 streaming publication | Partial, untested | a9376df streaming view; 2e23678 unit tests; 6d48f50 SosoMFS host integration. Five tests authored; next compile/test, source streaming, reclaim and SosoLogFS. |
| 2026-12-23 | P2 source streaming | Partial, untested | 16eed6a source API; eb45b29 SosoMFS parity/admission tests; c641b4f pool source/abort integration test. Four new tests authored. Next: focused Rust checks, reclaim design and SosoLogFS. |

| 2026-12-23 | P1.3/P1.5 native-sector publication | Partial, untested | c143885 main sync; 55e649a adapter; 47cfe51 sector faults; e5d9a05 alignment; 359877b NVMe evidence; 85ec9bd format and old-root tests. Next focused checks, real transport/QEMU 512/4096, then reclaim and SosoLogFS. |

| 2026-12-23 | P2 NVMe QEMU fixture | Partial, untested | 5c44522 optional feature; 0cf4315 lock; 4b3746f evidence; 3fd7537/4278677 fixture transport; 441bd21/9d4bf4f boot gating; 2aa89f5/1fbf2fd xtask matrix. Next compile/test, QEMU smoke then native cuts. |
| 2026-12-23 | Prototypes A–M, first execution | Partial, smoke tested | Merged to main as 805f349f4 at the owner's request. Host: 48 pool, 29 SosoMFS, 163 SosoFS and 332 update-core tests pass, no_std and kernel feature compile. QEMU/KVM: the 512/4096 refuse, seed and verify matrix passes after d0537f035 fixed two harness errors (read-only IDE boot disk; nvme-ns shared by default). No power cuts in QEMU and no hardware. Next: native cuts, filesystem reclaim, SosoLogFS. |
| 2026-12-23 | P4.3 OTA requirements | Open | P4.3a–d record what soso-update and the kernel need before the pool can hold the root. No code. |
| 2026-12-24 | P1.4 / P2.2 / P2.3 reclaim | Partial, host only | Prototype N. Pool, SosoFS and SosoMFS host tests pass. Superseded by format 2, below. |
| 2026-12-24 | P0.4 / P1 / P2.2 / P2.3 format 2 | Partial, host only | Prototype P, with ENOSPC and shared volumes. 6 unit and 6 filesystem tests pass, and the host tests of sosofs and sosomfs; kernel feature and xtask compile. Next: `cargo xtask test-storage-pool-nvme`, kernel mount (P2.1). |

Open decisions: physical pool format; mapping granularity; production reserve and
quota policy; legacy discard interface; minimum logical capacities;
SosoMFS alignment constraints; log facade compatibility; boot discovery;
migration strategy; later native extent integration and multi-device support.
