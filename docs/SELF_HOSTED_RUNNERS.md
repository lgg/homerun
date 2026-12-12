# Understanding GitHub Actions Self-Hosted Runners

This guide explains how GitHub Actions self-hosted runners work under the hood. If you're new to self-hosted runners or want to understand what HomeRun automates for you, start here.

## Table of Contents

- [How Runners Communicate with GitHub](#how-runners-communicate-with-github)
- [The Manual Setup Process](#the-manual-setup-process-what-youd-do-without-homerun)
- [Runner Lifecycle](#runner-lifecycle)
- [Permissions and Access](#permissions-and-access)
- [Public vs. Private Repositories](#public-vs-private-repositories)
- [Runner Levels: Repo, Org, Enterprise](#runner-levels-repo-org-enterprise)
- [What HomeRun Automates](#what-homerun-automates)

## How Runners Communicate with GitHub

All communication is **outbound HTTPS** from your machine to GitHub. GitHub never connects inbound to your runner — no open ports, no firewall rules, no tunnels.

```
Your machine                            GitHub
┌──────────────┐                      ┌──────────────────┐
│              │                      │                  │
│  Runner app  │ ── HTTPS long ────▶  │  Message Queue   │
│  (run.sh)    │    poll (outbound)   │  (per runner)    │
│              │                      │                  │
│              │ ◀── encrypted ────── │  Workflow Manager │
│              │     job message      │                  │
└──────────────┘                      └──────────────────┘
```

The runner uses **HTTP long polling** to listen for jobs:

1. The runner opens an HTTPS request to its dedicated message queue on GitHub
2. The request **stays open**, waiting for a message (this is long polling — not WebSocket, not periodic short polling)
3. If no job arrives before the timeout, the connection closes and immediately reopens
4. This loop is what produces the `"Listening for Jobs"` log message

When a matching job is found, GitHub's Workflow Manager places an **encrypted message** in the runner's queue. The long poll returns with the job payload, and the runner begins execution.

## The Manual Setup Process (What You'd Do Without HomeRun)

To understand what HomeRun automates, it helps to see what GitHub asks you to do manually. When you go to **Settings > Actions > Runners > New self-hosted runner** in a repository, GitHub shows three steps:

### Step 1: Download the runner application

The runner is a standalone application published at [github.com/actions/runner](https://github.com/actions/runner). GitHub provides platform-specific tarballs:

```sh
# Create a folder
mkdir actions-runner && cd actions-runner

# Download the latest runner package (example: macOS x64)
curl -o actions-runner-osx-x64-2.333.0.tar.gz -L \
  https://github.com/actions/runner/releases/download/v2.333.0/actions-runner-osx-x64-2.333.0.tar.gz

# Optional: validate the hash
echo "2b0ba7df7be9b9c36b4b86c19539b3a8be027ce926610b71606a6e4451970946  actions-runner-osx-x64-2.333.0.tar.gz" | shasum -a 256 -c

# Extract
tar xzf ./actions-runner-osx-x64-2.333.0.tar.gz
```

You pick the **OS** (macOS, Linux, Windows) and **architecture** (x64, ARM64). The tarball contains the runner binary, `config.sh`, `run.sh`, and supporting libraries.

### Step 2: Configure (register with GitHub)

```sh
./config.sh --url https://github.com/<owner>/<repo> --token ABIR3G7PCZST245ZQ25Y5UDJYVL6U
```

This registration token is **time-limited** (expires in 1 hour) and is shown on the GitHub settings page. The `config.sh` script:

1. Generates an **RSA key pair** — private key stays local, public key sent to GitHub
2. Registers the runner with GitHub's service, receiving a `clientId`
3. Writes credentials to hidden files in the runner directory:
   - `.credentials` — OAuth connection info (client ID, auth URL)
   - `.credentials_rsaparams` — RSA private key parameters (the sensitive file)
   - `.runner` — runner metadata (name, server URL, runner ID)

On macOS/Linux, the private key is protected by **file permissions** (`chmod 600`). On Windows, it uses DPAPI encryption.

### Step 3: Run

```sh
./run.sh
```

This starts the long-polling loop. The runner connects to GitHub, authenticates with its private key, and begins listening for jobs.

### Step 4: Use in a workflow

```yaml
# In your .github/workflows/*.yml
runs-on: self-hosted
```

> **HomeRun automates all of the above.** It downloads and caches the runner binary, fetches registration tokens via the GitHub API, runs `config.sh` and `run.sh`, and monitors the process — all from a single click or API call.

## Runner Lifecycle

### 1. Registration (one-time setup)

When a runner is first configured (either manually via `config.sh` or automatically by HomeRun), the following happens:

1. A **time-limited registration token** is generated (expires in 1 hour)
2. The runner generates an **RSA key pair** locally
3. The **private key** stays on your machine in `.credentials_rsaparams` (protected by file permissions)
4. The **public key** is sent to GitHub, which assigns a unique `clientId` to this runner
5. Configuration is stored locally in `.runner` and `.credentials` files

### 2. Startup

Each time the runner process starts:

1. It loads its private key from disk
2. Requests an **OAuth token** from GitHub's Token Service using the key
3. This token grants access to the runner's dedicated message queue
4. The runner enters the long-polling loop, waiting for jobs

### 3. Job Execution

When a workflow run is triggered and matches this runner's labels:

1. GitHub's Workflow Manager encrypts the job with the **runner's public key** — only this runner can decrypt it
2. The encrypted message is placed in the runner's queue
3. The long poll returns with the message; the runner decrypts it
4. The job payload includes a **short-lived OAuth token** (`GITHUB_TOKEN`) scoped to the job (duration + 10 min, max 6 hours)
5. The runner clones the repo, executes workflow steps, and reports status back via HTTPS
6. When done, the runner returns to listening for the next job

### 4. Deregistration

When a runner is removed:

1. The runner calls GitHub to deregister itself
2. GitHub removes the runner from its registry and deletes the associated public key
3. Local credentials are cleaned up

### Native process ownership and interrupted operations

New native launches reserve a unique runtime ownership record (`.homerun-native-run-scope`) before spawning. On Linux, descendants that retain the inherited per-launch marker can be found even if they create another process group or session. Cleanup pins matched processes with pidfds rather than signalling reused numeric PIDs. On Linux, on Windows with a committed guardian Job, and on macOS with identity-bound libproc signalling available at runtime, a service runner can be reattached only when its recognised processes match the persisted scope and its listener is still alive. A worker alone does not establish a listening runner. macOS resolves the non-SDK libproc signal symbol at runtime and supplies the PID generation checked by the kernel; it never falls back to numeric-PID signalling for non-owned processes. Older runners without a matching ownership record are not automatically killed by executable name or PID. A legacy or interrupted pre-assignment Windows runtime and an older macOS runtime without verifiable ownership require independent cleanup confirmation before starting again. On systems without live reattachment capability, a normal daemon shutdown stops service runners with desired-running intent preserved; restart follows the existing start-on-launch preference. The packaged minimum macOS version remains unchanged; safe reattachment is conditional on the native capability.

If startup reports unconfirmed native runtime or script cleanup, stop the previous runner and all its job processes externally, verify that none remain, then remove the indicated ownership file in that runner's work directory. The script marker is `.homerun-native-script-pending`; the runtime marker is `.homerun-native-run-scope`. New script markers also contain a unique scope. On Linux, startup attempts bounded cleanup of processes retaining that exact marker, but does not clear the pending record automatically because registration or removal may already have partially completed. Do not remove either marker while a runner or configuration operation is still active. Existing configuration and credentials are not deleted by this procedure.

Native process supervision is not a sandbox: a process that deliberately clears its inherited marker, changes credentials, or launches work through another service can evade environment-based discovery. On recent macOS, other groups inside an anchored session and descendants retaining the scope marker use identity-bound libproc signals. If that non-SDK capability is unavailable or rejects the operation, cleanup of an unowned group remains unconfirmed rather than signalling arbitrary processes. Use isolated containers or VMs for jobs that require stronger containment. Windows owned jobs use a kill-on-close Job Object for new processes; this does not establish ownership of legacy processes.

## Permissions and Access

### Who Can Register Runners

| Level                     | Required Permission         |
| ------------------------- | --------------------------- |
| **Repository (personal)** | Repository **owner**        |
| **Repository (org)**      | Repository **admin** access |
| **Organization**          | Organization **owner**      |
| **Enterprise**            | Enterprise **owner**        |

### Who Can Use Runners in Workflows

Anyone with **write access** to a repository can author a workflow file with `runs-on: self-hosted`. However, for the job to actually run, a runner must be:

1. Registered to that repository, **or**
2. Part of an org/enterprise runner group that includes that repository

### Common Gotcha: "I can't use self-hosted runners on a repo I don't own"

This is a frequent source of confusion. Four things must align for a job to land on a self-hosted runner:

```
Runner registration:  Admin/Owner only  → "who can plug in machines"
Runner group access:  Org owner only    → "which repos can use which machines"
Workflow authoring:   Write access       → "who can write runs-on: self-hosted"
Job execution:        Automatic          → "GitHub matches labels, queues the job"
```

If you have write access to a repo but not admin, you can push a workflow with `runs-on: self-hosted`, but:

- You **can't register a runner** against that repo (the Settings > Actions > Runners page requires admin)
- If the org has org-level runners, the **org owner** controls which repos can access them via runner groups
- If the repo isn't in any runner group's allow-list, no runner will pick up your job

**This is why forking works** — when you fork a repo, you become the **owner** of the fork. As owner you can register runners against it, and your existing runners become available.

## Public vs. Private Repositories

> **GitHub's official guidance: self-hosted runners should almost never be used with public repositories.**

### Why Public Repos Are Risky

Anyone can fork a public repo, modify the workflow YAML, open a pull request, and that PR's workflow could run on **your** self-hosted runner. This means arbitrary code execution on your machine with access to:

- Your local filesystem
- Environment variables and secrets
- Network and cloud metadata services (AWS IMDS, Azure IMDS, etc.)
- Any tools or credentials on the machine

### Private Repos Are Safer, But Not Risk-Free

For private repos, the attack surface is smaller since only users with **read access** can fork and open PRs. Still, consider that anyone with repo access could potentially run untrusted code on your runner.

### Default Behavior

GitHub runner groups only allow **private repositories** by default. Public repo access must be explicitly enabled by an org owner.

### Recommendations

- Use self-hosted runners only with **private** repositories
- If you must use them with public repos, configure workflow approval for fork PRs (`Settings > Actions > Fork pull request workflows`)
- Consider using **ephemeral runners** that are destroyed after each job for better isolation
- Limit the permissions of the `GITHUB_TOKEN` in your workflows

## Runner Levels: Repo, Org, Enterprise

Runners can be registered at three levels:

| Level            | Scope                                   | Use Case                                 |
| ---------------- | --------------------------------------- | ---------------------------------------- |
| **Repository**   | Single repo only                        | Dedicated runners for a specific project |
| **Organization** | Shared across selected repos in the org | Team-wide runner pools                   |
| **Enterprise**   | Shared across multiple orgs             | Company-wide infrastructure              |

**Organization and enterprise runners** are managed via **runner groups**, which control:

- Which repositories can send jobs to which runners
- Whether public repos are allowed (default: no)
- Which users/teams can access the group

## What HomeRun Automates

HomeRun handles the entire runner lifecycle so you don't have to run shell scripts or manage tokens manually:

| Manual Process                            | HomeRun Equivalent                                      |
| ----------------------------------------- | ------------------------------------------------------- |
| Generate registration token via GitHub UI | Automatic — uses GitHub API via Device Flow auth        |
| Download runner binary + extract tarball  | Automatic — downloads, caches, and copies per runner    |
| Run `config.sh` with token and options    | Automatic — configures with repo, name, and labels      |
| Run `run.sh` or install as service        | Automatic — daemon spawns and monitors the process      |
| Monitor runner status in GitHub UI        | Live dashboard — TUI, desktop app, or CLI               |
| Tail log files manually                   | Real-time log streaming via WebSocket                   |
| Restart crashed runners                   | Auto-restart with configurable retry (up to 3 attempts) |
| Deregister via `config.sh remove`         | Automatic on runner deletion                            |
| Scale up: repeat all above N times        | Batch creation — specify count, HomeRun does the rest   |
| Check system resources                    | Built-in CPU/RAM/disk monitoring per runner             |

## Further Reading

- [GitHub Docs: About self-hosted runners](https://docs.github.com/en/actions/hosting-your-own-runners/managing-self-hosted-runners/about-self-hosted-runners)
- [GitHub Docs: Security hardening for GitHub Actions](https://docs.github.com/en/actions/security-for-github-actions/security-guides/security-hardening-for-github-actions)
- [GitHub Docs: Adding self-hosted runners](https://docs.github.com/en/actions/hosting-your-own-runners/managing-self-hosted-runners/adding-self-hosted-runners)
- [GitHub Actions Runner source code](https://github.com/actions/runner)
- [HomeRun Architecture](ARCHITECTURE.md)

### Windows service Job ownership

New native Windows runtimes use a randomly named, current-user-SID-scoped Job with a protected DACL and kill-on-last-handle-close. Service mode launches a separate guardian from the same daemon binary. The root is assigned while suspended; only after the committed scope is saved does the guardian open the Job, confirm root membership, resume it and acknowledge readiness. The guardian keeps its handle independently of the daemon and terminates any remaining Job members when the root exits. A new daemon opens the exact persisted Job and verifies Listener membership before reattaching; cleanup terminates that Job, not arbitrary PIDs. App mode does not start a guardian. Interrupted pre-assignment records and legacy plain-UUID records are not treated as proof of cleanup. The global named Job is scoped to the current account and no other account is granted access by its DACL. This is native process containment, not protection against hostile code running as the same user. The native Windows integration and shutdown/guardian crash scenarios must be verified before release.

### Linux delegated cgroup v2 containment

For native runtimes requiring reliable tracking even when a descendant changes session or removes inherited environment variables, set `HOMERUN_CGROUP_ROOT` in the daemon's environment to an absolute, writable, administrator-delegated cgroup v2 directory. HomeRun creates one uniquely named child cgroup per runtime, records the boot ID and filesystem identities before spawn, and moves the child into that cgroup in its pre-exec hook before it can launch work. Stop and restart use `cgroup.kill` and wait for `populated 0` before releasing ownership. The original root and cgroup identity must match on recovery; changing the environment variable does not redirect an existing scope. If configured containment cannot be established, the launch fails instead of silently falling back. On installations without delegation the existing process-group and inherited-marker mechanism remains available and does not guarantee discovery of unmarked detached descendants. A delegated group is not a security sandbox against code with authority to move itself elsewhere or launch work through an external service. Use containers or VMs for that threat model. The same cgroup must not be managed concurrently by external automation.

### Legacy native migration

An old active or unknown-activity snapshot without a runtime ownership record is fenced by a persistent `.homerun-native-migration` file containing `pending-v1`. HomeRun refuses to infer cleanup from an empty process-name scan. Stop the previous runner and all of its jobs externally; independently verify they are gone; only then replace the exact marker contents with `confirmed-v1` followed by a newline. If a separate uncommitted runtime or pending script record is also present, reconcile it using the ownership recovery procedure above. Do not remove the migration marker just to force a restart. Confirmed ownership of a new runtime writes the same version stamp automatically. Existing runner settings, registrations, and desired intent remain intact. A previously inactive configuration with a known inactive snapshot does not need this migration unless live legacy processes are discovered.

The Windows guardian runs the same daemon binary independently. Stop service runners before upgrading or replacing that binary on Windows if the installer cannot replace a running executable. The guardian is launched with a cleared environment (retaining SystemRoot when available), receives no registration token, starts no HTTP server and exits after its owned root and descendants have terminated. Native service runners on all supported platforms use the existing _diag watcher rather than daemon-owned stdout/stderr pipes that would break at daemon exit. Direct terminal stderr is not independently retained; use the runner diagnostic logs. App mode retains its ordinary pipe output.

### Darwin untagged descendant observation

New native macOS runtimes also persist the boot-session identifier and the root's kernel unique identity, including an unreaped root that already exited. The daemon periodically expands the observed lineage using XNU's original-parent unique IDs, which do not change on reparenting, and persists observed intermediate ancestors. Cleanup uses the current generation-bound signal for observed descendants, even if their inherited marker has been removed. Missing/uncommitted or invalid lineage records and cleanup failures are not treated as proof of absence. This mechanism supplements the process group and scope marker; it is **not** a complete fork-event stream. An entire unobserved intermediate fork chain can escape sampling. Darwin's EVFILT_PROC NOTE_TRACK is unsupported and unprivileged native processes have no general cgroup-equivalent containment primitive. For workloads needing guaranteed isolation of arbitrarily detaching descendants, use a container or VM rather than native macOS execution.

The delegated cgroup test is an explicit native acceptance fixture, not a skipped replacement for existing tests. In an isolated Linux test environment with an administrator-delegated writable v2 subtree, set HOMERUN_CGROUP_ROOT to that subtree and run:

```sh
cargo test --locked -p homerund linux_delegated_cgroup_cleans_untagged_detached_child -- --ignored --nocapture
```

This test must prove that a detached child which removed its inherited marker is terminated, an unrelated child remains alive, and the ownership records are cleared. Do not configure production cgroups merely to execute this test.

The Darwin lineage journal stores exact observed ancestor membership in sparse, fixed-size disk pages rather than retaining a lifetime-limited in-memory set. Old JSON records remain readable. Disk use grows with observed historical process IDs until the runtime is cleaned; inability to persist or read a page remains an explicit cleanup failure. This does not close the documented unobserved fork-chain limitation.

Windows listener liveness now uses the creation FILETIME of an open process handle instead of seconds-resolution sysinfo timestamps. A process-table enumeration that does not contain the daemon itself is an error, not evidence that no runner exists. Confirmed admission rollback writes the current ownership-protocol stamp before removing the reservation, so a failed fresh launch does not create an unknown legacy snapshot after restart.

Diagnostic log enumeration distinguishes a genuinely missing directory from failed inspection and retains the previous cursor on a failed scan. Native service startup refuses to infer an empty initial diagnostic log set from an unreadable directory. This avoids replaying old job events on a recovered directory.

### Local Unix state and IPC permissions

The daemon secures its dedicated state directory and its runners/cache/logs/history subdirectories before use. Existing account-owned directories with read/execute access for other users are tightened to 0700. Group/world-writable directories, foreign-owned paths, final-component directory symlinks, and symlinked or other-user-writable configuration files are rejected instead of trusted. If migrating an installation using a writable or symlinked state directory, verify its contents, move the dedicated state to a real account-owned private directory, and correct permissions before starting. Do not chmod arbitrary shared folders. Desktop and TUI also verify the Unix peer's kernel-reported account before sending IPC requests; a different-account endpoint is not a valid daemon. This protects the local account boundary, not against other processes running as the same account.

Delegated Linux cgroup containment also applies to configuration/removal scripts. Their record (`.homerun-native-script-cgroup`) is distinct from runtime ownership. Startup reconciles that group before retaining the pending registration/removal marker for operator review. No configuration script may start while runtime ownership remains unresolved. The delegated supervisor waits on its unreaped root, signals its original group on Stop, and verifies the cgroup is empty without requiring a global process-session scan; the inherited scope scan remains a supplementary check for tagged escapees. The Linux quality step exercises both native delegated fixtures. A live delegated environment is required to validate this path.

The Unix daemon listener also verifies the connecting peer's kernel-reported UID before HTTP parsing; clients and server both enforce the account boundary. Manual daemon shutdown rechecks the verified service state after draining admitted mutations, so an install that completed concurrently aborts manual shutdown before runner termination.

A delegated cgroup path that disappears during the same boot is no longer treated as evidence of termination: it may have been renamed. HomeRun persists verified drainage before removing the group, so an interruption after removal is recoverable. Existing records without that proof remain conservative; inspect and restore the original group identity before retrying cleanup. The scope-marker fallback still detects tagged processes outside the group. Darwin lineage journal transactions serialize observation and retirement so a late blocking scan cannot overwrite newer evidence.
