pub mod types;

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use types::{RepoInfo, RunnerRegistration};

/// Check whether an `anyhow::Error` wraps a GitHub 401 "Bad credentials" response.
pub fn is_bad_credentials(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<octocrab::Error>(),
        Some(octocrab::Error::GitHub { source, .. }) if source.status_code.as_u16() == 401
    )
}

#[derive(Deserialize)]
struct JobStepInventory {
    id: u64,
    steps: Vec<PublicJobStep>,
}

#[derive(Deserialize)]
struct PublicJobStep {
    name: String,
    number: u64,
}

impl JobStepInventory {
    fn verify(&self, job_id: u64, name: &str) -> Result<()> {
        anyhow::ensure!(self.id == job_id, "GitHub returned a different job");
        let mut matching = self.steps.iter().filter(|step| step.name == name);
        let step = matching
            .next()
            .context("Step is not in the public job inventory")?;
        anyhow::ensure!(matching.next().is_none(), "Ambiguous public step name");
        anyhow::ensure!(
            step.number > 0
                && self
                    .steps
                    .iter()
                    .filter(|other| other.number == step.number)
                    .count()
                    == 1,
            "Ambiguous public step number"
        );
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn public_job_step_inventory_rejects_mismatches() {
    let parse = |value: &str| serde_json::from_str::<JobStepInventory>(value).unwrap();
    let job = parse(r#"{"id":42,"steps":[{"name":"Build","number":7}]}"#);
    assert!(job.verify(42, "Build").is_ok());
    assert!(job.verify(43, "Build").is_err());
    assert!(job.verify(42, "Test").is_err());
    let duplicate =
        parse(r#"{"id":42,"steps":[{"name":"Build","number":7},{"name":"Build","number":8}]}"#);
    assert!(duplicate.verify(42, "Build").is_err());
    let duplicate_number =
        parse(r#"{"id":42,"steps":[{"name":"Build","number":7},{"name":"Test","number":7}]}"#);
    assert!(duplicate_number.verify(42, "Build").is_err());
}

#[derive(Deserialize)]
struct CorrelatedJob {
    id: u64,
    name: String,
    runner_name: Option<String>,
    status: String,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    run_attempt: Option<u32>,
}

impl CorrelatedJob {
    fn matches(&self, runner: &str, name: &str, started_at_micros: i64, active: bool) -> bool {
        self.runner_name.as_deref() == Some(runner)
            && self.name == name
            && (self.status == "in_progress" || (!active && self.status == "completed"))
            && self.started_at.is_some_and(|time| {
                time.timestamp_micros().abs_diff(started_at_micros) <= 120_000_000
            })
    }
}

#[cfg(test)]
#[test]
fn correlation_rejects_stale_and_unassigned_jobs() {
    let now = chrono::Utc::now();
    let mut job = CorrelatedJob {
        id: 1,
        name: "Build".into(),
        runner_name: Some("runner".into()),
        status: "in_progress".into(),
        started_at: Some(now),
        run_attempt: Some(1),
    };
    assert!(job.matches("runner", "Build", now.timestamp_micros(), true));
    assert!(!job.matches("other", "Build", now.timestamp_micros(), true));
    assert!(!job.matches(
        "runner",
        "Build",
        now.timestamp_micros() - 180_000_000,
        false
    ));
    job.status = "completed".into();
    assert!(!job.matches("runner", "Build", now.timestamp_micros(), true));
    assert!(job.matches("runner", "Build", now.timestamp_micros(), false));
    job.runner_name = None;
    assert!(!job.matches("runner", "Build", now.timestamp_micros(), false));
}

#[cfg(test)]
mod correlation_http_tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        response::IntoResponse,
        Router,
    };

    async fn lookup(
        ambiguous: bool,
        active: bool,
        incomplete: bool,
    ) -> Result<Option<crate::runner::types::JobContext>> {
        let start = chrono::Utc::now();
        let timestamp = start.to_rfc3339();
        let micros = start.timestamp_micros();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let timestamp = timestamp.clone();
            async move {
                let path = request.uri().path();
                let query = request.uri().query().unwrap_or("");
                let page = query.split('&').find_map(|part| part.strip_prefix("page=")).and_then(|part| part.parse::<u64>().ok()).unwrap_or(1);
                if path == "/repos/o/r/actions/runs" {
                    assert_eq!(query.contains("status=in_progress"), active);
                    let ids: Vec<u64> = match page {
                        1 => (1..=100).collect(),
                        2 => vec![101, 102],
                        _ => vec![],
                    };
                    let runs: Vec<_> = ids.into_iter().map(|id| serde_json::json!({
                        "id": id, "head_branch": "main", "html_url": format!("https://github.com/o/r/actions/runs/{id}"), "pull_requests": []
                    })).collect();
                    return axum::Json(serde_json::json!({"workflow_runs":runs})).into_response();
                }
                let run_id = path.strip_prefix("/repos/o/r/actions/runs/").and_then(|path| path.strip_suffix("/jobs")).and_then(|id| id.parse::<u64>().ok());
                if let Some(run_id) = run_id {
                    if incomplete && run_id == 102 {
                        return (StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"message":"fixture refused"}))).into_response();
                    }
                    assert!(query.contains("filter=all"));
                    let fixture_job = |id, runner: &str, status: &str| serde_json::json!({
                        "id":id, "name":"Build", "runner_name":runner, "status":status, "started_at":timestamp, "run_attempt": 2
                    });
                    let status = if active {"in_progress"} else {"completed"};
                    let jobs = if run_id == 101 && page == 1 {
                        (1..=100).map(|id| fixture_job(id, "other", status)).collect::<Vec<_>>()
                    } else if run_id == 101 && page == 2 {
                        vec![fixture_job(1001, "runner", status)]
                    } else if run_id == 102 && ambiguous {
                        vec![fixture_job(1002, "runner", status)]
                    } else {
                        vec![]
                    };
                    return axum::Json(serde_json::json!({"jobs":jobs})).into_response();
                }
                (StatusCode::NOT_FOUND, "unexpected fixture request").into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = GitHubClient {
            octocrab: octocrab::Octocrab::builder()
                .base_uri(format!("http://{address}"))
                .unwrap()
                .build()
                .unwrap(),
            token: "synthetic".into(),
            http: reqwest::Client::new(),
            rerun_base: None,
        };
        let result = client
            .find_job_context("o", "r", "runner", "Build", micros, active)
            .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn correlation_searches_both_run_and_job_pages() {
        for active in [true, false] {
            let context = lookup(false, active, false).await.unwrap().unwrap();
            assert_eq!(context.job_id, Some(1001));
            assert_eq!(context.run_attempt, Some(2));
            assert_eq!(context.run_url, "https://github.com/o/r/actions/runs/101");
        }
    }

    #[tokio::test]
    async fn historical_lookup_rejects_ambiguous_or_incomplete_matches() {
        let ambiguous = lookup(true, false, false).await.unwrap_err();
        assert!(format!("{ambiguous:#}").contains("Ambiguous"));
        let incomplete = lookup(false, false, true).await.unwrap_err();
        assert!(format!("{incomplete:#}").contains("Cannot list workflow jobs"));
    }
}

pub struct GitHubClient {
    octocrab: octocrab::Octocrab,
    token: String,
    http: reqwest::Client,
    #[cfg(test)]
    rerun_base: Option<String>,
}

impl GitHubClient {
    pub fn new(token: Option<String>) -> Result<Self> {
        let Some(token) = token.filter(|value| !value.trim().is_empty()) else {
            bail!("Not authenticated — please login first");
        };
        let octocrab = octocrab::Octocrab::builder()
            .personal_token(token.clone())
            .build()?;
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                // Logs can redirect to a signed object-storage URL. Never
                // follow a downgrade to plaintext or a redirect loop.
                if attempt.url().scheme() != "https" || attempt.previous().len() >= 10 {
                    attempt.error("Unsafe or excessive GitHub redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        Ok(Self {
            octocrab,
            token,
            http,
            #[cfg(test)]
            rerun_base: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_rerun_fixture(base: &str, token: String) -> Result<Self> {
        let mut client = Self::new(Some(token))?;
        client.octocrab = octocrab::Octocrab::builder().base_uri(base)?.build()?;
        client.rerun_base = Some(base.to_owned());
        Ok(client)
    }

    pub(crate) fn credential_fingerprint(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(self.token.as_bytes()).into()
    }

    pub async fn list_repos(&self) -> Result<Vec<RepoInfo>> {
        let first_page = self
            .octocrab
            .current()
            .list_repos_for_authenticated_user()
            .per_page(100)
            .send()
            .await?;

        let repos = self.octocrab.all_pages(first_page).await?;

        let result = repos
            .into_iter()
            .filter_map(|repo| {
                let owner = repo.owner.as_ref()?;
                let is_org = owner.r#type == "Organization";
                Some(RepoInfo {
                    id: repo.id.0,
                    full_name: repo
                        .full_name
                        .clone()
                        .unwrap_or_else(|| format!("{}/{}", owner.login, repo.name)),
                    name: repo.name.clone(),
                    owner: owner.login.clone(),
                    private: repo.private.unwrap_or(false),
                    html_url: repo
                        .html_url
                        .as_ref()
                        .map(|u| u.to_string())
                        .unwrap_or_default(),
                    is_org,
                })
            })
            .collect();

        Ok(result)
    }

    /// Fetch `.github/workflows/` contents for `owner/repo` and return the
    /// relative file paths of workflow files that contain any of the given
    /// `runs-on:` labels, together with the set of labels that matched.
    pub async fn list_workflows_with_labels(
        &self,
        owner: &str,
        repo: &str,
        labels: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        #[derive(Deserialize)]
        struct ContentItem {
            name: String,
            sha: String,
            #[serde(rename = "type")]
            item_type: String,
        }

        let route = format!("/repos/{owner}/{repo}/contents/.github/workflows");
        let items: Vec<ContentItem> = match self.octocrab.get(route, None::<&()>).await {
            Ok(v) => v,
            Err(octocrab::Error::GitHub { source, .. }) if source.status_code.as_u16() == 404 => {
                // Metadata access does not prove Contents permission. Verify
                // the parent directories before accepting a missing folder.
                let root: Vec<ContentItem> = self
                    .octocrab
                    .get(format!("/repos/{owner}/{repo}/contents"), None::<&()>)
                    .await
                    .context("Cannot verify repository contents access")?;
                if !root
                    .iter()
                    .any(|item| item.name == ".github" && item.item_type == "dir")
                {
                    return Ok((Vec::new(), Vec::new()));
                }
                let parent: Vec<ContentItem> = self
                    .octocrab
                    .get(
                        format!("/repos/{owner}/{repo}/contents/.github"),
                        None::<&()>,
                    )
                    .await
                    .context("Cannot verify .github directory access")?;
                if parent
                    .iter()
                    .any(|item| item.name == "workflows" && item.item_type == "dir")
                {
                    bail!("Workflow directory exists but cannot be read");
                }
                return Ok((Vec::new(), Vec::new()));
            }
            Err(error) => return Err(error).context("Cannot list repository workflows"),
        };

        let mut matching: Vec<String> = Vec::new();
        let mut matched_labels: Vec<String> = Vec::new();

        for item in items {
            if item.item_type != "file" {
                continue;
            }
            let ext = std::path::Path::new(&item.name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            if ext != "yml" && ext != "yaml" {
                continue;
            }

            #[derive(Deserialize)]
            struct Blob {
                content: String,
                encoding: String,
            }
            if item.sha.len() != 40 || !item.sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("Invalid workflow blob identifier");
            }
            let blob: Blob = self
                .octocrab
                .get(
                    format!("/repos/{owner}/{repo}/git/blobs/{}", item.sha),
                    None::<&()>,
                )
                .await
                .with_context(|| format!("Cannot read workflow {}", item.name))?;
            if blob.encoding != "base64" {
                bail!("Unsupported workflow encoding: {}", blob.encoding);
            }
            let encoded: String = blob
                .content
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let content =
                String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded)?)?;

            let file_matches = crate::workflow::matching_runs_on_labels(&content, labels)
                .with_context(|| format!("Invalid workflow {}", item.name))?;
            if !file_matches.is_empty() {
                matching.push(format!(".github/workflows/{}", item.name));
                for label in file_matches {
                    if !matched_labels.contains(&label) {
                        matched_labels.push(label);
                    }
                }
            }
        }

        matching.sort();
        matched_labels.sort();
        Ok((matching, matched_labels))
    }

    /// Verify the actual newly registered runner, never a name-only match.
    pub async fn registered_runner_online(
        &self,
        owner: &str,
        repo: &str,
        id: u64,
        name: &str,
    ) -> Result<bool> {
        #[derive(Deserialize)]
        struct RunnerStatus {
            id: u64,
            name: String,
            status: String,
        }
        let route = format!("/repos/{owner}/{repo}/actions/runners/{id}");
        let runner: RunnerStatus = self.octocrab.get(route, None::<&()>).await?;
        anyhow::ensure!(
            runner.id == id && runner.name == name,
            "GitHub runner identity mismatch"
        );
        Ok(runner.status == "online")
    }

    pub async fn get_runner_registration_token(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<RunnerRegistration> {
        #[derive(Deserialize)]
        struct RegistrationTokenResponse {
            token: String,
            expires_at: String,
        }

        let route = format!("/repos/{owner}/{repo}/actions/runners/registration-token");
        let response: RegistrationTokenResponse = self.octocrab.post(route, None::<&()>).await?;

        Ok(RunnerRegistration {
            token: response.token,
            expires_at: response.expires_at,
        })
    }

    pub async fn get_runner_remove_token(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<RunnerRegistration> {
        #[derive(Deserialize)]
        struct RemoveTokenResponse {
            token: String,
            expires_at: String,
        }

        let route = format!("/repos/{owner}/{repo}/actions/runners/remove-token");
        let response: RemoveTokenResponse = self.octocrab.post(route, None::<&()>).await?;

        Ok(RunnerRegistration {
            token: response.token,
            expires_at: response.expires_at,
        })
    }

    /// Correlate by runner identity, exact job name and observed start time.
    /// No match is returned only after all pages in the bounded search completed.
    pub async fn get_active_run_for_runner(
        &self,
        owner: &str,
        repo: &str,
        runner_name: &str,
        job_name: &str,
        started_at_micros: i64,
    ) -> Result<Option<crate::runner::types::JobContext>> {
        self.find_job_context(owner, repo, runner_name, job_name, started_at_micros, true)
            .await
    }

    pub async fn get_recent_run_for_job(
        &self,
        owner: &str,
        repo: &str,
        runner_name: &str,
        job_name: &str,
        started_at_micros: i64,
    ) -> Result<Option<crate::runner::types::JobContext>> {
        self.find_job_context(owner, repo, runner_name, job_name, started_at_micros, false)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_job_context(
        &self,
        owner: &str,
        repo: &str,
        runner_name: &str,
        job_name: &str,
        started_at_micros: i64,
        active: bool,
    ) -> Result<Option<crate::runner::types::JobContext>> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 10;
        const MAX_REQUESTS: usize = 200;
        #[derive(Deserialize)]
        struct WorkflowRun {
            id: u64,
            head_branch: String,
            html_url: String,
            pull_requests: Vec<PullRequestRef>,
        }
        #[derive(Deserialize)]
        struct PullRequestRef {
            number: u64,
            url: String,
        }
        #[derive(Deserialize)]
        struct RunsResponse {
            workflow_runs: Vec<WorkflowRun>,
        }
        #[derive(Deserialize)]
        struct JobsResponse {
            jobs: Vec<CorrelatedJob>,
        }

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut requests = 0;
            let mut found = None;
            let filter = if active { "&status=in_progress" } else { "" };
            for page in 1..=MAX_PAGES {
                requests += 1;
                if requests > MAX_REQUESTS { bail!("Job lookup request budget exhausted"); }
                let route = format!("/repos/{owner}/{repo}/actions/runs?per_page={PAGE_SIZE}&page={page}{filter}");
                let runs: RunsResponse = self.octocrab.get(route, None::<&()>).await.context("Cannot list workflow runs")?;
                let run_count = runs.workflow_runs.len();
                for run in runs.workflow_runs {
                    for job_page in 1..=MAX_PAGES {
                        requests += 1;
                        if requests > MAX_REQUESTS { bail!("Job lookup request budget exhausted"); }
                        let route = format!("/repos/{owner}/{repo}/actions/runs/{}/jobs?filter=all&per_page={PAGE_SIZE}&page={job_page}", run.id);
                        let jobs: JobsResponse = self.octocrab.get(route, None::<&()>).await.context("Cannot list workflow jobs")?;
                        let count = jobs.jobs.len();
                        for job in jobs.jobs {
                            if !job.matches(runner_name, job_name, started_at_micros, active) { continue; }
                            let (pr_number, pr_url) = run.pull_requests.first().map_or((None, None), |pr| {
                                (Some(pr.number), Some(pr.url.replace("api.github.com/repos", "github.com").replace("/pulls/", "/pull/")))
                            });
                            let candidate = crate::runner::types::JobContext {
                                branch: run.head_branch.clone(), pr_number, pr_url,
                                run_url: run.html_url.clone(), job_id: Some(job.id), run_attempt: job.run_attempt.filter(|attempt| *attempt > 0),
                            };
                            if found.as_ref().is_some_and(|previous: &crate::runner::types::JobContext| previous.job_id != candidate.job_id) {
                                bail!("Ambiguous GitHub job correlation");
                            }
                            found = Some(candidate);
                        }
                        if count < PAGE_SIZE { break; }
                        if job_page == MAX_PAGES { bail!("Job lookup pagination limit reached"); }
                    }
                }
                if run_count < PAGE_SIZE { return Ok(found); }
            }
            bail!("Workflow run lookup pagination limit reached");
        }).await.context("GitHub job lookup timed out; result incomplete")?
    }

    /// Check the status and current attempt of a workflow run.
    /// Status: "queued", "in_progress", "completed", etc.
    /// Conclusion (only when completed): "success", "failure", "cancelled", etc.
    pub async fn get_run_status(
        &self,
        owner: &str,
        repo: &str,
        run_id: u64,
    ) -> Result<(String, Option<String>, u32)> {
        #[derive(Deserialize)]
        struct RunInfo {
            status: String,
            conclusion: Option<String>,
            run_attempt: u32,
        }
        let route = format!("/repos/{owner}/{repo}/actions/runs/{run_id}");
        let info: RunInfo = self.octocrab.get(&route, None::<&()>).await?;
        if info.run_attempt == 0 {
            anyhow::bail!("GitHub returned an invalid workflow run attempt");
        }
        Ok((info.status, info.conclusion, info.run_attempt))
    }

    /// Re-run a workflow run by its run ID.
    pub async fn rerun_workflow(&self, owner: &str, repo: &str, run_id: u64) -> Result<()> {
        #[cfg(not(test))]
        let base = "https://api.github.com";
        #[cfg(test)]
        let base = self
            .rerun_base
            .as_deref()
            .unwrap_or("https://api.github.com");
        let url = format!("{base}/repos/{owner}/{repo}/actions/runs/{run_id}/rerun");
        let client = &self.http;
        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "homerun")
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }

    /// Verify the local step name against the public job's actual step inventory.
    /// Worker-local ordinal numbers need not equal GitHub's public numbers.
    pub async fn verify_job_step(
        &self,
        owner: &str,
        repo: &str,
        job_id: u64,
        name: &str,
    ) -> Result<()> {
        let route = format!("/repos/{owner}/{repo}/actions/jobs/{job_id}");
        let job: JobStepInventory = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.octocrab.get(&route, None::<&()>),
        )
        .await
        .context("Timed out verifying public job step")??;
        job.verify(job_id, name)
    }

    /// Fetch the raw log content for a specific job from GitHub Actions.
    ///
    /// The GitHub API endpoint returns a 302 redirect to blob storage serving
    /// plain text. Since octocrab expects JSON responses, we use reqwest directly.
    pub async fn get_job_logs(&self, owner: &str, repo: &str, job_id: u64) -> Result<String> {
        let url = format!("https://api.github.com/repos/{owner}/{repo}/actions/jobs/{job_id}/logs");
        let client = &self.http;
        let response = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "homerun")
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        if !response.status().is_success() {
            bail!(
                "Failed to fetch job logs: HTTP {}",
                response.status().as_u16()
            );
        }

        let bytes = read_bounded_response(response, 8 * 1024 * 1024, "Job log").await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Fetch error/failure annotations only for an exactly correlated job ID.
    pub async fn get_annotations_by_job_id(
        &self,
        owner: &str,
        repo: &str,
        job_id: u64,
    ) -> Result<Option<String>> {
        let url =
            format!("https://api.github.com/repos/{owner}/{repo}/check-runs/{job_id}/annotations");
        let client = &self.http;
        let response = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "homerun")
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        let response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        let bytes = read_bounded_response(response, 2 * 1024 * 1024, "Job annotations").await?;
        extract_annotation_message(std::str::from_utf8(&bytes)?)
    }
}

/// Bound the actual streamed bytes even when Content-Length is absent or
/// dishonest. Strip request URLs from transport errors, since redirected job
/// log URLs can contain short-lived access credentials.
async fn read_bounded_response(
    mut response: reqwest::Response,
    limit: usize,
    kind: &str,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        !response
            .content_length()
            .is_some_and(|size| size > limit as u64),
        "{kind} exceeds retrieval limit ({limit} bytes)"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        anyhow::ensure!(
            chunk.len() <= limit.saturating_sub(bytes.len()),
            "{kind} exceeds retrieval limit ({limit} bytes)"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Extract the first annotation message from a GitHub check-run annotations JSON response.
fn extract_annotation_message(json: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Annotation {
        message: Option<String>,
        annotation_level: Option<String>,
    }

    let annotations: Vec<Annotation> = serde_json::from_str(json)?;
    Ok(annotations
        .into_iter()
        .filter(|annotation| annotation.annotation_level.as_deref() == Some("failure"))
        .find_map(|annotation| annotation.message))
}

/// Parse raw GitHub Actions job log text into sections by step name.
///
/// The log format uses `##[group]Step Name` / `##[endgroup]` markers.
/// A line may have an RFC 3339 timestamp prefix with variable fractional precision.
///
/// Returns a `Vec<(step_name, log_content)>`.
pub fn parse_job_log_sections(raw_log: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_lines: Vec<String> = Vec::new();
    let mut depth = 0usize;

    for line in raw_log.lines() {
        let content = line
            .split_once(' ')
            .filter(|(prefix, _)| chrono::DateTime::parse_from_rfc3339(prefix).is_ok())
            .map_or(line, |(_, content)| content);

        if let Some(name) = content.strip_prefix("##[group]") {
            if depth == 0 {
                current_name = Some(name.to_string());
            } else {
                current_lines.push(content.to_string());
            }
            depth += 1;
        } else if content == "##[endgroup]" {
            if depth > 0 {
                depth -= 1;
                if depth == 0 {
                    if let Some(name) = current_name.take() {
                        sections.push((name, current_lines.join("\n")));
                        current_lines.clear();
                    }
                } else {
                    current_lines.push(content.to_string());
                }
            }
        } else if current_name.is_some() {
            current_lines.push(content.to_string());
        }
    }

    // Handle unterminated section (step still running)
    if let Some(name) = current_name.take() {
        sections.push((name, current_lines.join("\n")));
    }

    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_github_client_requires_token() {
        let result = GitHubClient::new(None);
        assert!(result.is_err());
    }

    #[test]
    fn test_github_client_none_error_message() {
        let err = GitHubClient::new(None).err().unwrap();
        assert!(err.to_string().contains("Not authenticated") || err.to_string().contains("login"));
    }

    #[tokio::test]
    async fn test_github_client_with_token() {
        let client = GitHubClient::new(Some("ghp_test".to_string()));
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_github_client_with_some_token_creates_ok() {
        // Any non-empty token string should create a client (validation happens on API call)
        let client = GitHubClient::new(Some("fake-token-value".to_string()));
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_github_client_rejects_empty_token() {
        assert!(GitHubClient::new(Some(String::new())).is_err());
        assert!(GitHubClient::new(Some("  ".into())).is_err());
    }

    #[test]
    fn test_github_client_none_error_contains_not_authenticated() {
        let err = GitHubClient::new(None).err().unwrap();
        let msg = err.to_string();
        assert!(
            msg.contains("Not authenticated"),
            "expected 'Not authenticated' in error, got: {msg}"
        );
    }

    #[test]
    fn test_github_client_none_error_contains_login() {
        let err = GitHubClient::new(None).err().unwrap();
        let msg = err.to_string();
        assert!(
            msg.contains("login"),
            "expected 'login' in error, got: {msg}"
        );
    }

    /// Verify that list_repos returns an error (not a panic) when called
    /// with an invalid token — exercises the API call error path.
    #[tokio::test]
    async fn test_list_repos_with_invalid_token_returns_err() {
        let client = GitHubClient::new(Some("invalid_token_xyz".to_string())).unwrap();
        let result = client.list_repos().await;
        assert!(
            result.is_err(),
            "expected API call to fail with invalid token"
        );
    }

    /// Verify that get_runner_registration_token returns an error for an invalid token.
    #[tokio::test]
    async fn test_get_runner_registration_token_invalid_token_returns_err() {
        let client = GitHubClient::new(Some("invalid_token_xyz".to_string())).unwrap();
        let result = client
            .get_runner_registration_token("fake-owner", "fake-repo")
            .await;
        assert!(
            result.is_err(),
            "expected API call to fail with invalid token"
        );
    }

    #[tokio::test]
    async fn test_list_workflows_with_labels_inaccessible_repo_returns_error() {
        let client = GitHubClient::new(Some("invalid_token_xyz".to_string())).unwrap();
        let labels = vec!["self-hosted".to_string()];
        let result = client
            .list_workflows_with_labels("fake-owner-xyz-123", "fake-repo-xyz-456", &labels)
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_runner_registration_type_fields() {
        use types::RunnerRegistration;
        let reg = RunnerRegistration {
            token: "token123".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
        };
        assert_eq!(reg.token, "token123");
        assert_eq!(reg.expires_at, "2030-01-01T00:00:00Z");
    }

    #[test]
    fn test_repo_info_fields() {
        use types::RepoInfo;
        let repo = RepoInfo {
            id: 42,
            full_name: "owner/repo".to_string(),
            name: "repo".to_string(),
            owner: "owner".to_string(),
            private: true,
            html_url: "https://github.com/owner/repo".to_string(),
            is_org: false,
        };
        assert_eq!(repo.id, 42);
        assert!(repo.private);
        assert!(!repo.is_org);
    }

    #[test]
    fn test_repo_info_is_org_true() {
        use types::RepoInfo;
        let repo = RepoInfo {
            id: 1,
            full_name: "myorg/tool".to_string(),
            name: "tool".to_string(),
            owner: "myorg".to_string(),
            private: false,
            html_url: "https://github.com/myorg/tool".to_string(),
            is_org: true,
        };
        assert!(repo.is_org);
        assert!(!repo.private);
    }

    #[test]
    fn test_repo_info_serialization_roundtrip() {
        use types::RepoInfo;
        let repo = RepoInfo {
            id: 99,
            full_name: "a/b".to_string(),
            name: "b".to_string(),
            owner: "a".to_string(),
            private: false,
            html_url: "https://github.com/a/b".to_string(),
            is_org: false,
        };
        let json = serde_json::to_string(&repo).unwrap();
        let back: RepoInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, repo.id);
        assert_eq!(back.full_name, repo.full_name);
        assert_eq!(back.is_org, repo.is_org);
    }

    #[test]
    fn test_runner_registration_serialization_roundtrip() {
        use types::RunnerRegistration;
        let reg = RunnerRegistration {
            token: "abc123".to_string(),
            expires_at: "2030-12-31T23:59:59Z".to_string(),
        };
        let json = serde_json::to_string(&reg).unwrap();
        let back: RunnerRegistration = serde_json::from_str(&json).unwrap();
        assert_eq!(back.token, "abc123");
        assert_eq!(back.expires_at, "2030-12-31T23:59:59Z");
    }

    #[tokio::test]
    async fn test_github_client_builder_with_valid_token() {
        // Creating a client with a valid-format token should succeed
        let client = GitHubClient::new(Some("ghp_abcdefghij0123456789".to_string()));
        assert!(
            client.is_ok(),
            "valid-format token should build client successfully"
        );
    }

    #[tokio::test]
    async fn test_list_repos_with_empty_token_returns_err() {
        assert!(GitHubClient::new(Some(String::new())).is_err());
    }

    #[test]
    fn test_parse_job_log_into_steps() {
        let raw_log = "2026-03-23T07:54:51.0000000Z ##[group]Run actions/checkout@v6\n\
            2026-03-23T07:54:52.0000000Z Syncing repository: owner/repo\n\
            2026-03-23T07:54:53.0000000Z ##[endgroup]\n\
            2026-03-23T07:54:53.0000000Z ##[group]Check formatting\n\
            2026-03-23T07:54:54.0000000Z + cargo fmt --check\n\
            2026-03-23T07:54:55.0000000Z ##[endgroup]\n";

        let sections = parse_job_log_sections(raw_log);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].0, "Run actions/checkout@v6");
        assert!(sections[0].1.contains("Syncing repository"));
        assert_eq!(sections[1].0, "Check formatting");
        assert!(sections[1].1.contains("cargo fmt"));
    }

    #[test]
    fn test_parse_job_log_unterminated_section() {
        let raw_log = "2026-03-23T07:54:51.0000000Z ##[group]Running step\n\
            2026-03-23T07:54:52.0000000Z Some output here\n";

        let sections = parse_job_log_sections(raw_log);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "Running step");
        assert!(sections[0].1.contains("Some output here"));
    }

    #[test]
    fn log_parser_preserves_unicode_without_timestamp_and_indentation() {
        let sections = parse_job_log_sections("##[group]Build\nабвгдежзийклмнопрстуфхцчшщ\n2026-03-23T07:54:51.000Z   indented\n##[endgroup]");
        assert_eq!(
            sections,
            vec![(
                "Build".into(),
                "абвгдежзийклмнопрстуфхцчшщ\n  indented".into()
            )]
        );
    }

    #[test]
    fn nested_log_groups_preserve_outer_output_and_repeated_sections() {
        let sections = parse_job_log_sections(
            "##[endgroup]\n##[group]Build\nbefore\n##[group]Nested\ninside\n##[endgroup]\nafter\n##[endgroup]\n##[group]Build\nsecond",
        );
        assert_eq!(
            sections,
            vec![
                (
                    "Build".into(),
                    "before\n##[group]Nested\ninside\n##[endgroup]\nafter".into()
                ),
                ("Build".into(), "second".into())
            ]
        );
    }

    #[test]
    fn test_parse_job_log_empty_input() {
        let sections = parse_job_log_sections("");
        assert!(sections.is_empty());
    }

    #[tokio::test]
    async fn test_list_workflows_with_labels_empty_token_returns_error() {
        assert!(GitHubClient::new(Some(String::new())).is_err());
    }

    #[tokio::test]
    async fn annotation_body_limit_applies_to_streamed_bytes() {
        use axum::{body::Body, response::Response, routing::get, Router};
        let app = Router::new().route(
            "/",
            get(|| async {
                let stream = futures::stream::iter([
                    Ok::<_, std::io::Error>("1234"),
                    Ok::<_, std::io::Error>("5678"),
                ]);
                Response::new(Body::from_stream(stream))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = reqwest::get(format!("http://{address}/")).await.unwrap();
        assert!(read_bounded_response(response, 7, "fixture")
            .await
            .unwrap_err()
            .to_string()
            .contains("exceeds retrieval limit"));
        let response = reqwest::get(format!("http://{address}/")).await.unwrap();
        assert_eq!(
            read_bounded_response(response, 8, "fixture").await.unwrap(),
            b"12345678"
        );
        task.abort();
    }

    #[test]
    fn test_extract_annotation_message_with_cancellation() {
        let json = r#"[
            {"message": "Canceling since a higher priority waiting request exists", "annotation_level": "failure"},
            {"message": "The operation was canceled.", "annotation_level": "failure"}
        ]"#;
        let result = extract_annotation_message(json).unwrap();
        assert_eq!(
            result.as_deref(),
            Some("Canceling since a higher priority waiting request exists")
        );
    }

    #[test]
    fn test_extract_annotation_message_with_test_failure() {
        let json = r#"[
            {"message": "Process completed with exit code 1.", "annotation_level": "failure"}
        ]"#;
        let result = extract_annotation_message(json).unwrap();
        assert_eq!(
            result.as_deref(),
            Some("Process completed with exit code 1.")
        );
    }

    #[test]
    fn test_extract_annotation_message_empty_annotations() {
        let json = "[]";
        let result = extract_annotation_message(json).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_annotation_message_no_message_field() {
        let json = r#"[{"annotation_level": "failure"}]"#;
        let result = extract_annotation_message(json).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_annotation_message_null_message() {
        let json = r#"[{"message": null}]"#;
        let result = extract_annotation_message(json).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_annotation_message_invalid_json() {
        assert!(extract_annotation_message("not json").is_err());
    }

    #[test]
    fn test_extract_annotation_message_skips_null_finds_real() {
        let json = r#"[{"message": null, "annotation_level": "failure"}, {"message": "Warning", "annotation_level": "warning"}, {"message": "Real error", "annotation_level": "failure"}]"#;
        let result = extract_annotation_message(json).unwrap();
        assert_eq!(result.as_deref(), Some("Real error"));
    }
}
