# Release package compatibility and verification

The platform release workflows run package smoke checks on their existing runner before uploading desktop artifacts. These checks do not replace installation, GUI startup or OS compatibility testing.

| Platform | Build/smoke runner | Package checks | Runtime prerequisites and limitations |
| --- | --- | --- | --- |
| Windows x64 | Windows Server 2022 | CLI ZIP and portable ZIP, MSI administrative extraction, NSIS content extraction, daemon version and resources, WebView2 registry check | Microsoft Edge WebView2 Runtime; extract the entire portable ZIP. Actual MSI/NSIS installation and GUI startup are not yet exercised. Minimum supported Windows version has not been measured. |
| Linux x64 | Ubuntu 24.04 | CLI tarball, DEB dependency declaration and extraction, AppImage extraction, daemon version and resources | glibc and Tauri/WebKitGTK runtime dependencies; install libsecret-tools and provide an unlocked user Secret Service keyring. AppImage users install these host prerequisites separately. Other distributions/minimum glibc are not verified. |
| macOS ARM64 | macOS 26 | CLI tarball, read-only DMG mount, application version and architecture, sidecar version and resources | Declared minimum macOS 13; not tested on macOS 13. |
| macOS Intel | macOS 15 Intel | Same checks for x86_64 | Declared minimum macOS 13; not tested on macOS 13. |

No platform signing/notarization credentials are configured by these workflows. Do not treat the packages as publisher-authenticated or notarized. Compare SHA-256 checksums against the checksum file attached to the same GitHub release before running an artifact. On Linux use sha256sum, on macOS shasum -a 256, and on Windows Get-FileHash -Algorithm SHA256. A checksum detects corruption, not compromise of the release publisher.

The smoke gate now also starts each packaged sidecar with an explicit new isolated directory, roundtrips configuration and exercises the real platform IPC listener and health response without restoring credentials, services or runner processes. Portable Windows, extracted DEB, AppImage and mounted DMG GUI executables launch in an explicit package-smoke mode; a committed React layout writes a versioned readiness marker, then exits. Linux uses Xvfb. A zero exit without the marker fails. This is not a full installation test: MSI/NSIS extraction and sidecar runtime checks do not prove installer registration, and minimum OS/clean-machine installation tests still require real native environments.
