## Summary

<!--
What does this PR do? Why is this change needed?
Keep it brief — 2-4 sentences or a short bullet list.
-->

## Changes

-
-

## Type of change

- [ ] Bug fix
- [ ] New feature
- [ ] Refactoring (no behavior change)
- [ ] Documentation
- [ ] CI / tooling
- [ ] Other: \_\_\_

## Testing

<!--
How did you test this? What should reviewers focus on?
-->

- [ ] `cargo test` passes
- [ ] `cargo clippy -- -D warnings` passes
- [ ] `cargo fmt --check` passes
- [ ] `tsc --noEmit` passes (if frontend changed)
- [ ] Tested manually: \_\_\_

## Related issues

Closes #

## Checklist

- [ ] Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/)
- [ ] New code has tests (or explain why not needed)
- [ ] Documentation updated if behavior changed
- [ ] Comments accurately explain the implementation; no comment is used to justify a removable workaround or a false guarantee
- [ ] Expected errors are handled narrowly; unexpected errors remain observable
- [ ] Failure, cancellation, timeout, persistence and recovery paths are tested where relevant
- [ ] No unnecessary polling, blocking UI/async calls, unchecked success or weakened tests/checks
- [ ] Any remaining debt has an issue and explicit exit condition, following [AGENTS.md](../AGENTS.md)
