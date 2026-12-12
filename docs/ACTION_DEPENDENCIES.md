# Updating GitHub Actions dependencies

External action references in workflows and local composite actions must be full commit SHAs. The trailing comment records the upstream release or branch used to select the SHA, not an executable ref.

For each intentional update, resolve the upstream release/tag to its commit in the canonical repository; inspect the upstream diff, action inputs, runtime requirements, transitive downloads and permission needs. Update all affected references together, retaining explicit toolchain/tool inputs. Run the existing Python regression suite and the appropriate final CI/release checks before merging. Do not change published release tags or bypass required checks. Keep workflow permissions scoped to the jobs that require them.

The repository regression guard covers conventional line-form YAML uses declarations; it is not a substitute for workflow review or a GitHub enforcement policy.

## Reviewed action manifests

The pinned checkout/setup-node actions use committed Node 24 entrypoints; upload-artifact, release-please and the Docker login, QEMU, Buildx and build/push actions use committed Node 20 entrypoints. This is a manifest review, not a complete audit of bundled JavaScript. The Rust toolchain action is composite and can download rustup; selecting stable and Node 24 intentionally follows supported toolchain updates. Coverage tooling is now installed at an explicit Cargo version with its packaged lockfile. QEMU binfmt and BuildKit now use pinned multi-platform image digests, and the Buildx CLI is checksum-verified from its exact upstream release asset before use. The base Ubuntu image is pinned and updated from signed apt repositories during each candidate build. The publication workflow uses Ubuntu 24.04, installs only ARM64 emulation, and must still prove the real build and both architecture smoke gates. Docker publication scopes package writes to its publication job. Release recovery checkout does not persist credentials; the release-PR checkout intentionally authenticates the subsequent lockfile push. Review release token scope and trusted runner environment before publication.

### Container build inputs (December 12, 2026)

- QEMU binfmt qemu-v10.2.3-68: sha256:400a4873b838d1b89194d982c45e5fb3cda4593fbfd7e08a02e76b03b21166f0 (upstream release and independently published pin; verify actual pull in the final release check).
- BuildKit v0.35.2: sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c (Docker Hub index digest).
- Buildx v0.39.1 Linux amd64: SHA-256 903090816da68f8bc1a2ff5346dd163a5adacfce4548d003c75df42cd47a9bf4 (GitHub release asset digest).
- Ubuntu noble-20261120.1: sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391 (Docker Hub index digest). Update the digest deliberately and re-run image advisory gates; apt upgrade applies signed current security updates.

These are integrity pins, not proof of vulnerability-free inputs. Stable Rust and Node 24 remain intentionally maintained toolchain channels. Release Please write scopes are job-scoped; the configured external token must be limited to required repositories and permissions.
