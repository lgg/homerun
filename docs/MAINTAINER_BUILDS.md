# Maintainer build setup

The independent fork is maintained at [lgg/homerun](https://github.com/lgg/homerun).
All application CI, coverage and release builds use standard GitHub-hosted
runners. The self-hosted runner management features of HomeRun itself are
unchanged.

| Job | Runner | Packages |
| --- | --- | --- |
| Windows x64 | `windows-2022` | MSI, NSIS, portable desktop ZIP, CLI ZIP |
| Ubuntu x64 | `ubuntu-24.04` | DEB, AppImage, CLI tarball |
| macOS ARM64 | `macos-15` | DMG, CLI tarball |
| macOS Intel | `macos-15-intel` | DMG, CLI tarball |

No personal build machine, local runner label or macOS readiness variable
is required. Standard hosted runner minutes are free for public repositories
under GitHub's current Actions billing rules. No larger runners are selected.

## CI and release

- CI runs on pull requests targeting `master`, manually, and as a required
  reusable quality gate during release builds. Rust and Node.js 24 are
  installed on the hosted machines; Linux also installs native Tauri dependencies.
- Coverage can be measured independently using the manual **Coverage** workflow.
- **Release Please** can be run manually, or a master commit starting with
  `release: publish ` that changes the release manifest can request a release.
  All build manifest and lockfile versions must match the requested tag.
- Release Build verifies the tag is in master history, builds all four native
  targets, and publishes only when every required quality and package job succeeds.
  Existing release tags are never moved.
- The release includes eleven platform files and a SHA-256 checksum manifest.
  Temporary Actions artifacts have one-day retention. Users download packages
  from [Releases](https://github.com/lgg/homerun/releases).
- The Windows portable ZIP contains the desktop executable, daemon, notification
  resources and license. It requires WebView2 and uses normal user-profile data.
- macOS builds are not Developer ID signed or notarized unless signing is
  configured separately. Follow the README installation instructions.
- Docker runner images are built separately on GitHub-hosted Ubuntu with QEMU.

Release publication and Homebrew updates use narrowly scoped write permissions
and only run for trusted release tags. Pull request CI uses read-only permissions.
