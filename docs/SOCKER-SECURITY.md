# Socker: seguridad de contenedores

SEC1/SEC2 — política de syscalls. El kernel mantiene una lista explícita de
operaciones nativas permitidas para procesos confinados. Las operaciones
administrativas y de dispositivos globales se deniegan con EPERM antes de
validar argumentos. El host conserva la ABI anterior. La ABI Linux conserva
su despacho separado; cada ampliación debe revisar también sus permisos.

La lista es una primera barrera, no una certificación de aislamiento.
Las operaciones permitidas aún necesitan autorización sobre cada objeto.
Pendientes: raíces/capas/volúmenes, enlaces y carreras, descriptores y
terminales, IPC, red, cuotas jerárquicas, importación OCI y fuzzing.
No ejecutar imágenes no confiables hasta validar estas fronteras.

Prueba en QEMU desechable:
`cargo xtask test -- --guest sys --only socker-seguridad`.
La prueba de regresión comprueba EPERM, operaciones ordinarias y que el
host invitado sigue vivo. No ejecutar el binario de prueba en el host real.

## SEC3 — namespace configuration

Only the host may configure roots, layers, volumes, network identities and
resource limits. A confined process may spawn ordinary descendants with the
same inherited namespace, but nested Socker is deliberately unsupported
until hierarchical delegation is implemented. Global /models is no longer
implicitly shared. Explicit sharing of model data will require a separate
permission design. Tests cover refusal, ordinary descendants, private model
paths and absolute symbolic links in that namespace. Concurrent namespace
mutation, object identity and general link races remain open for SEC4.

## SEC4a — protect namespace anchors

Path mutation checks reject the container root and mounted volume roots
for confined processes, after virtual path resolution. The metadata
mutation path also uses the existing authorization check. Regression
coverage includes root aliases, bounded symbolic link cycles, ordinary
hard links and host-side root verification. This is not a full concurrent
path-walk proof: SEC4b must bind authorization and mutation to stable inode
identities, audit overlay and volume boundaries, and add adversarial SMP
race tests before claiming containment.

## SEC5a — processes and terminals

Scope group signals to the caller's container, authorize explicit PTY
selection with a held master or existing console, and prevent inherited
TTY sentinels from reopening closed or redirected descriptors. Guest
regressions exercise a closed PTY master, process groups and child wait.
Full terminal lifecycle, host-delegated descriptors and container-wide
termination across independent sessions need further review.

## SEC6a — shared memory

SHM segments carry their creator container and address-space identity;
foreign grants and maps are rejected. Owner references can be released only
once, and the final address-space destructor releases abandoned ownership.
Allocation/map failures release partial resources; partial SHM unmap is
rejected until reference-safe region splitting is implemented. Reserved
segment pages are bounded at creation. Tests cover quota rejection, repeated
free, partial unmap and survival of an existing mapping. Full aggregate
memory accounting and concurrent fault/IPC stress remain pending.

## SEC7a — network identity

UDP binds in a container with an assigned address cannot select a foreign
alias or host address. Shared-network containers retain host-address access
but cannot bind foreign aliases. Local UDP source selection uses the network
registry instead of acquiring PROCS under NET. IPv4 literal parsing requires
four components. QEMU regression exercises two live IP aliases and an allowed
own-address bind. Default egress policy, shared network exposure, descriptor
transfer, connection teardown and private-network stress remain pending.

## SEC8a — aggregate resource admission

Count resident user pages across distinct address spaces in a container,
plus conservative SHM reservation charges. Check growth, page faults,
new images, fork and exec under PROCS. Bound tasks to 64 per container,
including threads and zombies; carry remaining CPU budget to new tasks and
remove the scheduler fallback that ignored exhausted budgets. QEMU test
checks that two descendants cannot independently consume the same memory
budget. Lazy reservations, transient loader allocations, kernel heap,
page-table overhead, disk quotas, SMP CPU overshoot and default limits are
not yet a complete resource isolation contract.

## SEC9a — device permission classes

Explicitly classify host device and administrative syscalls and enforce
host-only access independently of the native allowlist. Deny writes to the
global diagnostic descriptor even if inherited by a confined process, and
do not invoke the host panic-dump hook from a confined exit. Container
stdout/stderr and the file used by socker logs remain available. Synthetic
Linux /dev/null, /dev/zero and random devices are not hardware delegation.
No physical GPU, audio, input, display, raw disk or Wi-Fi grants are exposed:
per-object ownership, device lifecycle, DMA/IOMMU and driver isolation must
be designed before enabling such grants. QEMU checks inherited log denial.

## SEC10a — host OCI import budgets

Use descriptor-relative, no-follow opens for the local OCI layout. Reject
special input files, sparse tar entries and excessive metadata, path depth,
layer count, total compressed/expanded data, entries and link processing.
Unit regressions use reduced limits, symlinked layout components and a FIFO;
failed imports must not publish the destination. This does not authenticate
images, sandbox the Python process or validate the guest installer against
malicious hand-written manifests. Those remain distinct trust boundaries.

## SEC11a — adversarial regression corpus

The security QEMU filter includes 128 reproducible syscall/pointer/path
mutations and a deterministic corpus of valid and malformed native and
Linux ELF fixtures (16 invalid and 2 valid). Each malformed executable must
fail, valid controls must run, and the disposable guest must remain alive.
This is a bounded fuzz-style smoke test, not coverage-guided fuzzing; longer
instrumented parser campaigns and concurrent SMP fuzzing remain pending.

## SEC12a — integrated CI gate

Run a dedicated qemu-socker-security CI job on PRs, pushes and schedules,
with all Socker functional and security checks plus host OCI regressions.
The integrated guest case keeps A alive with a private file and SHM
segment, runs B against that namespace, checks a marked Linux executable
with permitted identity and denied global operations, and verifies both
container files and a host marker remain distinct. Retain guest logs even
on failure. Configure branch protection to require this job after it is
available; the workflow alone does not configure branch protection.

This is a release-blocking candidate suite, not a certification. Do not
claim adversarial isolation until CI is green and the open race, device,
resource, network and importer findings are resolved.

## SEC16 — bounded futex state

Use the process state under PROCS as the sole futex wait registry. Timeouts,
exit and state transitions no longer leave auxiliary heap entries; wake
matches only the live address-space/address pair and respects its count.
Wake order is not guaranteed. The existing confined fuzz guest checks
repeated timeout and wake-after-timeout. SMP and normal thread regressions
remain required; this is not a full scheduler or resource-accounting proof.

## SEC24a — SMP isolation regressions

A mandatory QEMU matrix exercises 2, 4 and 8 vCPUs. The guest verifies the
observed CPU count and starts four confined threads together; each performs
32 timed futex waits and wake-after-timeout checks, and creates, writes,
reads and closes a private pipe in the shared descriptor table. The host
requires all joins and completion markers and preserves per-matrix logs.
This is a bounded concurrent regression, not exhaustive race detection or
a guarantee that workers ran simultaneously on separate physical cores.

## SEC25a — reproducible syscall boundary corpus

The confined fuzz guest accepts a nonzero hexadecimal seed and reports it
before execution and after all 128 cases. CI requires completion for three
fixed seeds, with exact negative errno checks for bad pointers, invalid
UTF-8, oversized paths and invalid stat copyout, plus a positive file-data
control. Existing malformed ELF corpus and futex regressions remain active.
This adds deterministic black-box boundary instrumentation, not compiler
coverage, sanitizers or a coverage-guided kernel fuzzer.
