# Docker Compose compatibility roadmap

Goal: `socker compose` should accept ordinary Docker Compose project files and familiar CLI arguments without requiring a Soso-specific rewrite. Soso extensions must be namespaced (`x-soso-*`); no legacy public CLI syntax is required. Compatibility is not permission to weaken isolation.

## Current baseline (2026-12-15)

The existing parser/runtime covers file discovery, project and service names, local/OCI image references, the supported Dockerfile subset, commands, environment and interpolation, dependency order and health checks, named RW volumes, fixed TCP/UDP ports, isolated networks, basic CPU/memory constraints and a limited restart policy. This is a subset, not Compose Specification conformance. PR #170 adds deploy resource limits; #171 adds supported block long-form ports and named volumes. These are pending integration at the time of writing.

## Integration update (PR #226, pending CI)

Development continues in one integration PR rather than a stack. The current branch adds runtime replica reconciliation (`deploy.replicas`, `scale`, and `up --scale`), preserves the original first container name, and discovers existing instances by canonical names **and** project/service ownership markers. Scale-down retains named volumes; it removes surplus container writable layers only after desired startup. `create` refuses reductions; use `up --scale`. `exec --index` addresses a specific replica. Fixed published ports, custom container names, and shared host networking cannot be scaled beyond one. Maximum: 64 replicas per service and 256 planned instances per invocation.

The kernel admits repeated service aliases only for distinct canonical Compose replicas with identical private network membership, rotating a single visible IPv4 result on successive resolutions. Cross-project and host visibility remain prohibited for private aliases. This is not a full Docker multi-address DNS implementation. Health dependencies wait on every selected replica. Host parser and QEMU lifecycle/DNS regressions were added, but the integrated CI is not yet validated.

Boot-bound recovery now uses an immutable kernel boot identity (native syscall 134) and versioned PID/supervisor/intent records. Legacy bare PID and intent records are not authority for signalling or reboot recovery; migrate by rebooting into matching kernel/userspace and explicitly starting the project. Mixed old/new process managers on the same live host are not supported. `compose recover` explicitly resumes existing containers from a different boot, validates the configuration fingerprint and ownership, and applies `always` / `unless-stopped` policy; `on-failure` does not recover merely from reboot. It does not automatically run mutable project YAML as PID 1. Automatic recovery needs trusted configuration storage and an authorization boundary; the QEMU regression simulates stale records and is not an actual cold reboot test. The boot identity requires CPU entropy (RDRAND); missing entropy fails closed.

Additional CLI: `ps -q`, `top`, `port --protocol`, `kill --signal`, and `down -v` / `--volumes`. The latter requires explicit invocation, checks managed volume ownership and all known container references before stopping services, retains external volumes, and rechecks before removal. `kill` with KILL/TERM records manual stop and cancels automatic retry. Host/QEMU checks are pending. Full chronological log interleaving and Compose conformance remain out of scope for these individual changes.

Automatic boot-time execution, safe host bind mounts, and actual file-granularity secret/config grants remain separate implementation gates inside this PR; do not enable them merely from a parsed declaration.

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

## Compatibility matrix after #226 (implementation, pending validation)

| Area | Available for testing | Remaining limits |
| --- | --- | --- |
| C1–C4 | Deploy limits, supported long port/volume forms, ordered files, anchors, env files | Restricted YAML and resource options. Unsupported tags fail validation. |
| C5 | Named volumes with read-only mode | No host binds. Require path confinement and descriptor tests before admission. |
| C6 | Profiles, explicit targets and dependency closure | Inactive required dependencies fail selection. |
| C7 | Restart supervision, scale, manual recovery, exit records | No unattended boot execution. Validate with a real cold restart. |
| C8 | Offline declaration and grant planner | Runtime rejects secrets/configs. File-scoped kernel permissions and lifecycle still required. |
| C9 | Existing lifecycle commands plus wait, indexed logs and partial pull | No automatic OCI publication, merged log timeline or retained one-off containers. |
| C10 | Alpine guest fixture and portable stack comparison | Docker reference and guest runs pending. |

### Lifecycle and image behavior

- `wait SERVICE [SERVICE ...]` selects existing owned replicas, without implicitly waiting on dependencies. It waits outside the project lock and returns the first nonzero status in selection order after all complete. Missing or stale exit records are errors.
- `depends_on.condition: service_completed_successfully` requires all replicas of a one-shot dependency to exit zero. The startup lock prevents concurrent retry, so restart policies other than `no` are rejected on these dependencies. Each dependency has a 60-second startup budget across replicas.
- `logs --index 2 --no-log-prefix worker` selects one replica and suppresses the header. Follow still requires one replica.
- `pull --policy missing [SERVICE ...]` skips installed images and the internal minima base. Missing images populate the verified blob cache and return an error because layers cannot yet be published as runnable images. Build services require explicit build. No replacement policy is enabled.

### Reproducing the reference comparison

Run `cargo test -p socker-core --test compose_stack` for the host fixture.
With Docker Compose v2 installed, run
`cargo test -p socker-core --test compose_stack docker_normalized_stack -- --ignored`.
The reference test compares the default and jobs profile models without starting containers. It checks commands, images, network membership, dependency conditions, published ports and volume grants. Soso scopes physical volume names with a hyphen, so comparison uses the logical source key.

### Profile discovery and one-off commands

- `config --profiles` validates the all-profiles model and lists unique profile names in lexical order.
- `run --rm SERVICE [COMMAND ...]` starts declared dependencies in dependency order, applies health and completion conditions and leaves dependency containers available. It does not scale down existing replicas or create a persistent instance of the target. With `--no-deps`, preparation is restricted to the target and its volumes after graph validation.
