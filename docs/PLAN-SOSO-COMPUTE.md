# Soso Compute — roadmap and tracking

Date: 2026-12-18. Status: proposed; implementation not started.
Target: native heterogeneous scientific computation on Soso, initially dense FP64 GEMM using CPU and low-precision NVIDIA Tensor Cores.

## Motivation and scope

Investigate Ozaki Scheme II (modular arithmetic and Chinese remainder reconstruction) to exploit low-precision GPU throughput for double-precision matrix products. Research reference: https://arxiv.org/abs/2609.37693 (verify publication version, implementation availability and licensing before importing code). NVIDIA cuBLAS FP64 emulation documentation is a separate baseline. Reported speedups are research results on specific hardware and workloads, not Soso performance guarantees. This is not a general replacement for IEEE 754 scalar arithmetic, nor an automatic acceleration of all simulations.

First target DGEMM, then reusable INT8/FP8/FP4 kernels for other workloads. FP6 and other architectures are exploratory. Keep filesystem, container and scheduler work independent.

## Architecture

- New userspace Rust crate `crates/soso-compute`, host-testable and compatible with Soso's no_std/alloc environment where feasible. Kernel remains responsible for allocation, isolation, synchronization and validated submission, not numerical policy.
- API: checked dimensions, strides, transpose, alpha/beta, workspace bounds and explicit precision policy; document aliasing and zero-sized operands. Start with a minimal dense row-major API, then add BLAS-compatible adapters.
- CPU reference backend, optional SIMD backend with runtime feature checks, external Linux CUDA benchmark backend (not a native driver), and native backend via soso-gpu and the existing GPU ABI.
- Detect actual device, ISA, accumulator behavior, memory limits and available operations; never infer support from the Blackwell brand alone. Use allowlisted kernels initially, no arbitrary untrusted command streams.
- Select backend based on accuracy contract, dimensions, data range, memory footprint and measured total cost. Explicit backend override and telemetry; safe fallback or explicit error if policy cannot be met.
- SAL bindings via a versioned userspace API; container access only with explicit authorization and resource accounting. No implicit GPU privileges.

## Numerical contract

Modes:
1. Reference/strict: documented conventional FP64 semantics (including FMA/reduction order); accelerated path only if its advertised error/rounding contract is proven for the inputs. Do not equate exact integer reconstruction with correctly rounded arbitrary FP64 GEMM.
2. Controlled: documented error bound or explicitly requested tolerance; reject or fall back when bounds cannot be established.
3. Fast: opt-in approximate behavior, with metadata describing chosen scheme and limitations.

For modular scheme construction, prove pairwise coprimality, signed reconstruction range, accumulator exactness for every intermediate and reduction, safe scaling and overflow bounds for K and actual input range. Use sufficient CRT modulus product for the signed dot-product bound. Handle cancellation, large exponent spread, subnormals, signed zeros, NaN and infinity via documented policy/fallback. No silent loss of accuracy. Test alpha/beta and nontrivial layouts independently.

## Roadmap / live tracker

States: TODO, WIP, CODE (implementation and tests committed, not yet validated), HOST PASS, QEMU PASS, HW PASS, BLOCKED. Evidence is cumulative and must identify commit, device and test command; no hardware claim from mocks.

| ID | Deliverable | Priority | State | Acceptance / evidence required |
|---|---|---|---|---|
| HPC0 | Roadmap and tracking | High | CODE | This document in draft PR |
| HPC1 | Crate and checked DGEMM API | High | TODO | Build on host and target; dimension, stride, overflow, empty matrix tests |
| HPC2 | CPU FP64 reference and optional SIMD | High | TODO | Known results, transpose/alpha/beta, random differential tests, feature dispatch |
| HPC3 | Integer modular arithmetic and CRT reference | High | TODO | Coprime validation, signed reconstruction, checked arithmetic, exhaustive small cases |
| HPC4 | Ozaki II scaling, scheme bounds and precision policy | High | TODO | Differential tests against independent high-precision oracle; adversarial exponent/cancellation cases; safe fallback |
| HPC5 | External CUDA/cuBLAS baseline and benchmark harness | High | TODO | Reproducible host commands; native FP64 vs emulated; report numerical error and end-to-end timing |
| HPC6 | Native GPU capability discovery and submission audit | High | TODO | Audit existing soso-gpu ABI, GB205 revalidation, supported ISA/accumulator microtests; QEMU mocks not hardware evidence |
| HPC7 | Native INT8 GEMM | High | TODO | Kernel correctness, exact bounded accumulation, tiling, synchronization, hardware evidence |
| HPC8 | Native FP8 GEMM | High | TODO | Format-specific encoding and accumulator tests, real hardware correctness |
| HPC9 | Native FP4 GEMM | High | TODO | Packing, scaling, accumulator and boundary tests, real hardware correctness |
| HPC10 | Ozaki GPU integration and backend selection | High | TODO | Bounded reconstruction, workspace limits, fallback, measured crossover and end-to-end correctness |
| HPC11 | Offline scheme optimizer | Medium | TODO | Reproduce documented feasible schemes; objective and constraints versioned; distinguish feasible from proven optimal |
| HPC12 | SAL integration | High | TODO | Native example and API tests, capability declaration and error propagation |
| HPC13 | Socker GPU isolation | Medium | TODO | Explicit permissions, memory quotas, DMA/address isolation, cleanup and negative cross-container tests |
| HPC14 | BLAS adapters and reuse in LLM | Medium | TODO | Document layout/ABI semantics; differential BLAS tests; independent LLM low-precision benchmarks |
| HPC15 | FP6 and other GPU architectures | Future | TODO | Capability and accuracy evidence per architecture |

Dependencies: HPC1–4 establish correctness before acceleration; HPC5 may proceed in parallel; HPC6 gates native kernels HPC7–9; HPC10 depends on relevant kernel and numerical gates; HPC11 is optional for first fixed schemes; HPC12 can start with CPU backend; HPC13 must not expose GPU to untrusted containers before isolation gates.

## Benchmark and test plan

- Host unit/property tests: checked sizes, invalid inputs, modular operations, CRT, scaling and overflow; compare to independent high-precision reference (host-only oracle dependency if needed).
- QEMU: ABI, userspace integration, fallback, allocation failures and mocked device capability; no performance or native Tensor Core claims.
- Hardware: first revalidate existing GB205 L6 path; test RTX 5070 Laptop if available, recording actual PCI ID, VRAM, firmware, driver, clock/power settings, compiler and commit. Data-center GPUs optional, not assumed accessible.
- Compare CPU FP64, GPU native FP64 and low-precision emulation where available, same inputs and accuracy policy. Matrix sizes 64–4096 initially, rectangular and odd sizes, then larger only within memory budget. Include warmups and repeated timings, median and spread; record transfer, packing, GEMM, reconstruction and end-to-end time separately. Record peak workspace, error metrics (absolute, relative and normwise; cancellation-aware), fallback rate and GFLOP/s based on original GEMM work.
- No fixed speedup acceptance before baseline. Require measured crossover and reproducible correctness before enabling automatic dispatch.

## Development and CI policy

Use one long-lived draft PR based on main. Add incremental, reviewable commits and tests to that branch; update tracker and evidence with each milestone. Use `[skip ci]` in every development commit to suppress normal push/pull_request workflows that honor GitHub skip directives. Do not change global Actions settings or weaken main branch protections. Other triggers (e.g. pull_request_target, scheduled or externally triggered jobs) may ignore skip directives; inspect workflows if they run. Avoid waiting for CI during implementation; run targeted local/host checks where possible and record exactly what was not run.

Before requesting merge: rebase against current main, resolve conflicts, add a final commit without skip directive (or use an approved manual workflow), run required host/QEMU CI and collect real hardware evidence for advertised native support. Keep unvalidated hardware features explicitly experimental or disabled. Never merge merely because the implementation is committed.

## Progress log

| Date | Milestone | Evidence / next action |
|---|---|---|
| 2026-12-18 | HPC0 | Initial roadmap. Next: HPC1 checked API and host tests. No code, tests or hardware validation performed yet. |

## Existing Soso infrastructure

See README and docs/L6-native-autonomy.md, docs/L6-H-cuda-hybrid.md, docs/hw-matrix.json. Existing native GPU path historically demonstrated VRAM/CE/SASS matvec on GB205; revalidation is open. Existing hybrid CUDA inference is not proof of DGEMM or Tensor Core access. Audit actual source before choosing ABI changes. GPL-2.0-only compatibility must be checked for any third-party code; do not copy research or CUDA implementation code without compatible terms.
