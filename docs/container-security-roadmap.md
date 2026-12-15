# Container security roadmap: SEC26–SEC45

Status: proposed implementation backlog (2026-12-15). A merged roadmap is not a security certification. Existing SEC1–SEC25, CRED, NET and FS work is the baseline. Resolve #157 (SMP page-fault permission race) and #154 (SMP regressions); #155 provides seeded syscall regression, not coverage-guided fuzzing.

## Threat model and invariants

Treat native and Linux ABI workloads, images, environment, filesystem paths, network packets and user pointers as untrusted. A confined UID 0 has no ambient host authority. Deny by default, authorize kernel-owned identities and live objects at admission, bound resources before allocating, release reservations on all failure paths, and avoid TOCTOU. Host administration and physical device access must be explicit, narrowly scoped and auditable. Never enable unsupported Docker/Compose security options silently. Preserve existing volumes and legacy installations; no automatic destructive migration or writable v12 activation before validation.

## Backlog

| ID | Priority | Deliverable and minimum acceptance |
|---|---|---|
| SEC26 | P0 | Atomic VFS lookup and authorization; concurrent rename/symlink/ancestor mutation cannot escape the root; both ABIs and positive controls. |
| SEC27 | P0 | Stable inode/descriptor identity, safe delayed writeback and delegation; unlink/recreate, dup, close, exec and concurrent lifecycle tests. |
| SEC28 | P0 | Namespace-aware SosoFS v12 VFS, DAC, directory FDs, executable/loader routing; fail closed, no legacy bypass; disposable images and migration/recovery tests before activation. |
| SEC29 | P0 | Read-only mounts and optional immutable rootfs; enforce across all mutation, open, mmap and link paths, including Compose. |
| SEC30 | P0 | Aggregate kernel memory/resource charging, bounded allocations and rollback; cover cache, pipes, SHM, sockets, transient buffers and task lifetime. |
| SEC31 | P0 | Atomic disk and inode quotas including shared volumes, sparse growth, concurrent allocation and rollback; remount/recovery tests. |
| SEC32 | P0 | Private network identity, network-none, scoped service discovery and address ownership; cross-network TCP/UDP/DNS denial and positive same-network tests. |
| SEC33 | P0 | Ingress/egress policy, published ports and anti-spoofing; deny host/private routes unless explicitly authorized; bounded rules and traffic accounting. |
| SEC34 | P0 | SMP memory permission audit, W^X, zeroing, user-copy, NX/SMEP/SMAP where supported; concurrent fault and map/unmap tests. |
| SEC35 | P1 | Kernel-owned live resource registry and scoped capability delegation/revocation; no ambient escalation, stale generation or cross-namespace grants. |
| SEC36 | P1 | Authenticated ordinary accounts, groups, narrowly scoped privileged operations and auditing; no general-purpose all-powerful sudo by default. |
| SEC37 | P1 | Rootless container launch, UID/GID mappings, owner-scoped lifecycle, volume/network authorization; cross-user denial tests. |
| SEC38 | P1 | Configurable syscall profiles that can only attenuate existing policy, native and Linux ABI parity and argument checks. |
| SEC39 | P1 | Bounded security audit log, authoritative actor/object/outcome, privacy and authorization; log exhaustion and tamper tests. |
| SEC40 | P1 | Least-privilege OCI installer with transactional publication, immutable base layers, bounded concurrent installs, cleanup and digest verification. |
| SEC41 | P1 | Coverage-guided fuzzing of parsers, ABI boundaries and VFS state transitions; reproducible corpus and sanitizer/instrumentation as supported. |
| SEC42 | P0 | Concurrent VFS, IPC, socket and descriptor adversarial stress; two containers plus host positive/negative controls and 2/4/8 CPU QEMU. |
| SEC43 | P2 | OCI signature and trusted registry policy, credential isolation, optional SBOM/vulnerability reporting; tampered/untrusted signature tests. |
| SEC44 | P0 | Operator-run hardware evidence on disposable copies: NVMe/SATA, migration and power-loss recovery, boot, isolation and SMP; revision-bound logs, hashes and recovery results. |
| SEC45 | P2 | IOMMU-backed device delegation with DMA ownership and interrupt isolation; unsupported hardware fails closed; no passthrough before physical validation. |

## Integration order and gates

1. Stabilize #154/#157; SEC34 and SEC42 can proceed independently where practical.
2. SEC26/27 before namespace VFS activation (SEC28) and mount enforcement (SEC29); SEC31 depends on stable allocation and filesystem transaction semantics.
3. SEC30, SEC32 and SEC33 can be split into independently testable changes; security-sensitive Compose options require kernel enforcement.
4. SEC35/36 before SEC37; SEC38/39, SEC40/41 and SEC43 can proceed in parallel where independent.
5. SEC44 is a release gate for production multi-user isolation; SEC45 is optional and disabled by default.

Each implementation PR identifies its backlog ID, exact scope, negative and positive regression tests, residual risk and dependencies. Prefer small stacked PRs for inseparable changes, independent branches otherwise. Keep all existing tests enabled. No security implementation merges on missing/failed relevant CI. Do not equate a green unit test with full isolation; run QEMU integration, SMP matrix and hardware evidence as appropriate. Never claim hardware execution without evidence. Unsupported configurations fail explicitly. Maintain backwards-compatible on-disk recovery and documented rollback. Track completion only when acceptance tests and integration are verified; sub-PRs are partial unless they meet the entire gate.

## Release posture

Until all applicable P0 gates are met, treat Socker as suitable for trusted development workloads only, not a hostile multi-tenant boundary. P1/P2 items further improve least privilege and supply-chain defense. Do not introduce privileged compatibility flags that bypass confinement.
