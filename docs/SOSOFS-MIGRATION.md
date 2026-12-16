# SosoFS11 → SosoFS12 migration (experimental)

The first supported workflow is an offline, non-destructive copy of a standalone filesystem image. Never run it against a mounted filesystem or a whole-disk GPT image. Do not boot or attach a v12 result as a writable volume: the normal kernel intentionally rejects it.

Use a trusted destination directory and keep the original and a verified external backup. `cargo run -p sosofs --features std --example migrate -- --probe ORIGINAL` reports the two raw markers; `--check ORIGINAL` validates basic geometry; `--dry-run ORIGINAL --locked-policy` stages metadata in memory; `--copy ORIGINAL DEST --locked-policy` writes a new verified image without replacing existing files; `--verify ORIGINAL DEST` compares filesystem metadata and data extents. `--production-policy [--home NAME:UID:GID]...` can replace `--locked-policy` in `--dry-run`, `--copy` and `--in-place`. It makes everything root-owned, 0755 for directories and for files starting with ELF or `#!`, 0644 for other files, 0600 for host keys and the WiFi configuration, and gives each named home to its owner. See `docs/PLAN-SOSOFS-V12-ROG.md`. The locked demonstration policy deliberately does not preserve executability or establish a real user database.

If interrupted, keep the original. Discard only the incomplete scratch file after inspection and create a fresh destination. Never manually change the v12 magic back to v11. Older kernels and disk tools are not migration-aware; do not allow them access to the candidate. A directory-sync error can mean a verified destination exists; inspect and verify rather than overwriting it.

Acceptance: source byte identity; matching inode IDs, link counts and extent CRCs; volume contents; no-clobber publication; interruption at every write and flush; rejection of mixed and corrupted headers; no space and invalid policies. Tests simulate block-device semantics, not arbitrary hardware failures.

Secondary-disk classification is fail-closed: only two successfully read, unrecognized raw markers allow fallback to another filesystem driver. Any SosoFS marker (including legacy, interrupted or unknown formats), or either read failing, prevents the models mount on that boot path. A read failure is not proof that the disk is blank. This does not enable migration or mounting of legacy secondary data.

Remaining activation gates: offline in-place migration with durable recovery or verified deployment procedure, safe v12 inode mutations, kernel DAC enforcement including symlinks/hardlinks and privileged configuration, installer/resize/recovery audit, full-system boot/update tests, backup/rollback strategy and explicit production ownership policy. No automatic migration or writable v12 mount until all gates pass.

## Experimental in-place image migration

Unix regular image files only. Create an independent, durable full copy of the exact offline target first. The tool rejects hardlinked/symlinked inputs, acquires advisory locks, compares the full backup against the target, and fences both legacy headers before writing free CoW blocks. It does not prevent non-cooperating programs from writing; stop them first. Keep the backup throughout. `--in-place TARGET BACKUP --locked-policy --offline` creates an experimental, nonbootable v12 image. `--recover TARGET BACKUP --offline` restores the legacy generation only if all formerly allocated blocks still match. Never use rollback after a future writable v12 mount. Raw partitions, mounted filesystems and whole-disk images are unsupported.

## CI gate

The SosoFS migration workflow runs host filesystem, administrative CLI, mkfs and block-device regressions plus separate disposable QEMU installation and resize suites on migration-relevant changes. No tests may be disabled to allow a migration PR to merge. The workflow is not a substitute for validating a future writable v12 kernel or real storage hardware. Repository branch protection must explicitly require the appropriate checks before activation; this change does not edit branch protection.

## Physical-storage validation (operator-run; not an automated hardware pass)

Use a dedicated non-production machine and a scratch volume on the actual storage device under test. Stop every writer to the source image, retain a separately stored backup, and use only a standalone regular SosoFS11 image (not a device node, mounted filesystem or whole-disk GPT image). The harness writes only independent disposable files in the chosen scratch directory. It records SHA-256, Git revision, Linux boot ID, mount and storage inventory and migration outputs.

```sh
python3 scripts/sosofs-hardware-validation.py prepare --source /safe/legacy.img --workdir /mnt/scratch --offline
# Retain the printed run directory. Reboot the test machine normally.
python3 scripts/sosofs-hardware-validation.py verify --run /mnt/scratch/sosofs-hw-... --require-reboot --offline
```

Use the same Git revision and a clean tracked working tree for both commands, and do not switch revisions while either command is running. The harness refuses to publish verified evidence if the revision changes; old reports without checkout-status evidence must be prepared anew on disposable copies. This is a provenance check, not an attestation of the compiler, untracked files or device firmware.

Keep prepared.json and verified.json as evidence. Run separately on SATA, NVMe and USB storage where available. A normal reboot checks persisted bytes and logical rollback; it is not evidence of arbitrary power-cut safety or native Soso boot on v12. Controlled unexpected-power tests need an isolated sacrificial device and a separate supervised procedure; never perform them on production storage. The harness does not certify physical independence, power-loss protection or a real hardware pass until an operator executes it and reviews the results. Full v12 user-space boot is still gated on complete DAC integration.


## Minimal native read-only boot on a physical test machine

The default kernel still refuses a v12 root. The test-only build deliberately boots a minimal unprivileged init, not the distribution init; it exposes no legacy root and never permits v12 writes. The QEMU suite covers both virtio and the NVMe controller path, but emulation is not a physical pass.

```sh
cargo xtask prepare-v12-hardware
```

This produces a unique directory containing two regular files, `soso-uefi.img` (UEFI test boot image; `soso-bios.img` if BIOS was selected) and `root-migrated.img` (verified standalone root fixture), plus the untouched v11 source. Record SHA-256 and the exact Git revision. The command never writes to a raw device.

Physical procedure: use a dedicated test computer with all production drives disconnected, an independently backed-up disposable boot medium and an isolated sacrificial NVMe device. Have an operator verify device identities and deploy the fixture using their established offline imaging procedure; this tool does not perform that step. The standalone v12 fixture must be at the beginning of the selected NVMe namespace, not inside a GPT partition. Boot the matching test kernel from separate media, capture the complete serial log, and require `V12_ROOT_TEST_READ_ONLY backend=nvme`, `V12_ROOT_TEST_INIT_STARTED` and `V12_ROOT_RING3_OK` in order. Power off normally and compare a read-only dump of the original fixture length to the original hash. Record hardware/controller/firmware, storage geometry, kernel build, logs and before/after hashes. A failure is not authorization to reformat or recover an installed system.

This is a non-production native read-only boot experiment. It does not validate writable NVMe commits (including flush durability), actual distribution init, GPT/USB live migration, power-loss behavior or production activation. A real device pass remains unrecorded until an operator performs and reviews the test.
