# Audit remediation tracker — #50–#56

Status: **in progress; do not merge or publish yet**.

Base: `8289bd9294b67b77b6df95ac1b7cb36ae977b275`.
Working branch: `audit/fix-50-56`.

All 52 original acceptance items remain open in their Issues. This tracker records implementation activity, not verified completion. No intermediate CI, PR, release or tag changes have been requested. The current execution environment has no Cargo/Rust compiler and direct GitHub git access failed; source edits were committed using the GitHub API. Rust/TypeScript tests and Cargo lockfile resolution remain unverified. Do not waive tests, formatting, clippy, coverage or security gates.

- **Implemented, unverified**: the main code change and regression cases are present, but not executed.
- **Partial**: some changes are present; outstanding acceptance work is explicitly listed.
- **Open**: no targeted implementation yet; see original issue for all requirements.

## [Issue #50](https://github.com/lgg/homerun/issues/50)

- [ ] **50.1 — High — expired artifacts** — Implemented, unverified. Recovery now searches retained nonempty artifacts for the exact release, otherwise dispatches the missing platform. Python regression cases added; run them and validate real workflow contracts.
- [ ] **50.2 — High — incomplete GitHub job correlation** — Open. Complete the original acceptance criteria.
- [ ] **50.3 — Medium — redundant recovery runs** — Implemented, unverified. Recovery scans eligible earlier successes and preserves active runs. Regression cases added; not executed.
- [ ] **50.4 — Medium — cross-version publication race** — Implemented, unverified. Global publication concurrency and final Latest recheck added. Validate concurrent releases and pending-run cancellation behavior.
- [ ] **50.5 — Medium — service API test integrity** — Open. Complete the original acceptance criteria.

## [Issue #51](https://github.com/lgg/homerun/issues/51)

- [ ] **51.1 — High — macOS service install is not transactional** — Open. Complete the original acceptance criteria.
- [ ] **51.2 — High — legacy scan endpoints bypass admission and cancellation** — Implemented, unverified. Legacy local/remote scans share registered admission, cancellation and cleanup. Added cancellation/conflict regression; not executed.
- [ ] **51.3 — Medium — runner archive validation stops at compressed size** — Partial. ZIP expanded-byte/entry bounds, path checks, SHA-256 metadata verification, cache marker migration and tar deadline added. Still need tar expanded-byte/entry bounds and bounded ZIP extraction time; test real official archives and old-cache migration.
- [ ] **51.4 — Medium — partial log writes corrupt record framing** — Partial. Complete record serialization, interrupted-tail repair and rollback with writable files on Windows. Added incomplete-tail regression. Still need deterministic injected partial-write failure coverage.
- [ ] **51.5 — Low — test temporary directory leakage** — Implemented, unverified. Temporary directory retained by test manager clones; added lifetime regression. Run and check detached worker lifetime.

## [Issue #52](https://github.com/lgg/homerun/issues/52)

- [ ] **52.1 — High — step logs can be associated with the wrong job or step** — Open. Complete the original acceptance criteria.
- [ ] **52.2 — Medium — nested log groups lose data** — Implemented, unverified. Nested groups retain outer content; parser regressions added. Step identity itself remains item 1.
- [ ] **52.3 — Medium — authentication failures misclassified as unauthorized** — Open. Complete the original acceptance criteria.
- [ ] **52.4 — Medium — device-flow expiry contract is inconsistent** — Partial. Effective expiry returned and deadline checked after validation. Added expiry cap regression; controlled-time in-flight tests still needed.
- [ ] **52.5 — Medium — preferences persistence test does not verify persistence** — Implemented, unverified. Disk roundtrip, live state and failed-write regression added; run tests.

## [Issue #53](https://github.com/lgg/homerun/issues/53)

- [ ] **53.1 — High — desktop can unlink a live daemon socket** — Partial. Desktop no longer unlinks live socket; lifecycle lock and conservative endpoint detection added. Need delayed-health, concurrent commands and Windows busy/denied tests.
- [ ] **53.2 — High — failed initial settings read can overwrite existing preferences** — Implemented, unverified. Failed initial GET blocks edits; retry and field-scoped PATCH prevent unrelated preference overwrite. Frontend and API regression tests added; run tests.
- [ ] **53.3 — Medium — failed logout displays unauthenticated state without confirmation** — Partial. Logout errors preserve confirmed state and reconcile; polling fenced during mutations. Regression for failed logout/reconciliation added. Need confirmed-still-authenticated and concurrent-operation tests.
- [ ] **53.4 — Medium — native window transitions can hide the only visible window and report success** — Open. Complete the original acceptance criteria.
- [ ] **53.5 — Medium — tray panel placement ignores actual monitor work area** — Open. Complete the original acceptance criteria.
- [ ] **53.6 — Medium — IPC request and startup deadlines do not cover the whole operation** — Partial. Bounded request/header deadlines, absolute startup budget and strict shutdown parsing. Need stalled transport/body and unknown-outcome regressions.

## [Issue #54](https://github.com/lgg/homerun/issues/54)

- [ ] **54.1 — High — Docker runner reports Online before registration/readiness** — Open. Complete the original acceptance criteria.
- [ ] **54.2 — High — recovery can lose an immediate subsequent exit** — Partial. Recovery ownership handoff and intent/state recheck after reservation. Added ownership regression; deterministic immediate exit and explicit stop interleavings still needed.
- [ ] **54.3 — High — native process termination can leave non-runner descendants alive** — Open. Complete the original acceptance criteria.
- [ ] **54.4 — High — native configuration/removal scripts lack bounded lifecycle** — Open. Complete the original acceptance criteria.
- [ ] **54.5 — Medium — one native restore error aborts the entire daemon startup** — Partial. Native restore reports per-runner errors and continues. Need mixed-result restore and ownership/termination tests.
- [ ] **54.6 — Medium — Docker log demultiplexer stops permanently on stream or single-channel failure** — Open. Complete the original acceptance criteria.
- [ ] **54.7 — Medium — TUI auth state is never refreshed during normal polling** — Partial. TUI polls auth state and distinguishes unknown from unauthenticated; stale polling aborted on login completion. Header regression updated; external login/logout and reconnect integration tests still needed.
- [ ] **54.8 — Medium — TUI WebSocket never reconnects** — Partial. Single cancellable websocket retry loop, bounded exponential delay, refresh on reconnect. Backoff unit test added; disconnect/reconnect integration tests still needed.

## [Issue #55](https://github.com/lgg/homerun/issues/55)

- [ ] **55.1 — High — Windows IPC is not isolated per user** — Open. Complete the original acceptance criteria.
- [ ] **55.2 — Medium — deleted runner log buffers are retained indefinitely** — Open. Complete the original acceptance criteria.
- [ ] **55.3 — Medium — runner log memory is bounded by count, not bytes** — Open. Complete the original acceptance criteria.
- [ ] **55.4 — High — history conflates distinct jobs and can report the wrong newest result** — Open. Complete the original acceptance criteria.
- [ ] **55.5 — Medium — history write failure leaves acknowledged memory-only completion records** — Open. Complete the original acceptance criteria.
- [ ] **55.6 — Medium — group deletion and scaling are not serialized together** — Open. Complete the original acceptance criteria.
- [ ] **55.7 — Medium — frontend displays unavailable metrics as zero or stale values** — Open. Complete the original acceptance criteria.
- [ ] **55.8 — Medium — rerun tracking is per history row rather than run/attempt** — Open. Complete the original acceptance criteria.
- [ ] **55.9 — Low — expanded history rows use array indexes instead of stable identity** — Open. Complete the original acceptance criteria.

## [Issue #56](https://github.com/lgg/homerun/issues/56)

- [ ] **56.1 — High — known vulnerable ZIP dependency** — Partial. ZIP 9.0.0 selected; direct dependency/lockfile changed using registry metadata, bounded extraction and regression added. Cargo resolution, build and advisory scans not run.
- [ ] **56.2 — Medium — vulnerable TLS verification dependency** — Partial. rustls-webpki 0.103.16 selected using verified registry checksum and compatible dependency metadata. Cargo and active TLS path validation remain.
- [ ] **56.3 — Medium — missing Rust dependency advisory gate** — Open. Complete the original acceptance criteria.
- [ ] **56.4 — Medium — mutable build and release action references** — Open. Complete the original acceptance criteria.
- [ ] **56.5 — Medium — Docker floating image tags can regress or disagree** — Open. Complete the original acceptance criteria.
- [ ] **56.6 — High — secret-bearing Docker environment is persisted and returned as ordinary config** — Open. Complete the original acceptance criteria.
- [ ] **56.7 — Medium — container runner architecture follows application host, not Docker image** — Open. Complete the original acceptance criteria.
- [ ] **56.8 — Medium — private-registry pull does not use Docker login credentials** — Partial. Private-registry pre-pull requirement explicitly documented and surfaced on pull errors. Need mocked Docker success/error regression.
- [ ] **56.9 — High — first-time development setup creates an invalid configuration** — Partial. Removed invalid first-time config creation from setup. Daemon initializes its schema; existing configuration untouched. Need fresh-home and existing-settings regression.
- [ ] **56.10 — Medium — documented source build prerequisites contradict resolved dependencies** — Partial. Setup uses locked Cargo and npm ci. Accurate prerequisites/MSRV and documentation remain.
- [ ] **56.11 — Medium — coverage reporting excludes major application areas and has no enforced floor** — Partial. Frontend coverage scope expanded to shipped TS/TSX; native bridge coverage, measured baseline and thresholds remain.
- [ ] **56.12 — Medium — native credential persistence is replaced by a no-op in unit tests** — Open. Complete the original acceptance criteria.
- [ ] **56.13 — Medium — release artifacts lack packaged-runtime acceptance checks** — Open. Complete the original acceptance criteria.
- [ ] **56.14 — Medium — runner update check reports a global cache version, not installed runner versions** — Open. Complete the original acceptance criteria.

## Remaining work order

1. Close the security boundary and secret-handling gaps: Windows per-user IPC/DACL, container credentials, dependency audits, trusted action revisions, complete archive extraction safeguards.
2. Finish process and service lifecycle, Docker readiness/telemetry, group synchronization, bounded runner log storage, stable GitHub job/step/history identities and durable history.
3. Finish desktop windows/tray/metrics/history UX, typed auth errors, keychain contracts, image architecture and update checks.
4. Finish package smoke checks, build prerequisites, measured coverage and all deterministic regressions. Reconcile this tracker with every original issue.
5. Validate complete branch with local tests and formatting where available, then use one final CI cycle per the repository policy. Merge only after required checks pass; close Issues only after their acceptance criteria are met. Preserve immutable v0.12.15.

No actual coverage percentage is asserted.
