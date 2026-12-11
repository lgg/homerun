# HomeRun engineering rules

These rules apply to every change, including AI-generated code, tests, scripts, CI and documentation.

## Fix causes, not symptoms

- Prefer a simple, maintainable implementation using established platform and library APIs.
- Verify platform/API claims against primary documentation and the pinned dependency version before adding a workaround.
- Never use a comment to justify a defect, incorrect state, missing error handling, unnecessary complexity, or an unverified assumption.
- Comments explain non-obvious invariants, trade-offs, safety requirements and why a decision is necessary. Remove redundant narration after simplifying the code, not useful explanations.
- Compatibility exceptions must specify the supported version or real constraint, be narrowly scoped, and have a regression test. Record unresolved debt in an issue with an exit condition; do not pretend it is fixed.

## Errors and state

- An operation reports success only after its required effect is confirmed. Unknown, unavailable, partial and failed are distinct from empty, offline, stopped and successful.
- Handle expected idempotent errors by type or status. Do not blanket-ignore failures with empty catches, `Err(_)`, `let _ =`, `unwrap_or_default()`, or `|| true`.
- Cleanup after an already committed operation may be best-effort only if failures are observable and cannot hide failure of the required operation.
- Retain the last valid data with a visible stale/error state rather than silently presenting fabricated or empty results.
- Use typed errors and explicit state transitions instead of parsing arbitrary error strings where a structured contract is available.

## Concurrency, persistence and resource use

- Do not hold shared locks across network calls, waits, or unrelated work. Keep necessary transaction ordering explicit.
- Move blocking filesystem, process and platform operations off async/UI workers. Bound retries, use backoff and cancellation, and avoid overlapping polling or unbounded background tasks.
- Stop and join owned work cooperatively. Never use a forced process exit merely to hide a stuck task.
- Persist changes with a shared safe replacement mechanism, preserve the previous valid state on pre-commit failure, and test interrupted/failing operations.
- Do not report a stopped runner until its exit or absence is confirmed. Keep supervision when termination is uncertain.

## Tests and releases

- Reproduce a defect with a regression test, including negative paths, before calling it fixed. Test behavior, not comments.
- Never edit a test to accept incorrect behavior just to obtain a green CI result. Never suppress checks, warnings, or failures to ship.
- Review all changed comments together with the surrounding implementation, and check nearby call sites and tests.
- Complete the code and tests before running the final CI; use standard GitHub-hosted runners for this public repository.
- Keep all version manifests and lockfiles synchronized. Publish only after required quality gates and every release artifact pass.
- Report actual validation results and unresolved blockers; never claim an unverified release or exhaustive audit.

See [CONTRIBUTING.md](CONTRIBUTING.md) and the pull request checklist.

## Cross-path reliability review

- Audit every equivalent path (native, reattached and container runners; startup, shutdown and recovery; local and remote scans), not just the line cited in a finding.
- Keep confirmed absence, failed inspection, partial data and successful completion separate. Never replace a complete saved snapshot with a partial one or a failed load with empty defaults.
- Bound event queues and coalesce refresh signals; background reads must not block input processing.
- Store credentials in a platform credential store. Migrate legacy secrets only after secure storage succeeds; never silently fall back to plaintext.
- Add negative-path tests for each affected variant. During a multi-pass audit, keep CI and releases deferred until the maintainer explicitly authorizes final validation.

- Ensure streaming producers have bounded queues, backpressure and disconnect cancellation. Reject duplicate operations that would race to overwrite the same snapshot.
- Treat authentication failures and unsupported credentials explicitly; do not retry permanent authorization failures as if they were pending.
- Verify permissions at the resource actually being accessed, not only its parent object's metadata.

- Check process ownership and identity before termination; never kill a process or container based solely on a name or an unverified PID.
- Acquire exclusive daemon ownership before restoring or modifying runner state. Do not equate desired-running intent with confirmed process absence.
- Keep TUI input responsive during explicit operations as well as periodic refreshes. Validate individual group results and distinguish accepted requests from completed operations.

- Authentication is a single authoritative state: never cache or republish a stale token after logout, and bind device polling to the issued code and generation. A delayed 401 must not invalidate a newer credential.
- Check filesystem metadata errors explicitly; a missing file is not the same as denied access. Reject incomplete scans before persisting a snapshot.

- Once a durable state-changing operation is admitted, its ownership must survive a disconnected HTTP client; release reservations on all terminal paths. Bound concurrent mutations.
- API shutdown and OS signals must share the same lifecycle admission barrier. Cancellation and durable commit must have an explicit linearization point.

- Shutdown must drain already-admitted durable mutations and scan commits before releasing process ownership. Remote named-pipe clients are not admitted to the local daemon IPC endpoint.

- Bound cache memory by both entry count and item size. Scope private cached data to the credential and repository, and do not cache error responses as successful data.
- Log parsing must preserve UTF-8 and meaningful whitespace. A missing result must not hide a failed upstream request or malformed response.
- Match GitHub jobs by confirmed runner identity and job name rather than a name-only fallback. Download large archives incrementally with limits rather than buffering entire archives in memory.

- Close mutation admission before shutdown, allow already admitted work to finish, and reopen only when a failed shutdown leaves the daemon running. Never leave an unmonitored failed stop represented as an endlessly pending operation.
- Acquire daemon instance ownership before rotating logs; use a bounded, ordered logging pipeline, preserve diagnostic fields, and report dropped events or failed writes without recursive logging.
- After an external credential write has committed, distinguish successful authentication from legacy-file cleanup failures instead of reporting a false rollback.

- Release runner allocation is platform-scoped. Retry every cancelled platform run without restarting successful platforms; never duplicate queued or running work. Preserve immutable release tags and reuse verified artifacts from the same commit.
