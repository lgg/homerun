# Updating GitHub Actions dependencies

External action references in workflows and local composite actions must be full commit SHAs. The trailing comment records the upstream release or branch used to select the SHA, not an executable ref.

For each intentional update, resolve the upstream release/tag to its commit in the canonical repository; inspect the upstream diff, action inputs, runtime requirements, transitive downloads and permission needs. Update all affected references together, retaining explicit toolchain/tool inputs. Run the existing Python regression suite and the appropriate final CI/release checks before merging. Do not change published release tags or bypass required checks. Keep workflow permissions scoped to the jobs that require them.

The repository regression guard covers conventional line-form YAML uses declarations; it is not a substitute for workflow review or a GitHub enforcement policy.

## Reviewed action manifests

The pinned checkout/setup-node actions use committed Node 24 entrypoints; upload-artifact, release-please and the Docker login, QEMU, Buildx and build/push actions use committed Node 20 entrypoints. This is a manifest review, not a complete audit of bundled JavaScript. The Rust toolchain action is composite and can download rustup; selecting stable and Node 24 intentionally follows supported toolchain updates. Coverage tooling is now installed at an explicit Cargo version with its packaged lockfile. QEMU's binfmt image and the Buildx builder remain transitive supply-chain inputs to verify before release. Docker publication scopes package writes to its publication job. Release recovery checkout does not persist credentials; the release-PR checkout intentionally authenticates the subsequent lockfile push. Review release token scope and trusted runner environment before publication.
