use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MAX_CACHE_ENTRIES: usize = 8;
const MAX_CACHED_LOG_BYTES: usize = 2 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    credential: [u8; 32],
    owner: String,
    repo: String,
    job_id: u64,
}

struct CacheEntry {
    raw_log: String,
    fetched_at: Instant,
}

#[derive(Clone)]
pub struct StepLogCache {
    entries: Arc<Mutex<HashMap<CacheKey, CacheEntry>>>,
    // A single fetch gate coalesces misses without holding the data lock over I/O.
    fetch: Arc<Mutex<()>>,
}

impl StepLogCache {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            fetch: Arc::new(Mutex::new(())),
        }
    }

    async fn cached(&self, key: &CacheKey) -> Option<String> {
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.fetched_at.elapsed() <= REFRESH_INTERVAL);
        entries.get(key).map(|entry| entry.raw_log.clone())
    }

    async fn insert(&self, key: CacheKey, raw_log: &str) {
        if raw_log.len() > MAX_CACHED_LOG_BYTES {
            return;
        }
        let mut entries = self.entries.lock().await;
        if entries.len() >= MAX_CACHE_ENTRIES && !entries.contains_key(&key) {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            key,
            CacheEntry {
                raw_log: raw_log.to_owned(),
                fetched_at: Instant::now(),
            },
        );
    }

    pub async fn get_or_fetch(
        &self,
        job_id: u64,
        gh: &crate::github::GitHubClient,
        owner: &str,
        repo: &str,
    ) -> anyhow::Result<String> {
        let key = CacheKey {
            credential: gh.credential_fingerprint(),
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            job_id,
        };
        if let Some(log) = self.cached(&key).await {
            return Ok(log);
        }
        let _fetch = tokio::time::timeout(Duration::from_secs(35), self.fetch.lock()).await?;
        if let Some(log) = self.cached(&key).await {
            return Ok(log);
        }
        let raw_log = gh.get_job_logs(owner, repo, job_id).await?;
        self.insert(key, &raw_log).await;
        Ok(raw_log)
    }
}

impl Default for StepLogCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(job_id: u64, credential: u8) -> CacheKey {
        CacheKey {
            credential: [credential; 32],
            owner: "owner".into(),
            repo: "repo".into(),
            job_id,
        }
    }

    #[tokio::test]
    async fn cache_is_scoped_to_credential_and_repository() {
        let cache = StepLogCache::new();
        cache.insert(key(1, 1), "private log").await;
        assert_eq!(
            cache.cached(&key(1, 1)).await.as_deref(),
            Some("private log")
        );
        assert!(cache.cached(&key(1, 2)).await.is_none());
        let mut other = key(1, 1);
        other.repo = "other".into();
        assert!(cache.cached(&other).await.is_none());
    }

    #[tokio::test]
    async fn cache_bounds_entries_and_expires_unfinished_jobs() {
        let cache = StepLogCache::new();
        for job in 0..20 {
            cache.insert(key(job, 1), "log").await;
        }
        assert_eq!(cache.entries.lock().await.len(), MAX_CACHE_ENTRIES);
        let expired = key(100, 1);
        cache.entries.lock().await.insert(
            expired.clone(),
            CacheEntry {
                raw_log: "stale".into(),
                fetched_at: Instant::now() - REFRESH_INTERVAL - Duration::from_secs(1),
            },
        );
        assert!(cache.cached(&expired).await.is_none());
    }

    #[tokio::test]
    async fn oversized_logs_are_not_retained() {
        let cache = StepLogCache::new();
        cache
            .insert(key(1, 1), &"x".repeat(MAX_CACHED_LOG_BYTES + 1))
            .await;
        assert!(cache.entries.lock().await.is_empty());
    }
}
