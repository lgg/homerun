use crate::runner::types::JobHistoryEntry;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;

const MAX_HISTORY_PER_RUNNER: usize = 100;

/// Load all job history from disk. Reads each `{runner_id}.json` file in the history directory.
pub fn load_all(history_dir: &Path) -> Result<HashMap<String, Vec<JobHistoryEntry>>> {
    if !history_dir.try_exists()? {
        return Ok(HashMap::new());
    }

    let mut result = HashMap::new();

    for entry in std::fs::read_dir(history_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }

        let runner_id = match path.file_stem().and_then(|s| s.to_str()) {
            Some(id) => id.to_string(),
            None => continue,
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "Cannot read runner history");
                continue;
            }
        };
        let entries = serde_json::from_str::<Vec<JobHistoryEntry>>(&content);
        match entries {
            Ok(mut entries) => {
                sort_history(&mut entries);
                result.insert(runner_id, entries);
            }
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "Cannot load runner history");
                let quarantine = path.with_extension(format!("corrupt-{}", uuid::Uuid::new_v4()));
                if let Err(error) = std::fs::rename(&path, &quarantine) {
                    tracing::error!(path = %path.display(), %error, "Cannot quarantine corrupt history");
                }
            }
        }
    }

    Ok(result)
}

/// Save a single runner's history to disk.
pub fn save(history_dir: &Path, runner_id: &str, entries: &[JobHistoryEntry]) -> Result<()> {
    std::fs::create_dir_all(history_dir)?;
    let path = history_dir.join(format!("{}.json", runner_id));
    match std::fs::read_to_string(&path) {
        Ok(existing) if serde_json::from_str::<Vec<JobHistoryEntry>>(&existing).is_err() => {
            let quarantine = path.with_extension(format!("corrupt-{}", uuid::Uuid::new_v4()));
            std::fs::rename(&path, &quarantine)
                .context("Cannot preserve corrupt history before saving")?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Cannot inspect previous history before saving"),
    }
    let content = serde_json::to_string_pretty(entries)?;
    crate::persistence::atomic_write(&path, content.as_bytes(), Some(0o600))
}

/// Completion writes are retriable, so uncertain directory durability must
/// remain dirty even when the new contents are already visible.
fn save_completion(history_dir: &Path, runner_id: &str, entries: &[JobHistoryEntry]) -> Result<()> {
    save(history_dir, runner_id, entries)?;
    crate::persistence::sync_parent(&history_dir.join(format!("{runner_id}.json")))
}

pub async fn save_completion_async(
    history_dir: &Path,
    runner_id: &str,
    entries: &[JobHistoryEntry],
) -> Result<()> {
    let directory = history_dir.to_path_buf();
    let id = runner_id.to_string();
    let entries = entries.to_vec();
    tokio::task::spawn_blocking(move || save_completion(&directory, &id, &entries))
        .await
        .context("history completion persistence task failed")?
}

pub async fn save_async(
    history_dir: &Path,
    runner_id: &str,
    entries: &[JobHistoryEntry],
) -> Result<()> {
    let history_dir = history_dir.to_path_buf();
    let runner_id = runner_id.to_string();
    let entries = entries.to_vec();
    tokio::task::spawn_blocking(move || save(&history_dir, &runner_id, &entries))
        .await
        .context("history persistence task failed")?
}

pub async fn load_all_async(history_dir: &Path) -> Result<HashMap<String, Vec<JobHistoryEntry>>> {
    let history_dir = history_dir.to_path_buf();
    tokio::task::spawn_blocking(move || load_all(&history_dir))
        .await
        .context("history loading task failed")?
}

/// Delete a runner's history file.
pub fn delete(history_dir: &Path, runner_id: &str) -> Result<()> {
    let path = history_dir.join(format!("{}.json", runner_id));
    // Commit deletion as an empty snapshot first. A crash or failed unlink
    // must not resurrect the previously acknowledged records.
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => anyhow::ensure!(metadata.is_file(), "History path is not a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if history_dir.try_exists()? {
                crate::persistence::sync_parent(&path)?;
            }
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    save_completion(history_dir, runner_id, &[])?;
    if let Err(error) = std::fs::remove_file(&path) {
        // The empty snapshot has already committed; cleanup is not a
        // failed deletion that would justify restoring the old records.
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, "Empty history snapshot could not be removed");
        }
    }
    if let Err(error) = crate::persistence::sync_parent(&path) {
        tracing::warn!(%error, "Empty history committed; unlink durability uncertain");
    }
    Ok(())
}

/// Extract the numeric run ID from a GitHub Actions run URL.
/// Handles both `…/runs/12345` and `…/runs/12345/job/67890`.
fn extract_run_id(run_url: &str) -> Option<u64> {
    let parts: Vec<&str> = run_url.split('/').collect();
    let runs_idx = parts.iter().position(|&p| p == "runs")?;
    parts.get(runs_idx + 1)?.parse().ok()
}

/// Public version of run-ID extraction for use by the re-run poller.
pub fn extract_run_id_from_url(run_url: &str) -> Option<u64> {
    extract_run_id(run_url)
}

/// Preserve existing unique nonzero IDs; repair legacy zero/duplicate IDs.
pub(super) fn repair_legacy_numbers(entries: &mut [JobHistoryEntry]) -> Result<bool> {
    let mut used = std::collections::HashSet::new();
    let mut next = entries
        .iter()
        .map(|entry| entry.job_number)
        .max()
        .unwrap_or(0);
    let mut changed = false;
    for entry in entries {
        if entry.job_number == 0 || !used.insert(entry.job_number) {
            next = next
                .checked_add(1)
                .context("History job number exhausted")?;
            entry.job_number = next;
            used.insert(next);
            changed = true;
        }
    }
    Ok(changed)
}

pub(super) fn completed_job(entry: &JobHistoryEntry) -> super::types::CompletedJob {
    super::types::CompletedJob {
        job_name: entry.job_name.clone(),
        succeeded: entry.succeeded,
        completed_at: entry.completed_at,
        duration_secs: (entry.completed_at - entry.started_at).num_seconds().max(0) as u64,
        branch: entry.branch.clone(),
        pr_number: entry.pr_number,
        run_url: entry.run_url.clone(),
        error_message: entry.error_message.clone(),
        latest_attempt: None, // legacy guessed cross-job links are not verified
        run_attempt: entry.run_attempt,
    }
}

fn sort_history(entries: &mut [JobHistoryEntry]) {
    entries.sort_by_key(|e| (e.completed_at, e.started_at, e.job_number));
}

/// Only an exact GitHub job URL plus observed start identifies a duplicate.
/// A shared workflow ID or job name is not evidence of a rerun.
fn job_identity(url: &str) -> Option<(&str, &str, u64, u64)> {
    let path = url.strip_prefix("https://github.com/")?;
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        [owner, repo, "actions", "runs", run, "job", job]
            if !owner.is_empty() && !repo.is_empty() =>
        {
            Some((owner, repo, run.parse().ok()?, job.parse().ok()?))
        }
        _ => None,
    }
}

pub fn append(entries: &mut Vec<JobHistoryEntry>, mut entry: JobHistoryEntry, _runner_name: &str) {
    if let Some(identity) = entry.run_url.as_deref().and_then(job_identity) {
        if let Some(pos) = entries.iter().position(|old| {
            old.started_at == entry.started_at
                && old.run_url.as_deref().and_then(job_identity) == Some(identity)
        }) {
            if entry.completed_at >= entries[pos].completed_at {
                entry.job_number = entries[pos].job_number;
                entries[pos] = entry;
                sort_history(entries);
            }
            return;
        }
    }

    entry.job_number = entries
        .iter()
        .map(|e| e.job_number)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    entries.push(entry);
    sort_history(entries);
    if entries.len() > MAX_HISTORY_PER_RUNNER {
        entries.drain(..entries.len() - MAX_HISTORY_PER_RUNNER);
    }
}

/// Compute the median duration (in seconds) of succeeded history entries matching `job_name`.
/// Returns `None` if there are no matching succeeded entries.
pub fn median_duration_secs(entries: &[JobHistoryEntry], job_name: &str) -> Option<u64> {
    let mut durations: Vec<u64> = entries
        .iter()
        .filter(|e| e.succeeded && e.job_name == job_name)
        .map(|e| (e.completed_at - e.started_at).num_seconds().max(0) as u64)
        .collect();

    if durations.is_empty() {
        return None;
    }

    durations.sort_unstable();
    let len = durations.len();
    let median = if len % 2 == 1 {
        durations[len / 2]
    } else {
        (durations[len / 2 - 1] + durations[len / 2]) / 2
    };

    Some(median)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::steps::{StepInfo, StepStatus};
    use chrono::Utc;
    use tempfile::TempDir;

    fn make_entry(job_name: &str) -> JobHistoryEntry {
        JobHistoryEntry {
            job_name: job_name.to_string(),
            started_at: Utc::now(),
            completed_at: Utc::now(),
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }
    }

    #[test]
    fn completion_retry_preserves_observed_job_identity() {
        let tmp = TempDir::new().unwrap();
        let entry = make_entry("completed");
        let mut entries = Vec::new();
        append(&mut entries, entry, "runner");
        save_completion(tmp.path(), "runner", &entries).unwrap();
        save_completion(tmp.path(), "runner", &entries).unwrap();
        let loaded = load_all(tmp.path()).unwrap();
        assert_eq!(loaded["runner"].len(), 1);
        assert_eq!(loaded["runner"][0].job_number, entries[0].job_number);
    }

    #[test]
    fn test_save_and_load() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("history");

        let entries = vec![make_entry("job-1"), make_entry("job-2")];
        save(&history_dir, "runner-abc", &entries).unwrap();

        let loaded = load_all(&history_dir).unwrap();
        assert_eq!(loaded.len(), 1);
        let runner_entries = loaded.get("runner-abc").unwrap();
        assert_eq!(runner_entries.len(), 2);
        assert_eq!(runner_entries[0].job_name, "job-1");
        assert_eq!(runner_entries[1].job_name, "job-2");
    }

    #[test]
    fn corrupt_history_does_not_hide_other_runners() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        std::fs::write(path.join("broken.json"), "{bad json").unwrap();
        std::fs::write(path.join("healthy.json"), "[]").unwrap();
        let loaded = load_all(path).unwrap();
        assert!(loaded.contains_key("healthy"));
        assert!(!loaded.contains_key("broken"));
        assert!(std::fs::read_dir(path).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("broken.corrupt-")
        }));
    }

    #[test]
    fn test_load_empty_dir() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("history");
        std::fs::create_dir_all(&history_dir).unwrap();

        let loaded = load_all(&history_dir).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn test_load_nonexistent_dir() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("nonexistent");

        let loaded = load_all(&history_dir).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn test_delete_history() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("history");

        let entries = vec![make_entry("job-1")];
        save(&history_dir, "runner-xyz", &entries).unwrap();

        let file_path = history_dir.join("runner-xyz.json");
        assert!(file_path.exists());

        delete(&history_dir, "runner-xyz").unwrap();
        assert!(!file_path.exists());
    }

    #[test]
    fn test_delete_nonexistent_is_ok() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("history");

        // Should not error even if file doesn't exist
        let result = delete(&history_dir, "runner-does-not-exist");
        assert!(result.is_ok());
    }

    #[test]
    fn test_append_caps_at_max() {
        let mut entries: Vec<JobHistoryEntry> = Vec::new();

        for i in 0..110 {
            append(
                &mut entries,
                make_entry(&format!("job-{}", i)),
                "test-runner",
            );
        }

        assert_eq!(entries.len(), MAX_HISTORY_PER_RUNNER);
        // Oldest entries should have been removed; first remaining should be job-10
        assert_eq!(entries[0].job_name, "job-10");
        assert_eq!(entries[99].job_name, "job-109");
    }

    #[test]
    fn test_median_duration_no_entries() {
        let entries: Vec<JobHistoryEntry> = vec![];
        assert_eq!(median_duration_secs(&entries, "build"), None);
    }

    #[test]
    fn test_median_duration_no_succeeded_entries() {
        let now = Utc::now();
        let entries = vec![JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(120),
            completed_at: now,
            succeeded: false,
            branch: None,
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }];
        assert_eq!(median_duration_secs(&entries, "build"), None);
    }

    #[test]
    fn test_median_duration_single_entry() {
        let now = Utc::now();
        let entries = vec![JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(300),
            completed_at: now,
            succeeded: true,
            branch: None,
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }];
        assert_eq!(median_duration_secs(&entries, "build"), Some(300));
    }

    #[test]
    fn test_median_duration_odd_count() {
        let now = Utc::now();
        let make = |secs: i64| JobHistoryEntry {
            job_name: "test".to_string(),
            started_at: now - chrono::Duration::seconds(secs),
            completed_at: now,
            succeeded: true,
            branch: None,
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };
        let entries = vec![make(100), make(200), make(300)];
        assert_eq!(median_duration_secs(&entries, "test"), Some(200));
    }

    #[test]
    fn test_median_duration_even_count() {
        let now = Utc::now();
        let make = |secs: i64| JobHistoryEntry {
            job_name: "test".to_string(),
            started_at: now - chrono::Duration::seconds(secs),
            completed_at: now,
            succeeded: true,
            branch: None,
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };
        let entries = vec![make(100), make(200), make(300), make(400)];
        // median of [100, 200, 300, 400] = (200 + 300) / 2 = 250
        assert_eq!(median_duration_secs(&entries, "test"), Some(250));
    }

    #[test]
    fn test_median_duration_filters_by_job_name() {
        let now = Utc::now();
        let make = |name: &str, secs: i64| JobHistoryEntry {
            job_name: name.to_string(),
            started_at: now - chrono::Duration::seconds(secs),
            completed_at: now,
            succeeded: true,
            branch: None,
            pr_number: None,
            run_url: None,
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };
        let entries = vec![make("build", 100), make("test", 500), make("build", 300)];
        assert_eq!(median_duration_secs(&entries, "build"), Some(200));
        assert_eq!(median_duration_secs(&entries, "test"), Some(500));
    }

    #[test]
    fn test_median_duration_ignores_failed() {
        let now = Utc::now();
        let entries = vec![
            JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(100),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            },
            JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(9999),
                completed_at: now,
                succeeded: false, // should be ignored
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            },
            JobHistoryEntry {
                job_name: "build".to_string(),
                started_at: now - chrono::Duration::seconds(300),
                completed_at: now,
                succeeded: true,
                branch: None,
                pr_number: None,
                run_url: None,
                error_message: None,
                steps: vec![],
                latest_attempt: None,
                run_attempt: None,
                job_number: 0,
            },
        ];
        assert_eq!(median_duration_secs(&entries, "build"), Some(200));
    }

    #[test]
    fn test_save_load_roundtrip_with_steps() {
        let tmp = TempDir::new().unwrap();
        let history_dir = tmp.path().join("history");

        let entry = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: Utc::now(),
            completed_at: Utc::now(),
            succeeded: true,
            branch: Some("feature/test".to_string()),
            pr_number: Some(42),
            run_url: Some("https://github.com/owner/repo/actions/runs/123".to_string()),
            error_message: None,
            steps: vec![
                StepInfo {
                    number: 1,
                    name: "Checkout".to_string(),
                    status: StepStatus::Succeeded,
                    started_at: Some(Utc::now()),
                    completed_at: Some(Utc::now()),
                },
                StepInfo {
                    number: 2,
                    name: "Build".to_string(),
                    status: StepStatus::Failed,
                    started_at: Some(Utc::now()),
                    completed_at: None,
                },
            ],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        save(&history_dir, "runner-steps", std::slice::from_ref(&entry)).unwrap();
        let loaded = load_all(&history_dir).unwrap();

        let runner_entries = loaded.get("runner-steps").unwrap();
        assert_eq!(runner_entries.len(), 1);

        let loaded_entry = &runner_entries[0];
        assert_eq!(loaded_entry.job_name, entry.job_name);
        assert_eq!(loaded_entry.steps.len(), 2);
        assert_eq!(loaded_entry.steps[0].name, "Checkout");
        assert_eq!(loaded_entry.steps[0].status, StepStatus::Succeeded);
        assert_eq!(loaded_entry.steps[1].name, "Build");
        assert_eq!(loaded_entry.steps[1].status, StepStatus::Failed);
        assert_eq!(loaded_entry.pr_number, Some(42));
        assert_eq!(
            loaded_entry.run_url,
            Some("https://github.com/owner/repo/actions/runs/123".to_string())
        );
    }

    #[test]
    fn test_extract_run_id_simple() {
        assert_eq!(
            extract_run_id("https://github.com/owner/repo/actions/runs/12345"),
            Some(12345)
        );
    }

    #[test]
    fn test_extract_run_id_with_job() {
        assert_eq!(
            extract_run_id("https://github.com/owner/repo/actions/runs/12345/job/67890"),
            Some(12345)
        );
    }

    #[test]
    fn test_extract_run_id_invalid() {
        assert_eq!(extract_run_id("not-a-url"), None);
        assert_eq!(extract_run_id("https://github.com/owner/repo"), None);
    }

    #[test]
    fn test_append_preserves_distinct_job_ids_with_same_name() {
        let now = Utc::now();
        let mut entries = vec![JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(600),
            completed_at: now - chrono::Duration::seconds(300),
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/100/job/200".to_string()),
            error_message: Some("Process completed with exit code 1.".to_string()),
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }];

        // Re-run: same run_id (100), same job_name, different job_id (999)
        let rerun_entry = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(120),
            completed_at: now,
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/100/job/999".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        append(&mut entries, rerun_entry, "test-runner");

        assert_eq!(entries.len(), 2);
        assert!(!entries[0].succeeded);
        assert!(entries[1].succeeded);
        assert!(entries[0].latest_attempt.is_none());
        assert!(entries[1].latest_attempt.is_none());
    }

    #[test]
    fn test_append_does_not_replace_different_run_id() {
        let now = Utc::now();
        let mut entries = vec![JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(600),
            completed_at: now - chrono::Duration::seconds(300),
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/100/job/200".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }];

        // Different run_id (999), same job_name
        let new_entry = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(120),
            completed_at: now,
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/999/job/888".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        append(&mut entries, new_entry, "test-runner");

        // Should append, not replace
        assert_eq!(entries.len(), 2);
        assert!(!entries[0].succeeded);
        assert!(entries[1].succeeded);
    }

    #[test]
    fn test_append_does_not_replace_different_job_name_same_run_id() {
        let now = Utc::now();
        let mut entries = vec![JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(600),
            completed_at: now - chrono::Duration::seconds(300),
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/100/job/200".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        }];

        // Same run_id (100), different job_name
        let new_entry = JobHistoryEntry {
            job_name: "test".to_string(),
            started_at: now - chrono::Duration::seconds(120),
            completed_at: now,
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/owner/repo/actions/runs/100/job/300".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };

        append(&mut entries, new_entry, "test-runner");

        // Should append — different jobs from the same run are separate entries
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].job_name, "build");
        assert_eq!(entries[1].job_name, "test");
    }

    #[test]
    fn test_append_no_run_url_still_appends() {
        let mut entries = vec![make_entry("build")];
        let mut new_entry = make_entry("build");
        new_entry.run_url = None;

        append(&mut entries, new_entry, "test-runner");

        // Without run_url we can't detect re-runs, so always append
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn test_latest_attempt_serialization_roundtrip() {
        let now = Utc::now();
        let entry = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(300),
            completed_at: now,
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/200".to_string()),
            error_message: Some("exit code 1".to_string()),
            steps: vec![],
            run_attempt: None,
            latest_attempt: Some(crate::runner::types::RunAttempt {
                attempt: 2,
                succeeded: true,
                runner_name: "runner-2".to_string(),
                completed_at: now,
                run_url: Some("https://github.com/o/r/actions/runs/100/job/500".to_string()),
            }),
            job_number: 0,
        };

        let json = serde_json::to_string(&entry).unwrap();
        let back: JobHistoryEntry = serde_json::from_str(&json).unwrap();
        assert!(back.latest_attempt.is_some());
        let attempt = back.latest_attempt.unwrap();
        assert_eq!(attempt.attempt, 2);
        assert!(attempt.succeeded);
        assert_eq!(attempt.runner_name, "runner-2");
    }

    #[test]
    fn legacy_backfill_preserves_unique_ids_and_repairs_collisions() {
        let mut entries = vec![
            make_entry("a"),
            make_entry("b"),
            make_entry("c"),
            make_entry("d"),
        ];
        entries[0].job_number = 4;
        entries[2].job_number = 4;
        entries[3].job_number = 8;
        assert!(repair_legacy_numbers(&mut entries).unwrap());
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.job_number)
                .collect::<Vec<_>>(),
            vec![4, 9, 10, 8]
        );
        assert!(!repair_legacy_numbers(&mut entries).unwrap());
    }

    #[test]
    fn test_latest_attempt_none_by_default_in_old_json() {
        let json = r#"{
            "job_name": "build",
            "started_at": "2026-03-24T10:00:00Z",
            "completed_at": "2026-03-24T10:05:00Z",
            "succeeded": false,
            "run_url": "https://github.com/o/r/actions/runs/100/job/200",
            "steps": []
        }"#;
        let entry: JobHistoryEntry = serde_json::from_str(json).unwrap();
        assert!(entry.latest_attempt.is_none());
        assert_eq!(entry.job_number, 0);
    }

    #[test]
    fn test_extract_run_id_from_url_public() {
        assert_eq!(
            extract_run_id_from_url("https://github.com/o/r/actions/runs/42"),
            Some(42)
        );
        assert_eq!(
            extract_run_id_from_url("https://github.com/o/r/actions/runs/42/job/99"),
            Some(42)
        );
        assert_eq!(extract_run_id_from_url("not-a-url"), None);
    }

    #[test]
    fn test_append_assigns_job_number() {
        let mut entries: Vec<JobHistoryEntry> = Vec::new();
        append(&mut entries, make_entry("job-a"), "runner-1");
        assert_eq!(entries[0].job_number, 1);

        append(&mut entries, make_entry("job-b"), "runner-1");
        assert_eq!(entries[1].job_number, 2);

        append(&mut entries, make_entry("job-c"), "runner-1");
        assert_eq!(entries[2].job_number, 3);
    }

    #[test]
    fn test_distinct_job_attempt_gets_new_number() {
        let now = Utc::now();
        let mut entries = vec![];

        // First job gets number 1
        let entry1 = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(600),
            completed_at: now - chrono::Duration::seconds(300),
            succeeded: false,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/200".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };
        append(&mut entries, entry1, "runner-1");
        assert_eq!(entries[0].job_number, 1);

        // A distinct job ID receives its own number
        let rerun = JobHistoryEntry {
            job_name: "build".to_string(),
            started_at: now - chrono::Duration::seconds(60),
            completed_at: now,
            succeeded: true,
            branch: Some("main".to_string()),
            pr_number: None,
            run_url: Some("https://github.com/o/r/actions/runs/100/job/999".to_string()),
            error_message: None,
            steps: vec![],
            latest_attempt: None,
            run_attempt: None,
            job_number: 0,
        };
        append(&mut entries, rerun, "runner-1");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].job_number, 1);
        assert_eq!(entries[1].job_number, 2);
        assert!(entries[1].succeeded);
    }
    #[test]
    fn completion_order_and_exact_duplicate_identity() {
        let mut late = make_entry("build");
        late.run_url = Some("https://github.com/o/r/actions/runs/10/job/12".into());
        let mut early = late.clone();
        early.run_url = Some("https://github.com/o/r/actions/runs/10/job/11".into());
        early.started_at -= chrono::Duration::minutes(2);
        early.completed_at -= chrono::Duration::minutes(1);
        let mut entries = vec![];
        append(&mut entries, late.clone(), "");
        append(&mut entries, early, "");
        append(&mut entries, late, "");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].completed_at < entries[1].completed_at);
        assert_eq!(entries[1].job_number, 1);
    }
}
