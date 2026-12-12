# Maintainer build setup

The independent fork is maintained at [lgg/homerun](https://github.com/lgg/homerun).
All application CI, coverage and release builds use standard GitHub-hosted
runners. The self-hosted runner management features of HomeRun itself are
unchanged.

- Windows x64: `windows-2022` — MSI, NSIS, portable desktop ZIP, CLI ZIP.
- Ubuntu x64: `ubuntu-24.04` — DEB, AppImage, CLI tarball.
- macOS ARM64: `macos-26` — DMG, CLI tarball.
- macOS Intel: `macos-15-intel` — DMG, CLI tarball.

No personal build machine, local runner label or macOS readiness variable
is required. Standard hosted runner minutes are free for public repositories
under GitHub's current Actions billing rules. No larger runners are selected.

## CI and release

- CI runs on pull requests targeting `master`, manually, and as a required
  shared composite quality gate during release builds. Rust and Node.js 24 are
  installed on the hosted machines; Linux also installs native Tauri dependencies.
- Coverage can be measured independently using the manual **Coverage** workflow.
- **Release Please** can be run manually, or a master commit starting with
  `release: publish` that changes the release manifest can request a release.
  All build manifest and lockfile versions must match the requested tag.
- Each platform has an independent release workflow. The same native runner
  verifies the trusted tag, runs every quality gate, and produces its packages.
  No separate runner allocation is needed between quality and packaging.
- Release Publish collects packages only from successful runs of the four
  platform workflows for the same immutable tag and commit. It verifies all
  eleven expected platform files and creates the SHA-256 checksum manifest.
  A release remains a draft until every platform is ready.
- Release artifacts are retained for 14 days to allow independent retries.
  Users download packages from [Releases](https://github.com/lgg/homerun/releases).
  Existing release tags are never moved.
- The Windows portable ZIP contains the desktop executable, daemon, notification
  resources and license. It requires WebView2 and uses normal user-profile data.
- macOS builds are not Developer ID signed or notarized unless signing is
  configured separately. Follow the README installation instructions.
- Docker runner images are built separately on GitHub-hosted Ubuntu with QEMU.

Release publication and Homebrew updates use narrowly scoped write permissions
and only run for trusted release tags. Pull request CI uses read-only permissions.

## Retry a single release platform

Each workflow has its own queue and concurrency group. A cancelled runner
allocation on one platform does not prevent retrying that platform while
another platform is building.

- [Release Windows x64](https://github.com/lgg/homerun/actions/workflows/release-windows.yml)
- [Release Ubuntu x64](https://github.com/lgg/homerun/actions/workflows/release-linux.yml)
- [Release macOS ARM64](https://github.com/lgg/homerun/actions/workflows/release-macos-arm64.yml)
- [Release macOS Intel](https://github.com/lgg/homerun/actions/workflows/release-macos-intel.yml)

Open the affected run and choose **Re-run failed jobs**. Retry every cancelled
allocation; leave queued and running jobs alone, and preserve successful runs.
Recovery inspects all matching successful runs and reuses one with every required
artifact retained. If no eligible artifact remains, it dispatches only the affected
platform against the same tag, unless a matching run is already active. The publisher
serializes across tags and rechecks newer published releases before promoting Latest.
GitHub may replace a pending concurrency-group run; use manual publication recovery
for a tag whose trigger was superseded.

For example, to retry a completed failed or cancelled ARM64 workflow run:

```sh
gh run rerun RUN_ID --failed --repo lgg/homerun
```

To dispatch only ARM64 for an existing tag when there is no active run:

```sh
gh workflow run release-macos-arm64.yml --repo lgg/homerun --ref vX.Y.Z
```

Release Publish starts automatically on successful platform completion. If
publication itself needs recovery, dispatch it on master with the release tag:

```sh
gh workflow run release-build.yml --repo lgg/homerun --ref master -f tag=vX.Y.Z
```

Tags created before the independent workflows retain their original pipeline.
For these tags, retry failed or cancelled jobs within the existing run after
it completes. Do not move an existing tag or rebuild successful platforms.
