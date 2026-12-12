//! Persistent, platform-neutral download queue and user preferences.
use crate::{filename_from_url, DownloadError, DownloadJob, JobState};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc, time::{SystemTime, UNIX_EPOCH}};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub id: u64,
    pub url: String,
    pub filename: String,
    pub state: JobState,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub created_at_unix: u64,
    pub error: Option<String>,
}

impl QueueEntry {
    fn new(id: u64, url: String, filename: String) -> Self {
        Self { id, url, filename, state: JobState::Queued, received_bytes: 0, total_bytes: None,
            created_at_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(), error: None }
    }
    pub fn progress(&self) -> Option<f32> {
        self.total_bytes.filter(|n| *n > 0).map(|n| (self.received_bytes as f64 / n as f64).min(1.0) as f32)
    }
    pub fn as_job(&self) -> DownloadJob {
        DownloadJob { url: self.url.clone(), filename: self.filename.clone(), state: self.state.clone(),
            received_bytes: self.received_bytes, total_bytes: self.total_bytes }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Maximum number of simultaneous transfers. Kept within a conservative range.
    pub max_concurrent: u8,
    pub wifi_only: bool,
    pub notifications: bool,
    pub default_directory: Option<String>,
}
impl Default for Preferences {
    fn default() -> Self { Self { max_concurrent: 3, wifi_only: false, notifications: true, default_directory: None } }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadQueue {
    pub entries: Vec<QueueEntry>,
    pub preferences: Preferences,
    next_id: u64,
}

/// Shared asynchronous cap for running transfers. Hold the returned permit for the
/// entire transfer lifetime; dropping it automatically frees a slot.
#[derive(Debug, Clone)]
pub struct TransferLimiter { semaphore: Arc<Semaphore> }
impl TransferLimiter {
    pub fn new(max_concurrent: u8) -> Self {
        Self { semaphore: Arc::new(Semaphore::new(max_concurrent.clamp(1, 10) as usize)) }
    }
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        self.semaphore.clone().acquire_owned().await
    }
    pub fn available_slots(&self) -> usize { self.semaphore.available_permits() }
}

#[derive(Debug, Error)]
pub enum QueueError {
    #[error(transparent)] Download(#[from] DownloadError),
    #[error("Queue item was not found")]
    NotFound,
    #[error("Invalid queue state transition")]
    InvalidTransition,
    #[error("Queue storage failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Queue data is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Queue identifier space is exhausted")]
    IdExhausted,
}

impl DownloadQueue {
    pub fn add(&mut self, url: &str) -> Result<u64, QueueError> {
        let filename = filename_from_url(url)?;
        self.next_id = self.next_id.checked_add(1).ok_or(QueueError::IdExhausted)?;
        if self.next_id == 0 { self.next_id = 1; }
        let id = self.next_id;
        self.entries.push(QueueEntry::new(id, url.to_owned(), filename));
        Ok(id)
    }

    /// Add a URL unless an equivalent URL already exists in the queue. Fragments
    /// are ignored because they are client-side identifiers, while query parameters
    /// remain significant (for example, signed download URLs).
    pub fn add_unique(&mut self, url: &str) -> Result<(u64, bool), QueueError> {
        // Keep validation and filename behavior identical to `add`.
        filename_from_url(url)?;
        let mut candidate = url::Url::parse(url).map_err(|_| crate::DownloadError::InvalidUrl)?;
        candidate.set_fragment(None);
        for entry in &self.entries {
            if let Ok(mut existing) = url::Url::parse(&entry.url) {
                existing.set_fragment(None);
                if existing == candidate { return Ok((entry.id, false)); }
            }
        }
        self.add(url).map(|id| (id, true))
    }
    pub fn remove(&mut self, id: u64) -> Result<QueueEntry, QueueError> {
        let i = self.entries.iter().position(|entry| entry.id == id).ok_or(QueueError::NotFound)?;
        Ok(self.entries.remove(i))
    }
    pub fn get_mut(&mut self, id: u64) -> Result<&mut QueueEntry, QueueError> {
        self.entries.iter_mut().find(|entry| entry.id == id).ok_or(QueueError::NotFound)
    }
    pub fn mark_downloading(&mut self, id: u64) -> Result<(), QueueError> {
        let entry = self.get_mut(id)?;
        if !matches!(entry.state, JobState::Queued | JobState::Failed) { return Err(QueueError::InvalidTransition); }
        entry.state = JobState::Downloading;
        entry.error = None;
        Ok(())
    }
    pub fn mark_queued(&mut self, id: u64) -> Result<(), QueueError> {
        let entry = self.get_mut(id)?;
        if entry.state != JobState::Downloading { return Err(QueueError::InvalidTransition); }
        entry.state = JobState::Queued;
        Ok(())
    }
    pub fn update_progress(&mut self, id: u64, received: u64, total: Option<u64>) -> Result<(), QueueError> {
        let entry = self.get_mut(id)?;
        if entry.state != JobState::Downloading { return Err(QueueError::InvalidTransition); }
        entry.received_bytes = received;
        entry.total_bytes = total;
        Ok(())
    }
    pub fn mark_completed(&mut self, id: u64, received: u64, total: Option<u64>) -> Result<(), QueueError> {
        let entry = self.get_mut(id)?;
        if entry.state != JobState::Downloading { return Err(QueueError::InvalidTransition); }
        entry.state = JobState::Completed;
        entry.received_bytes = received;
        entry.total_bytes = total;
        Ok(())
    }
    pub fn mark_failed(&mut self, id: u64, message: impl Into<String>) -> Result<(), QueueError> {
        let entry = self.get_mut(id)?;
        if entry.state != JobState::Downloading { return Err(QueueError::InvalidTransition); }
        entry.state = JobState::Failed;
        entry.error = Some(message.into());
        Ok(())
    }
    pub fn set_max_concurrent(&mut self, value: u8) { self.preferences.max_concurrent = value.clamp(1, 10); }

    /// Save using replace-after-write so a crash during serialization does not
    /// truncate the last valid queue snapshot.
    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), QueueError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) { tokio::fs::create_dir_all(parent).await?; }
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(".tmp");
        let tmp = std::path::PathBuf::from(temporary);
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(tmp, path).await?;
        Ok(())
    }
    pub async fn load(path: impl AsRef<Path>) -> Result<Self, QueueError> {
        match tokio::fs::read(path).await {
            Ok(bytes) => {
                let mut queue: Self = serde_json::from_slice(&bytes)?;
                // Active jobs cannot survive process death; make them retryable.
                for entry in &mut queue.entries {
                    if entry.state == JobState::Downloading { entry.state = JobState::Queued; }
                }
                queue.preferences.max_concurrent = queue.preferences.max_concurrent.clamp(1, 10);
                queue.next_id = queue.next_id.max(queue.entries.iter().map(|e| e.id).max().unwrap_or(0));
                Ok(queue)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_state_transitions_are_checked() {
        let mut queue = DownloadQueue::default();
        let id = queue.add("https://example.test/movie.mp4").unwrap();
        assert!(queue.mark_completed(id, 20, Some(20)).is_err());
        queue.mark_downloading(id).unwrap();
        queue.mark_queued(id).unwrap();
        queue.mark_downloading(id).unwrap();
        queue.mark_completed(id, 20, Some(20)).unwrap();
        assert_eq!(queue.entries[0].state, JobState::Completed);
    }
    #[test]
    fn duplicate_urls_ignore_fragments_but_keep_query_parameters_distinct() {
        let mut queue = DownloadQueue::default();
        let (first, inserted) = queue.add_unique("https://example.test/file.mp4#player").unwrap();
        assert!(inserted);
        let (same, inserted) = queue.add_unique("https://example.test/file.mp4#other").unwrap();
        assert_eq!(same, first);
        assert!(!inserted);
        let (_, inserted) = queue.add_unique("https://example.test/file.mp4?token=abc").unwrap();
        assert!(inserted);
        assert_eq!(queue.entries.len(), 2);
    }

    #[test]
    fn concurrency_is_bounded() {
        let mut queue = DownloadQueue::default();
        queue.set_max_concurrent(80);
        assert_eq!(queue.preferences.max_concurrent, 10);
        assert_eq!(TransferLimiter::new(0).available_slots(), 1);
        assert_eq!(TransferLimiter::new(80).available_slots(), 10);
    }
    #[tokio::test]
    async fn queue_round_trip_recovers_interrupted_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queue.json");
        let mut queue = DownloadQueue::default();
        let id = queue.add("https://example.test/file.bin").unwrap();
        queue.mark_downloading(id).unwrap();
        queue.save(&path).await.unwrap();
        let restored = DownloadQueue::load(&path).await.unwrap();
        assert_eq!(restored.entries[0].state, JobState::Queued);
        assert_eq!(restored.entries[0].url, "https://example.test/file.bin");
    }
}
