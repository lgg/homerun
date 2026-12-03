# Maintainer build setup

The independent fork is maintained at [lgg/homerun](https://github.com/lgg/homerun).
Application CI and releases use the following build hosts:

| Job | Required runner labels | Environment |
| --- | --- | --- |
| Windows x64 | `self-hosted`, `Windows`, `X64`, `homerun-runner-ci-win` | Native Windows |
| Linux x64 | `self-hosted`, `Windows`, `X64`, `homerun-runner-ci-win` | Fresh Ubuntu 24.04 Docker container |
| macOS ARM64 and Intel | `self-hosted`, `macOS`, `ARM64`, `homerun-macos` | Apple Silicon, native and cross-compiled |

The two Windows-hosted jobs share the same label; one runner can execute them
sequentially. One Apple Silicon runner can likewise execute both macOS jobs.
Do not place the custom labels on unrelated runners.

## Privacy and security requirements

GitHub Actions can show runner and machine names in the **Set up job** log
before the workflow can mask any values. The workflow cannot retroactively
redact that metadata. A public repository also exposes its Actions logs.

- Use a dedicated, isolated build VM or machine without personal files,
  developer credentials, SSH keys, personal Git configuration or shared home
  directories. This is especially important for a public repository.
- Register the runner with a neutral name (for example
  `homerun-win-build` or `homerun-mac-build`), use a neutral OS machine
  name and dedicated build account, and install it under a neutral directory
  outside personal user folders. Ensure the runner's work, temp and tool
  cache directories are also neutral. Merely changing the GitHub runner
  label or masking a username is not sufficient.
- Never approve untrusted pull-request workflows on a self-hosted runner.
  Restrict write access and tag creation. A workflow guard is defense in
  depth, not a security boundary against a modified workflow. For stronger
  isolation, register runners only to a private build repository or use
  ephemeral isolated VMs.
- Do not turn on Actions step or runner debug logging on public builds.
- The workflows mask known workspace, temporary, tool cache and home paths
  and remap Rust build paths. They do not print the environment or host
  identity. Docker receives only a Git source archive, not the host home,
  Docker socket, credentials, or workspace bind mounts.
- Review the environment locally before enabling it. Public logs and
  binaries cannot be guaranteed anonymous solely by editing YAML; a
  personally identifying native machine name, path or tool diagnostic can
  escape masking.

## Windows host

Use the existing custom label `homerun-runner-ci-win` on the dedicated Windows
x64 runner. No runner re-registration or label change is needed if this label
is already present. The separate privacy requirements above still apply.
The service account needs:

- Git for Windows (including Bash), PowerShell 7, and a current GitHub Actions runner.
- Visual Studio Build Tools with the Desktop development with C++ workload,
  MSVC and a compatible Windows SDK, and Microsoft Edge WebView2 Runtime.
- Docker in Linux container mode. The same account that runs the runner
  service must have access to Docker; verify this locally with
  `docker info --format '{{.OSType}}'` (expected: `linux`).
- An existing stable Rust x64 MSVC toolchain and Node.js 24 with npm and npx.
  Windows jobs validate these with native PowerShell; they do not install or
  update host Rust or Node. Install missing host prerequisites locally.
- Network access for locked project dependencies and installer tool downloads.

The Linux builder uses Ubuntu 24.04 and Node.js 24, installs the Rust stable
toolchain and Tauri system dependencies, and builds AppImage, DEB and CLI
packages inside the container. It uses a Git archive of the checked-out
commit, does not mount host directories, and copies back only the build
outputs. The container is removed at the end of the job.

## macOS host

Register an Apple Silicon runner with custom label `homerun-macos`.
Install Xcode and its command-line tools, accept its license, and ensure the
runner account can access Xcode, Git and the required downloads. The workflow
installs the Rust target and Node.js 24 for each architecture. Intel builds
cross-compile on the same Apple Silicon host. A full Xcode installation may
be needed for packaging; the command-line tools alone are not assumed
sufficient.

## Enable and publish

Windows and Linux builds use the existing runner label directly; no readiness
variable is required. Verify the host prerequisites and privacy before running
a build. macOS remains disabled until `HOMERUN_MACOS_READY=true` is set after
the macOS host is registered and its privacy is verified. Without it, releases
include Windows and Linux only.

1. Verify the runner labels, host prerequisites and privacy above.
2. Run **CI** on the `master` branch to validate the Windows and Linux paths.
   **Coverage** is optional and can also be run manually.
3. Run **Release Please** on `master`. It creates or recovers the version tag
   and dispatches **Release Build** for that tag. Do not reuse a tag pointing
   to an older workflow revision.

The workflows do not run local application CI on pushes or pull requests.
A maintainer commit starting with `release: publish ` and changing the release
workflow or manifest explicitly requests a release; ordinary pushes do not.
The release workflow verifies the tag is in the history of the fork's
`master` before assigning build jobs. The publication and release-control
jobs remain GitHub-hosted and have the write permissions needed to publish.
The separate multi-platform Docker runner image workflow also remains hosted.

The release job requires six nonempty Windows/Linux files, or all ten when
macOS is enabled, before publishing. Failed enabled builds block publication.
A later release can include macOS once its runner is ready. It uploads the files to the GitHub Release, then makes the
release public. Actions artifacts are temporary transport only; installers
are downloaded from [Releases](https://github.com/lgg/homerun/releases).
