# Docker Compose compatibility roadmap

Goal: `socker compose` should accept ordinary Docker Compose project files and familiar CLI arguments without requiring a Soso-specific rewrite. Soso extensions must be namespaced (`x-soso-*`); no legacy public CLI syntax is required. Compatibility is not permission to weaken isolation.

## Integration status · PR #231

The implementation for C1–C10 is staged for validation. The acceptance boxes stay open until the host and guest suites pass and the changes merge. The matrix below describes the supported subset.

Compose uses project and service ownership markers before reconciling replicas. The first instance keeps the historical name. Extra instances use numbered suffixes. Scale-down retains named volumes and removes surplus writable layers after desired startup. A targeted `up client` or `create client` preserves extra replicas of implicit dependencies. To reduce a dependency, name it explicitly or use `up --scale worker=1 client`. An untargeted `up` reconciles the entire active project. Fixed ports, custom container names and host networking limit a service to one instance. The maximum is 64 replicas per service and 256 planned instances per invocation.

The kernel admits repeated service aliases only for distinct canonical Compose replicas with identical private network membership, rotating a single visible IPv4 result on successive resolutions. Cross-project and host visibility remain prohibited for private aliases. This is not a full Docker multi-address DNS implementation. Health dependencies wait on every selected replica. Host parser and QEMU lifecycle/DNS regressions were added, but the integrated CI is not yet validated.

Boot identity comes from syscall 134 and requires CPU entropy. Legacy bare PID records cannot authorize signals or recovery. Reboot into matching kernel and userspace before restarting legacy projects. The simulated stale-record fixture checks restart policy and hash rejection. Real cold-boot validation remains necessary.

## Implementation sequence

A checked box means merged **and** validated, not just opened.

- [ ] C1 — Finish #170 and #171; verify host and guest CI. Reuse existing runtime checks; reject unsupported modes.
- [ ] C2 — Multi-file `-f` in order: merge mappings, replace scalar values, append or merge sequences according to Compose rules (unique resources keyed by target or port tuple, command/entrypoint replacement). Interpolate each file first; resolve relative paths against the first file. Support repeated flags, validation after merge, deterministic output and failure before side effects. Add config/CLI/QEMU fixtures. Explicitly reject unsupported YAML tags such as !reset/!override until implemented.
- [ ] C3 — YAML anchors, aliases and mapping merge: bounded expansion, duplicate/cycle detection and no arbitrary tags. Cross-document references rejected. Add conformance fixtures including shared x-* extension mappings.
- [ ] C4 — `env_file` short and list form, then long form (required, format), relative paths, ordered overrides, environment priority, empty/unset distinction, no accidental host environment disclosure. Never log secrets. Host and guest tests.
- [ ] C5 — Read-only named volumes, then bind mounts: explicit kernel-enforced read-only state, safe canonical path resolution with symlink/race handling, ownership and permission checks, no host-root or sensitive path escapes. Add negative guest tests, including open/write/truncate/rename/link and inherited descriptors. No parser acceptance before enforcement.
- [ ] C6 — Profiles and explicit service selection, dependency closure, COMPOSE_PROFILES and --profile; validate selected graph and reject unsupported dependencies. Add parser and CLI/QEMU tests.
- [ ] C7 — Restart policies (no, always, on-failure[:N], unless-stopped), explicit stop semantics, persistent state and bounded retry/backoff; then scaling with stable replica names, port conflict checking and service discovery. Test restart across reboot, failure, and manual stop.
- [ ] C8 — Secrets/configs: per-service grants, read-only mounts, explicit lifecycle/permissions, no plaintext in logs or inspect. Fail closed for unsupported external providers.
- [ ] C9 — CLI parity: audit config, up, down, start, stop, restart, ps, logs, exec, run, pull, build, create, rm, top, port, kill, wait and common flags. Add tests for argument placement, exit codes, stdout/stderr and idempotence; document only implemented functionality. Implement missing behavior rather than accepting no-op flags.
- [ ] C10 — Integration corpus: portable Compose fixtures (web + database + worker, networks, volumes, health checks, config, profiles), compare normalized supported configurations to Docker Compose, run Soso-compatible images under QEMU, verify data persistence and isolation. Track unsupported features in a compatibility matrix.

## Engineering / acceptance rules

- Reference: https://compose-spec.github.io/compose-spec/ ; Docker CLI docs: https://docs.docker.com/reference/cli/docker/compose/
- Preserve existing containers, volume contents and on-disk formats; any required migration must be non-destructive.
- Keep no_std core parsing separate from guest filesystem and kernel side effects.
- Validate the complete effective project before creating resources; avoid silently ignoring security, resource or network constraints.
- Test valid cases, invalid input, precedence, failure cleanup, compatibility and isolation. Include regression tests on every PR, and QEMU coverage whenever runtime behavior changes.
- Use stacked PRs for overlapping edits; merge ancestors first and retarget descendants to main. Do not merge implementation changes before required CI passes.
- Update this roadmap and compatibility documentation when functionality lands; do not claim full Docker Compose or arbitrary Linux image compatibility until demonstrated.

## Network attachments

Services can join declared networks using a list or a mapping with empty entries. Multiple files combine memberships by network name. Per-network settings such as aliases, fixed addresses and priorities are rejected.

## Multi-file overrides

A short `build: ./app` sets only `build.context`. An override that sets `build.dockerfile` keeps the original context. A later short context keeps the selected Dockerfile.

With repeated `-f`, Socker merges `depends_on` by service name. A later mapping can change a dependency to `service_healthy` or `service_completed_successfully`. Listing that service again in short form restores `service_started`. Dependencies omitted from the override remain in the graph.

## Compatibility matrix

| Area | Available for testing | Remaining limits |
| --- | --- | --- |
| C1–C4 | Deploy limits, supported long port/volume forms, ordered files, anchors, env files | Restricted YAML and resource options. Unsupported tags fail validation. |
| C5 | Named volumes and pinned read-only directory exports | Legacy SosoFS. No arbitrary host paths, writable binds or automatic source creation. |
| C6 | Profiles, explicit targets and dependency closure | Inactive required dependencies fail selection. |
| C7 | Restart supervision, scale, manual and build-authorized recovery, exit records | Automatic recovery is opt-in. Test a real cold restart. |
| C8 | Per-service read-only file mounts | Explicit project export area and mode 0444 only. No external providers, uid or gid mapping. |
| C9 | Lifecycle, wait, indexed logs, one-offs, OCI installation | No merged stdout/stderr timeline, replacement of installed tags or arbitrary Linux ABI support. |
| C10 | Alpine guest fixture and portable stack comparison | Docker reference and guest runs pending. |

### Lifecycle and image behavior

- `build` and `up --build` rebuild an existing image. The result is published as a new version next to the first one (`IMAGE/.versiones/N`, selected by `IMAGE/.versiones/actual`), so the layer of an existing container is never modified or moved. An identical result publishes nothing. `up` recreates a service whose container uses another version. The current version, the previous one and any version recorded in a container manifest are kept; the rest are deleted after a rebuild. There is no build cache and `pull` still does not replace an installed tag.
- `up` compares the recorded configuration fingerprint and replaces only the containers that changed, after images and volumes have been validated. The writable layer is discarded; named volumes are kept. If the replacement fails to start, the old container is not restored. `create`, `start`, `restart` and the dependencies of `run` still refuse a changed service. `--force-recreate` with explicit services leaves their dependencies alone.
- `--remove-orphans` (`up`, `down`) compares the exact ownership marker with the complete model, all profiles active. Containers of another file set, another project or `run` are never candidates. There is no warning about orphans without the flag, and no `--no-recreate`.
- `wait SERVICE [SERVICE ...]` selects existing owned replicas, without implicitly waiting on dependencies. It waits outside the project lock and returns the first nonzero status in selection order after all complete. Missing or stale exit records are errors.
- `depends_on.condition: service_completed_successfully` requires all replicas of a one-shot dependency to exit zero. The startup lock prevents concurrent retry, so restart policies other than `no` are rejected on these dependencies. Each dependency has a 60-second startup budget across replicas.
- `logs --index 2 --no-log-prefix worker` selects one replica and suppresses the header. Follow still requires one replica. `--tail N` (or `-n N`) takes the last N lines of stdout and stderr separately for each replica. `--tail all` is the default. Use `--tail 0 -f` to see only new output.
- `pull --policy missing [SERVICE ...]` skips installed images and the internal minima base. Missing tagged images go through anonymous HTTPS, manifest selection for linux/amd64, compressed digest and diff ID checks, then private staging and rename under the image lock. The default policy is missing. Build services require explicit build. The offline equivalent is `socker image install-cached TAG MANIFEST` with preloaded verified cache segments.
- OCI publication supports tar and gzip, whiteouts, opaque directories, hard links to resolved files and symlinks. The classic filesystem has no POSIX ownership/mode or timestamp restoration. Use trusted single-user images only. The loader requires an absolute default executable and rejects non-root User, implicit volumes and image healthchecks. Limits include 8 MiB per file, 2 GiB aggregate expansion and 100,000 records. Installation does not establish ABI compatibility.
- `entrypoint` accepts a list or a single executable. Overrides replace the previous entrypoint. A null value selects image defaults. Newly installed images retain the entrypoint prefix when only command arguments change.
- `up --wait` checks running or healthy replicas outside the mutation lock. The readiness phase defaults to 60 seconds. `--wait-timeout` accepts 1–86400 seconds. A timeout leaves the project available for inspection.

### Reproducing the reference comparison

The host batch in `cargo xtask check` runs `socker-core` with its std feature. Linux GitHub Actions also runs the ignored Docker reference test. A missing Compose plugin fails that step. Local checks remain independent of Docker.
Run `cargo test -p socker-core --features std --test compose_stack` for the host fixture.
With Docker Compose v2 installed, run
`cargo test -p socker-core --test compose_stack docker_normalized_stack -- --ignored`.
The reference test compares the default and jobs profile models without starting containers. It checks commands, images, network membership, dependency conditions, published ports and volume grants. Soso scopes physical volume names with a hyphen, so comparison uses the logical source key.

### Profile discovery and one-off commands

- `config --profiles` validates the all-profiles model and lists unique profile names in lexical order.
- `run --rm SERVICE [COMMAND ...]` starts declared dependencies in dependency order, applies health and completion conditions and leaves dependency containers available. It does not scale down existing replicas or create a persistent instance of the target. With `--no-deps`, Compose selects the target before reading service env files. It prepares only the target and its volumes. Project interpolation still applies to every document.


Omit `--rm` to retain the stopped one-off for inspection. Select its name with `--name` and remove it with `socker rm NAME`. A standalone start cannot reconstruct Compose authorization and is rejected.

### Export and boot boundaries

The kernel requires host container administration and UID 0. Directory exports are restricted to proper descendants of `/var/socker-bind/`. File grants resolve relative to the first Compose file under `/var/socker-projects/`. The two trees are separate. Root-test v12 rejects these legacy mounts. The kernel walks the source under the filesystem lock, rejects indirect ancestors, and pins source and ancestor identities across cloned mounts. The final reference releases the pins. Host writes to an existing inode can still change its contents. These are live mounts. The classic host filesystem provides no multi-user secret store. Do not log secrets from the application.

PID 1 reads only a build-time list embedded from `user/init/src/compose-boot.list`. Each entry contains a lowercase SHA-256, whitespace and an absolute YAML path. Up to 32 entries are considered. No project is authorized by default. Each recovery worker and supervisor verifies the bytes before parsing, uses an empty interpolation environment and excludes dotenv and env_file inputs. Use a single YAML, default project identity, explicit commands, minima, private networking, no builds or host exports. The stored service configuration and actual launch manifest must still match. Only previous-boot instances eligible under always or unless-stopped restart. Keep the system image and host-side container store trusted.

### Acceptance run

1. Run `cargo test -p socker-core` and the opt-in Docker reference test above.
2. Build matching kernel, init, socker and socker-prueba. Exercise the guest Compose, restart, read-only volume, Alpine and offline TAR suites. Check the negative cases for foreign ownership, stale status, hash mismatch, writes, pin lifetime, invalid layers and duplicate publication.
3. On a disposable image, authorize a minima fixture, start always and unless-stopped services, manually stop one unless-stopped service, then cold boot. Verify only eligible instances resume. Repeat with a changed YAML and verify zero launches. Keep the host store and volumes intact.
