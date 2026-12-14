# M01-07: proposed exploratory development work order

**Proposal only; no execution or risk acceptance is granted by this file.**
The development-profile amendment applies only after its separately authorized
integration. Actual work also requires maintainer authorization and documented
risk acceptance. This proposal does not waive mandatory gates or authorize
integration, release, dependency changes, downloads or paid services.

## Scope and environment

Specialist: Execution & Security, M01-07 / ADM-17. Baseline: commit
`272c2769fb58d41c9054654e96ace06d229109a9` plus the exact inventoried
uncommitted feature-worktree snapshot and its file hashes; record the actual
target revision and policy revisions before any execution. Limit ordinary
implementation, compile-error and test-error repairs to `crates/adm-core`
IPC, affected tests and corresponding work-order documentation. Changes to
protected tests, security boundaries, acceptance gates, dependency versions,
lockfiles and evidence controls require their applicable authorization and
independent review; ordinary fixes never weaken them. No model/provider calls.

Proposed runner: a separately provisioned, disposable Windows x64 VM with
network disabled and no host credentials, write-capable tokens, real user
data or writable host repository mapping. Its image and provisioning procedure
must first be authorized and validated; this proposal does not establish that
such an environment currently exists. Transfer a verified snapshot and an
approved pre-populated offline toolchain/cache via a controlled read-only input;
retain evidence in a separately protected output location. Guest data and
artifacts are untrusted and never automatically executed on the host. Reuse a
validated VM image and cached offline dependencies across attempts without
repeated manual sandbox setup. Reuse is contingent on verified isolation,
correct reset/cleanup and independently protected evidence. A worktree or VM
alone does not prove isolation.

Local read-only inspection found Rust `1.100.0`, Cargo `1.100.0`, a
`windows-sys 0.61.2` source cache and Windows SDK 10.0.26100 headers. Prior
M00-05 evidence records an MSVC x64 toolchain, but its present availability
and compatibility inside the proposed guest are unverified. `cl` was not
found on the current PATH. The guest needs Rust/Cargo 1.100.0, the MSVC x64
target, C++ compiler/linker, SDK and *all* Cargo.lock dependencies in an
approved offline cache. Cached `windows-sys` alone does not establish complete
offline readiness. Use only existing pinned dependency versions and features;
no installs or fetches in this proposal. Stop if the complete snapshot/cache
is unavailable rather than use the network or change versions.

## Proposed execution and limits

After the separate authorization and preflight, invoke from the snapshot root:

```powershell
cargo check --locked --offline -p adm-core --all-targets
cargo test --locked --offline -p adm-core -- --list
cargo test --locked --offline -p adm-core
```

Only isolated synthetic fixtures, synthetic keys and isolated Windows sessions
are allowed. Review every test for side effects before authorizing execution;
exclude or separately authorize any test outside this environment/scope, and
record exclusions as limitations, never as passes. List and run test counts;
zero discovered or executed required tests is not success. Multi-identity,
concurrency, crashes, ACL, namespace, stale handles, DPAPI and pipe integration
need separately scoped fixtures and evidence; current definitions are
insufficient for the final security gate.

Proposed maximum: **three cumulative execution attempts**, each a single
sequential batch of the above commands, with a **20-minute wall-clock limit**
per batch, and **two ordinary repair cycles**, at most **90 minutes total**
including diagnosis. An attempt is charged before its first process starts,
including setup failure; each additional compiler or test start counts toward
a maximum of **nine process starts**. No automatic retry, parallel attempts,
new environment or extension. VM provisioning, snapshot transfer and setup
are separate execution classes and require their own authorized budget; none
is granted here. Proposed maximum spend is **EUR 0**, including all services.
A coordinator-controlled durable ledger tracks every attempt, start, repair,
identity, timeout and remaining budget across sessions and restarts.

## Evidence, risks and stop conditions

Before each batch record exact candidate file hashes (including untracked
files), base and target commits, policy and protected-test hashes, environment
image and identity, OS, architecture, toolchain and cache provenance, rights,
network isolation, commands, budget and confirmed zero cost. Preserve original
stdout/stderr and native exit codes, discovered/executed/pass/fail/skip counts,
start/end times, timeout and descendant termination, input/output hashes,
failures and repairs in protected private evidence storage; publish sanitized
summaries only. Compare protected inputs and outputs before/after and record
cleanup or uncertainty. Guest-generated logs can be tampered with by build
scripts; independent capture is required before relying on evidence.

Rust build scripts and dependencies execute code; offline caches and the VM
do not prevent malicious local code, process escapes, resource exhaustion or
tampering with guest logs. Namespace, session and access-control tests can
affect other processes unless the guest is isolated. The maintainer must
explicitly accept actual residual risks before execution. STOP on unknown or
exhausted budget/cost, unavailable or unexpected dependencies/toolchains,
network or permission deviation, secret exposure, unexpected external effects,
identity/session drift, unsafe ACL or object pairing, uncertain cleanup or
process termination, protected-input changes, security-critical discrepancy,
or inability to capture trustworthy evidence. Reconcile uncertain effects
before any retry. No retries after security-critical or ambiguous effects.

Exploratory success is not mandatory candidate validation. Independent review,
actual final-candidate and target validation, human acceptance and separate
integration authorization remain required.
