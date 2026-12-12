# Audit remediation tracker — #50–#56

Status: **in progress; do not merge or publish yet**. 14 implemented/unverified, 38 partial, 0 open; 0 verified complete.

Base: `8289bd9294b67b77b6df95ac1b7cb36ae977b275`.
Working branch: `audit/fix-50-56`.

All 52 original acceptance items remain open in their Issues. This tracker records implementation activity, not verified completion. No intermediate CI, PR, release or tag changes have been requested. The current execution environment has no Cargo/Rust compiler and direct GitHub git access failed; source edits were committed using the GitHub API. Rust/TypeScript tests and Cargo lockfile resolution remain unverified. Do not waive tests, formatting, clippy, coverage or security gates.

- **Implemented, unverified**: the main code change and regression cases are present, but not executed.
- **Partial**: some changes are present; outstanding acceptance work is explicitly listed.
- **Open**: no targeted implementation yet; see original issue for all requirements.

## [Issue #50](https://github.com/lgg/homerun/issues/50)

- [ ] **50.1 — High — expired artifacts** — Implemented, unverified. Recovery now searches retained nonempty artifacts for the exact release, otherwise dispatches the missing platform. Python regression cases added; run them and validate real workflow contracts.
- [ ] **50.2 — High — incomplete GitHub job correlation** — Partial. Bounded run/job pagination, request/time budget, runner/name/status/time correlation and ambiguity rejection. Add mocked pagination and historical lookup integration; refine query window for large repositories.
- [ ] **50.3 — Medium — redundant recovery runs** — Implemented, unverified. Recovery scans eligible earlier successes and preserves active runs. Regression cases added; not executed.
- [ ] **50.4 — Medium — cross-version publication race** — Implemented, unverified. Global publication concurrency and final Latest recheck added. Validate concurrent releases and pending-run cancellation behavior.
- [ ] **50.5 — Medium — service API test integrity** — Implemented, unverified. Injected service controller and per-AppState fake exercise failure, postcondition and shared serialization without mutating host services.

## [Issue #51](https://github.com/lgg/homerun/issues/51)

- [ ] **51.1 — High — macOS service install is not transactional** — Partial. Transactional LaunchAgent installation snapshots prior plist and rolls back failed load after checking/unloading candidate; refuses conflicting loaded configuration and handles loaded service without plist. Regression tests added; native launchd verification and self-unload lifecycle remain.
- [ ] **51.2 — High — legacy scan endpoints bypass admission and cancellation** — Implemented, unverified. Legacy local/remote scans share registered admission, cancellation and cleanup. Added cancellation/conflict regression; not executed.
- [ ] **51.3 — Medium — runner archive validation stops at compressed size** — Partial. ZIP expanded-byte/entry bounds, path checks, SHA-256 metadata verification, cache marker migration and tar deadline added. ZIP parsing and extraction now also check a cooperative absolute deadline; malformed/expired fixtures added. Tar now uses a bounded in-process decoder, raw extension preflight, file/entry/deadline limits and rejects links/special entries and unsafe paths. Added tar expansion/entry and legacy-marker regressions. Real official archive compatibility (including link policy) and lockfile compilation remain to verify.
- [ ] **51.4 — Medium — partial log writes corrupt record framing** — Implemented, unverified. Complete record serialization, interrupted-tail repair, rollback and seek restoration on partial write. Added injected partial-write regression against real temporary file, alongside interrupted-tail test. Native Windows execution remains.
- [ ] **51.5 — Low — test temporary directory leakage** — Implemented, unverified. Temporary directory ownership retained by test manager clones, including runner unit-test helper. Lifetime regression added.

## [Issue #52](https://github.com/lgg/homerun/issues/52)

- [ ] **52.1 — High — step logs can be associated with the wrong job or step** — Partial. Job start identity binds watcher and step logs; recheck current job, reject duplicate step names and ambiguous sections. Add worker-file timestamp/identity checks and concurrent transition tests.
- [ ] **52.2 — Medium — nested log groups lose data** — Implemented, unverified. Nested groups retain outer content; parser regressions added. Step identity itself remains item 1.
- [ ] **52.3 — Medium — authentication failures misclassified as unauthorized** — Partial. Typed failures distinguish invalid credentials, denial, expiry, supersession, upstream failure, storage and timeout. Deterministic PAT/storage tests added; device-flow transport fixtures and all status contracts still need execution.
- [ ] **52.4 — Medium — device-flow expiry contract is inconsistent** — Partial. Effective expiry returned and deadline checked after validation. Added expiry cap regression; controlled-time in-flight tests still needed.
- [ ] **52.5 — Medium — preferences persistence test does not verify persistence** — Implemented, unverified. Disk roundtrip, live state and failed-write regression added; run tests.

## [Issue #53](https://github.com/lgg/homerun/issues/53)

- [ ] **53.1 — High — desktop can unlink a live daemon socket** — Partial. Desktop and TUI no longer unlink live sockets; conservative endpoint detection, lifecycle lock and bounded waits. Need delayed-health, concurrent commands and Windows busy/denied tests.
- [ ] **53.2 — High — failed initial settings read can overwrite existing preferences** — Implemented, unverified. Failed initial GET blocks edits; retry and field-scoped PATCH prevent unrelated preference overwrite. Frontend and API regression tests added; run tests.
- [ ] **53.3 — Medium — failed logout displays unauthenticated state without confirmation** — Partial. Logout errors preserve confirmed state and reconcile; polling fenced during mutations. Regression for failed logout/reconciliation added. Need confirmed-still-authenticated and concurrent-operation tests.
- [ ] **53.4 — Medium — native window transitions can hide the only visible window and report success** — Implemented, unverified. Activate and verify target window before hiding source; recreate missing main window and propagate hide errors. Injected transition failure regression added.
- [ ] **53.5 — Medium — tray panel placement ignores actual monitor work area** — Partial. Monitor under tray point, physical work-area origin and monitor scale used for clamped placement; negative-coordinate tests added. Native mixed-DPI and side-taskbar verification remains.
- [ ] **53.6 — Medium — IPC request and startup deadlines do not cover the whole operation** — Partial. Bounded request/header deadlines, absolute startup budget and strict shutdown parsing. Need stalled transport/body and unknown-outcome regressions.

## [Issue #54](https://github.com/lgg/homerun/issues/54)

- [ ] **54.1 — High — Docker runner reports Online before registration/readiness** — Partial. Docker registration runs in a bounded helper; successful removal precedes token-free runtime start. Wait for listening readiness, remove failed startup; native readiness and Docker integration tests remain.
- [ ] **54.2 — High — recovery can lose an immediate subsequent exit** — Partial. Recovery ownership handoff and intent/state recheck after reservation. Added ownership regression; deterministic immediate exit and explicit stop interleavings still needed.
- [ ] **54.3 — High — native process termination can leave non-runner descendants alive** — Partial. Linux monitor now preserves the unreaped child as a group-ID anchor, checks actual session/group membership, and escalates after root exit before reporting termination; isolated early-root-exit and TERM-resistant descendant regression added. Session-escaping descendants, macOS, Windows Job Objects, reattached runners and bounded configuration scripts still require owned-tree handling and native validation.
- [ ] **54.4 — High — native configuration/removal scripts lack bounded lifecycle** — Partial. Native configuration/removal scripts use deadlines, bounded output and explicit cleanup uncertainty; Docker helper bounded. Add owned process-tree tracking and Windows descendant tests.
- [ ] **54.5 — Medium — one native restore error aborts the entire daemon startup** — Partial. Native restore reports per-runner errors and continues. Need mixed-result restore and ownership/termination tests.
- [ ] **54.6 — Medium — Docker log demultiplexer stops permanently on stream or single-channel failure** — Partial. Independent cancellable channel streams, timestamp cursor with equal-timestamp replay prefix, capped reconnect backoff and explicit daemon diagnostics added. Unit regressions cover cursor, retry and channel cancellation. Real interrupted Docker stream tests, rotation/clock-discontinuity behavior and structured telemetry visibility remain.
- [ ] **54.7 — Medium — TUI auth state is never refreshed during normal polling** — Partial. TUI polls auth state and distinguishes unknown from unauthenticated; stale polling aborted on login completion. Header regression updated; external login/logout and reconnect integration tests still needed.
- [ ] **54.8 — Medium — TUI WebSocket never reconnects** — Partial. Single cancellable websocket retry loop, bounded exponential delay, refresh on reconnect. Backoff unit test added; disconnect/reconnect integration tests still needed.

## [Issue #55](https://github.com/lgg/homerun/issues/55)

- [ ] **55.1 — High — Windows IPC is not isolated per user** — Partial. SID-scoped Windows pipe names, protected per-user DACL on every instance, shared discovery by daemon/TUI/desktop. Need Windows compilation, separate-user ACL and endpoint authentication tests.
- [ ] **55.2 — Medium — deleted runner log buffers are retained indefinitely** — Implemented, unverified. Deleted runner buffers pruned; late callbacks rejected under runner guard; missing runner log endpoints return not-found. Regression added.
- [ ] **55.3 — Medium — runner log memory is bounded by count, not bytes** — Partial. Bounded stdout/stderr lines, total byte/count budget and per-runner cap; truncated frames do not parse job events. Windows diagnostic tail now discards oversized lines through their newline with a persistent cursor; added forged-suffix regression. Native log rotation/stress verification remains.
- [ ] **55.4 — High — history conflates distinct jobs and can report the wrong newest result** — Partial. Distinct actual job IDs preserved; exact URL/start dedup only, completion-time ordering on load/append. Removed unsupported cross-runner rerun guessing. Regression cases added; verified attempt-linking and legacy annotations still need review.
- [ ] **55.5 — Medium — history write failure leaves acknowledged memory-only completion records** — Partial. Unified history recording, dirty persistence retry and deletion synchronization; injected write-failure/retry/deletion regression. Shutdown now retries dirty history and refuses graceful exit on persistent failure, reopening admission/recovery. Tests assert retry failures stay dirty. Crash durability and late service-mode producer synchronization remain.
- [ ] **55.6 — Medium — group deletion and scaling are not serialized together** — Partial. Per-group weak lock registry shared by scale/delete API, lock-isolation test. Individual membership/delete race and concurrent operation integration remain.
- [ ] **55.7 — Medium — frontend displays unavailable metrics as zero or stale values** — Partial. Dashboard and runner detail show unavailable rather than stale/zero metrics; sample time recorded. Audit other consumers and add component regressions.
- [ ] **55.8 — Medium — rerun tracking is per history row rather than run/attempt** — Partial. Canonical run URL deduplicates job rows, status includes actual attempt through daemon/Tauri, and UI waits for the requested or newer attempt before clearing queued state. Immediate reservation, confirmed-history orphan pruning and runner navigation fencing added. Hook regressions added; Daemon now reserves canonical repository/run identity, requires observed completed attempt, and fences duplicate/uncertain submissions across clients for 24 hours; tests cover reservation and retry. Wire contract and native/API integration remain unverified.
- [ ] **55.9 — Low — expanded history rows use array indexes instead of stable identity** — Implemented, unverified. Expanded rows keyed by runner/start/job number; reset on runner switch, prune deleted keys and cancel scroll timer. Stable identity regression added.

## [Issue #56](https://github.com/lgg/homerun/issues/56)

- [ ] **56.1 — High — known vulnerable ZIP dependency** — Partial. ZIP 9.0.0 selected; direct dependency/lockfile changed using registry metadata, bounded extraction and regression added. Cargo resolution, build and advisory scans not run.
- [ ] **56.2 — Medium — vulnerable TLS verification dependency** — Partial. rustls-webpki 0.103.16 selected using verified registry checksum and compatible dependency metadata. Cargo and active TLS path validation remain.
- [ ] **56.3 — Medium — missing Rust dependency advisory gate** — Partial. Linux quality gate installs pinned cargo-audit 0.23.0 with locked dependencies and scans both Rust lockfiles. Container image audit and actual advisory results remain.
- [ ] **56.4 — Medium — mutable build and release action references** — Partial. All external workflow/composite references pinned to exact commits resolved from their existing upstream refs; explicit toolchain/tool inputs retained; regression guard added to existing Python discovery. Review upstream transitive behavior and execute final validation; permissions unchanged pending release-write scope review.
- [ ] **56.5 — Medium — Docker floating image tags can regress or disagree** — Partial. Serialized publisher, trusted canonical tags, run-specific staging, immutable base digest and Rust provenance label, dual-architecture smoke gate, version-tag preservation and newest-tag-only floating promotion implemented. Offline regressions for interrupted publication and retries added; real GHCR/QEMU execution and forced-cancellation/first-publish recovery remain unverified. OCI has no atomic two-tag operation.
- [ ] **56.6 — High — secret-bearing Docker environment is persisted and returned as ordinary config** — Partial. Registration token confined to short-lived helper; runtime receives no registration credential, reserved environment overrides rejected. Secret references/storage/redaction for ordinary extra_env remain.
- [ ] **56.7 — Medium — container runner architecture follows application host, not Docker image** — Partial. Inspect actual Linux image architecture and immutable ID, use corresponding x64/arm64 cache, verify installed listener ELF architecture before launch; reject mismatches. Unit regressions added; real multi-architecture Docker and existing-runner migration verification remain.
- [ ] **56.8 — Medium — private-registry pull does not use Docker login credentials** — Partial. Private-registry pre-pull requirement explicitly documented and surfaced on pull errors. Need mocked Docker success/error regression.
- [ ] **56.9 — High — first-time development setup creates an invalid configuration** — Implemented, unverified. Removed invalid first-time config creation from setup. Daemon initializes its schema; existing configuration untouched. Added isolated fresh-home and existing-settings/permissions shell regressions with stubbed build/install commands; Three isolated setup regressions passed locally against exact GitHub blob contents; native startup remains to verify.
- [ ] **56.10 — Medium — documented source build prerequisites contradict resolved dependencies** — Partial. README now specifies stable Rust without unproven MSRV and Node 24 (CI major); locked builds/npm ci, setup checks Node/Cargo and only checks Xcode on macOS. Added isolated setup test for unsupported Node and locked build/install invocation; verify resolved prerequisites and actual clean build.
- [ ] **56.11 — Medium — coverage reporting excludes major application areas and has no enforced floor** — Partial. Frontend coverage scope expanded to shipped TS/TSX; native bridge coverage, measured baseline and thresholds remain.
- [ ] **56.12 — Medium — native credential persistence is replaced by a no-op in unit tests** — Partial. Per-manager fake credential store supports real roundtrip, failure injection and deletion; native opt-in synthetic credential contract added. Migration/locked-store and OS integration tests remain.
- [ ] **56.13 — Medium — release artifacts lack packaged-runtime acceptance checks** — Partial. Existing platform jobs now check packaged CLI/daemon versions, desktop resources, Windows portable/MSI/NSIS content and WebView2 presence, DEB prerequisite/AppImage extraction, and mounted DMG architecture/version/minimum OS metadata. Added offline package regression fixtures and compatibility/signing/checksum documentation. Real packaged jobs, actual installed GUI/daemon startup and minimum OS tests remain unverified.
- [ ] **56.14 — Medium — runner update check reports a global cache version, not installed runner versions** — Partial. API compares installed listener project metadata per runner, distinguishes legacy cache/latest/unknown and preserves installed data in offline response. Version-specific verified-cache fallback added on upstream lookup failure; fixtures cover mixed versions, missing metadata/cache, offline and exact-platform selection. Validate manifest against official archives, real auto-update and consumer compatibility; cache availability reporting is still legacy-only.

## Remaining work order

1. Complete Windows IPC verification, secret-reference storage/redaction, dependency and image audits, trusted action revisions, and archive expansion safeguards.
2. Finish transactional macOS service install, native process ownership, Docker readiness/log reconnect, group membership synchronization, Windows diagnostic log bounds, and GitHub job/step/history correlation and durability.
3. Finish run/attempt-scoped rerun tracking, remaining metrics consumers, UI regressions, auth/keychain contracts, image architecture and per-runner update checks.
4. Finish package smoke checks, build prerequisites, measured coverage and all deterministic regressions. Reconcile this tracker with every original issue.
5. Validate complete branch with local tests and formatting where available, then use one final CI cycle per the repository policy. Merge only after required checks pass; close Issues only after their acceptance criteria are met. Preserve immutable v0.12.15.

No actual coverage percentage is asserted.

## Continuation checkpoint

Starting revision: `e129ce22e82c1d9e3190476343564063a27a0b86` (12 implemented/unverified, 33 partial, 7 open). This continuation touched all seven previously open findings and added further implementation/test work on 51.3, 56.9 and 56.10. Only 56.9 moved from partial to implemented/unverified; the three isolated setup shell regressions passed locally using files whose Git blob IDs matched the branch. This is not a native daemon startup test. All other new regression suites remain unexecuted. The control review covered the changed source paths and release gates, not a complete independent whole-repository audit. Keep all original issue acceptance criteria open. No remote CI, release or image publication was triggered.
