# Updating GitHub Actions dependencies

External action references in workflows and local composite actions must be full commit SHAs. The trailing comment records the upstream release or branch used to select the SHA, not an executable ref.

For each intentional update, resolve the upstream release/tag to its commit in the canonical repository; inspect the upstream diff, action inputs, runtime requirements, transitive downloads and permission needs. Update all affected references together, retaining explicit toolchain/tool inputs. Run the existing Python regression suite and the appropriate final CI/release checks before merging. Do not change published release tags or bypass required checks. Keep workflow permissions scoped to the jobs that require them.

The repository regression guard covers conventional line-form YAML uses declarations; it is not a substitute for workflow review or a GitHub enforcement policy.
