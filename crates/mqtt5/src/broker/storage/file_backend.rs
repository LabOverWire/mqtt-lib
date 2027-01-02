//! File-based storage backend for MQTT broker persistence
//!
//! Provides durable storage using organized file structure with atomic operations.

use super::session_log::{sync_directory, SessionChange, SessionLog, LOG_FILE};
use super::write_behind::{InflightKey, WriteBatch, WriteBehind};
use super::{
    ClientSession, InflightDirection, InflightMessage, QueueHandle, QueueLimits, QueueRegistry,
    QueuedMessage, RetainedMessage, StorageBackend, SEQ_FLOOR,
};
use crate::error::{MqttError, Result};
use crate::validation::{is_valid_topic_name, topic_matches_filter};
use serde_json;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tracing::{debug, info, warn};

/// How long an inflight or queued row may sit unwritten so that its remove can cancel it.
const INFLIGHT_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);
enum QueueFileName {
    Seq(u64),
    Legacy { ts: u64, seq: u64 },
}

fn parse_queue_file_stem(stem: &str) -> Option<QueueFileName> {
    match stem.split_once('_') {
        Some((ts, seq)) => Some(QueueFileName::Legacy {
            ts: ts.parse().ok()?,
            seq: seq.parse().ok()?,
        }),
        None => stem.parse().ok().map(QueueFileName::Seq),
    }
}

/// Disambiguates concurrent writes to the same destination path.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Storage format version
///
/// IMPORTANT: Only increment this version when the storage format changes:
/// - Modifying `RetainedMessage`, `ClientSession`, or `QueuedMessage` struct fields
/// - Changing file naming scheme (`topic_to_filename`, queue file names)
/// - Changing directory structure (retained/, sessions/, queues/)
///
/// Version History:
/// - 1: Initial version (0.10.0)
/// - 2: Sessions in one group-committed log, `sessions/sessions.log` (0.42.0); version 1
///   directories are migrated on open
/// - 3: Retained file names percent-encode every byte except `a-z`, `0-9`, `-`, `_` and `.`, so
///   topics that differ only in case or Unicode normalization get distinct files on file systems
///   that fold them; a name longer than 200 bytes is replaced by `~` and the topic's SHA-256 in
///   hex, and the topic is read from the file; version 1 and 2 retained files are renamed on open
const STORAGE_VERSION: &str = "3";
const SESSION_FILES_STORAGE_VERSION: &str = "1";
const CASE_FOLDED_NAMES_STORAGE_VERSION: &str = "2";
const MAX_ENCODED_TOPIC_LEN: usize = 200;
const RETAINED_STAGING_DIR: &str = ".migrating";

type DeletionRank = ((bool, u64), bool, Reverse<usize>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetainedMigration {
    Complete,
    Incomplete,
}

enum StagedFile {
    Moved,
    Restored,
    Waiting,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetainedRenames {
    All,
    Unfinished,
    Undecodable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoredVersion {
    SessionFiles,
    CaseFoldedNames,
    Current,
}

enum WriterRequest {
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

impl WriterRequest {
    fn into_reply(self) -> oneshot::Sender<()> {
        match self {
            Self::Flush(done) | Self::Shutdown(done) => done,
        }
    }
}

struct DirectoryLock(std::fs::File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        if let Err(e) = self.0.unlock() {
            warn!("Failed to release storage directory lock: {e}");
        }
    }
}

/// File-based storage backend; session writes are group-committed to one log
pub struct FileBackend {
    directory_lock: Option<Arc<DirectoryLock>>,
    retained_dir: PathBuf,
    retained_expiry: RwLock<()>,
    retained_migration: RetainedMigration,
    unmigrated_left: AtomicBool,
    queues_dir: PathBuf,
    inflight_dir: PathBuf,
    sessions: SessionLog,
    queues: QueueRegistry,
    write_behind: Arc<WriteBehind>,
    queue_writer: mpsc::Sender<WriterRequest>,
    final_batch_taken: Arc<AtomicBool>,
}

impl Drop for FileBackend {
    fn drop(&mut self) {
        if self.final_batch_taken.load(Ordering::Acquire) || self.queue_writer.is_closed() {
            let unwritten = self.write_behind.take_batch();
            let (queued, inflight) = (unwritten.queue.len(), unwritten.inflight.len());
            if queued + inflight > 0 {
                warn!(
                    queued,
                    inflight,
                    "Storage writes issued after the queue writer stopped were not persisted"
                );
            }
        } else if self
            .directory_lock
            .as_ref()
            .is_some_and(|lock| Arc::strong_count(lock) > 1)
        {
            debug!("Storage directory stays locked until the queue writer finishes");
        }
    }
}

impl FileBackend {
    /// Create new file storage backend
    ///
    /// # Errors
    ///
    /// Returns error if directories cannot be created or version mismatch detected
    pub async fn new(base_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_queue_limits(base_dir, QueueLimits::default()).await
    }

    /// # Errors
    ///
    /// Returns error if directories cannot be created or version mismatch detected
    pub async fn with_queue_limits(
        base_dir: impl AsRef<Path>,
        limits: QueueLimits,
    ) -> Result<Self> {
        let base_dir = base_dir.as_ref().to_path_buf();
        let directory_lock = Self::lock_storage_dir(&base_dir)
            .await?
            .map(|lock| Arc::new(DirectoryLock(lock)));
        let retained_dir = base_dir.join("retained");
        let sessions_dir = base_dir.join("sessions");
        let queues_dir = base_dir.join("queues");
        let inflight_dir = base_dir.join("inflight");

        let stored_version = Self::check_storage_version(&base_dir).await?;

        for dir in [&retained_dir, &sessions_dir, &queues_dir, &inflight_dir] {
            fs::create_dir_all(dir).await.map_err(|e| {
                MqttError::Configuration(format!("Failed to create dir {}: {e}", dir.display()))
            })?;
        }
        let sessions =
            SessionLog::open(sessions_dir, stored_version == StoredVersion::SessionFiles).await?;
        if stored_version == StoredVersion::SessionFiles {
            Self::write_storage_version(&base_dir, CASE_FOLDED_NAMES_STORAGE_VERSION).await?;
        }
        let scope = match (
            stored_version == StoredVersion::Current,
            retained_dir.join(RETAINED_STAGING_DIR).exists(),
        ) {
            (true, false) => RetainedRenames::Undecodable,
            (true, true) => RetainedRenames::Unfinished,
            (false, _) => RetainedRenames::All,
        };
        let retained_migration =
            Self::rename_retained_files(base_dir.clone(), retained_dir.clone(), scope).await?;
        if retained_migration == RetainedMigration::Incomplete {
            warn!(
                "Some retained files kept their old names; they are served under the topic they \
                 hold, and every start retries the renames"
            );
        }

        let write_behind = Arc::new(WriteBehind::default());
        let (writer_tx, writer_rx) = mpsc::channel(4);
        let final_batch_taken = Arc::new(AtomicBool::new(false));
        tokio::spawn(Self::run_queue_writer(
            queues_dir.clone(),
            inflight_dir.clone(),
            Arc::clone(&write_behind),
            writer_rx,
            directory_lock.clone(),
            Arc::clone(&final_batch_taken),
        ));

        let backend = Self {
            directory_lock,
            retained_dir,
            retained_expiry: RwLock::new(()),
            queues_dir,
            inflight_dir,
            retained_migration,
            unmigrated_left: AtomicBool::new(retained_migration == RetainedMigration::Incomplete),
            sessions,
            queues: QueueRegistry::new(limits, Some(Arc::clone(&write_behind))),
            write_behind,
            queue_writer: writer_tx,
            final_batch_taken,
        };
        backend.scan_queues().await?;

        info!(
            "Initialized file storage backend at: {}",
            base_dir.display()
        );

        Ok(backend)
    }

    /// Rebuilds every client's queue index from disk, migrating legacy `{ts}_{seq}` names to
    /// `{seq:020}` so directory order is sequence order, and raises the sequence counter above
    /// everything found.
    async fn scan_queues(&self) -> Result<()> {
        let mut max_seq = 0u64;
        let mut client_dirs = match fs::read_dir(&self.queues_dir).await {
            Ok(dirs) => dirs,
            Err(e) => {
                warn!(
                    "Queues directory {} is unreadable ({e}); starting with empty queues",
                    self.queues_dir.display()
                );
                return Ok(());
            }
        };
        loop {
            let entry = match client_dirs.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    warn!("Stopped scanning queue directories: {e}");
                    break;
                }
            };
            let client_dir = entry.path();
            if !fs::metadata(&client_dir).await.is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let Some(client_id) = client_dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let files = match self.list_files(&client_dir, "json").await {
                Ok(files) => files,
                Err(e) => {
                    warn!(client_id, "Skipping unreadable queue directory: {e}");
                    continue;
                }
            };
            let mut new_format: Vec<(u64, PathBuf)> = Vec::new();
            let mut legacy: Vec<(u64, u64, PathBuf)> = Vec::new();
            for path in files {
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                match parse_queue_file_stem(stem) {
                    Some(QueueFileName::Seq(seq)) => new_format.push((seq, path)),
                    Some(QueueFileName::Legacy { ts, seq }) => legacy.push((ts, seq, path)),
                    None => warn!("Ignoring unrecognised queue file {}", path.display()),
                }
            }
            if !legacy.is_empty() {
                let floor = new_format
                    .iter()
                    .map(|(seq, _)| *seq)
                    .min()
                    .unwrap_or(SEQ_FLOOR)
                    .min(SEQ_FLOOR);
                legacy.sort_by_key(|(ts, seq, _)| (*ts, *seq));
                let count = legacy.len() as u64;
                let first = floor.checked_sub(count).unwrap_or(SEQ_FLOOR);
                for (index, (_, _, path)) in legacy.into_iter().enumerate() {
                    let seq = first + index as u64;
                    let target = client_dir.join(format!("{seq:020}.json"));
                    match fs::rename(&path, &target).await {
                        Ok(()) => new_format.push((seq, target)),
                        Err(e) => warn!(
                            "Could not migrate queue file {} to {}: {e}",
                            path.display(),
                            target.display()
                        ),
                    }
                }
                info!(
                    client_id,
                    migrated = count,
                    "Migrated legacy queue file names"
                );
            }
            new_format.sort_by_key(|(seq, _)| *seq);
            let queue = self.queues.handle(client_id);
            for (seq, path) in new_format {
                let Ok(Some(mut message)) = self.read_file::<QueuedMessage>(path.clone()).await
                else {
                    continue;
                };
                message.recompute_expiry();
                queue.push_scanned(seq, path, &message);
                max_seq = max_seq.max(seq);
            }
        }
        self.queues.seed_seq(max_seq);
        Ok(())
    }

    async fn run_queue_writer(
        queues_dir: PathBuf,
        inflight_dir: PathBuf,
        write_behind: Arc<WriteBehind>,
        mut requests: mpsc::Receiver<WriterRequest>,
        directory_lock: Option<Arc<DirectoryLock>>,
        final_batch_taken: Arc<AtomicBool>,
    ) {
        let mut settle = tokio::time::interval(INFLIGHT_SETTLE);
        settle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let shutdown_reply = loop {
            let request = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => Some(request),
                    None => break None,
                },
                () = write_behind.filled() => None,
                _ = settle.tick() => None,
            };
            match request {
                Some(WriterRequest::Shutdown(done)) => break Some(done),
                Some(WriterRequest::Flush(done)) => {
                    Self::write_out(&queues_dir, &inflight_dir, write_behind.take_batch()).await;
                    if done.send(()).is_err() {
                        debug!("Flush requester stopped waiting");
                    }
                }
                None => {
                    Self::write_out(&queues_dir, &inflight_dir, write_behind.take_batch()).await;
                }
            }
        };
        let final_batch = write_behind.take_batch();
        final_batch_taken.store(true, Ordering::Release);
        Self::write_out(&queues_dir, &inflight_dir, final_batch).await;
        requests.close();
        drop(directory_lock);
        let waiting = shutdown_reply
            .into_iter()
            .chain(std::iter::from_fn(|| requests.try_recv().ok()).map(WriterRequest::into_reply));
        for done in waiting {
            if done.send(()).is_err() {
                debug!("Requester stopped waiting for the queue writer to finish");
            }
        }
    }

    async fn write_out(queues_dir: &Path, inflight_dir: &Path, batch: WriteBatch) {
        for client_id in batch.emptied_inflight {
            match fs::remove_dir(inflight_dir.join(&client_id)).await {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(e) => warn!(client_id, "Failed to remove empty inflight directory: {e}"),
            }
        }
        for client_id in batch.cleared_inflight {
            match fs::remove_dir_all(inflight_dir.join(&client_id)).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(client_id, "Failed to remove inflight directory: {e}"),
            }
        }
        for key in batch.expired_inflight {
            if batch.inflight.contains_key(&key) {
                continue;
            }
            let path = Self::inflight_path(inflight_dir, &key);
            let still_expired = fs::read(&path).await.is_ok_and(|data| {
                serde_json::from_slice::<InflightMessage>(&data).is_ok_and(|m| m.is_expired())
            });
            if still_expired {
                Self::remove_if_present(&path, || {
                    warn!(
                        client_id = key.0,
                        packet_id = key.1,
                        "Failed to delete expired inflight file"
                    );
                })
                .await;
            }
        }
        for ((client_id, seq), entry) in batch.queue {
            let path = queues_dir.join(&client_id).join(format!("{seq:020}.json"));
            match entry {
                Some(body) => {
                    if let Err(e) = Self::write_atomic(path, &*body, false).await {
                        warn!(client_id, seq, "Failed to persist queued message: {e}");
                    }
                }
                None => {
                    Self::remove_if_present(&path, || {
                        warn!(client_id, seq, "Failed to delete queued message file");
                    })
                    .await;
                }
            }
        }
        for (key, entry) in batch.inflight {
            let path = Self::inflight_path(inflight_dir, &key);
            match entry {
                Some(message) => {
                    if let Err(e) = Self::write_atomic(path, &*message, false).await {
                        warn!(
                            client_id = key.0,
                            packet_id = key.1,
                            "Failed to persist inflight message: {e}"
                        );
                    }
                }
                None => {
                    Self::remove_if_present(&path, || {
                        warn!(
                            client_id = key.0,
                            packet_id = key.1,
                            "Failed to delete inflight file"
                        );
                    })
                    .await;
                }
            }
        }
    }

    /// Deletes `path`, ignoring a missing file and reporting any other error via `on_error`.
    async fn remove_if_present(path: &Path, on_error: impl FnOnce()) {
        match fs::remove_file(path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => on_error(),
        }
    }

    fn inflight_path(inflight_dir: &Path, key: &InflightKey) -> PathBuf {
        let direction_tag = match key.2 {
            InflightDirection::Inbound => "inbound",
            InflightDirection::Outbound => "outbound",
        };
        inflight_dir
            .join(&key.0)
            .join(format!("{direction_tag}_{}.json", key.1))
    }

    #[cfg(test)]
    pub(crate) async fn pause_session_writes(&self) -> impl Sized {
        self.sessions.pause_writes().await
    }

    #[cfg(test)]
    pub(crate) async fn break_next_session_write(&self) {
        self.sessions.break_next_write().await;
    }

    #[cfg(test)]
    pub(crate) async fn session_flushes(&self) -> u64 {
        self.sessions.flushes().await
    }

    /// # Errors
    /// Never fails; session writes are durable before they are acknowledged.
    pub async fn shutdown(&self) -> Result<()> {
        let (done_tx, done_rx) = oneshot::channel();
        let replied = self
            .queue_writer
            .send(WriterRequest::Shutdown(done_tx))
            .await
            .is_ok()
            && done_rx.await.is_ok();
        if replied {
            return Ok(());
        }
        let unwritten = self.write_behind.pending_writes();
        match (unwritten, self.final_batch_taken.load(Ordering::Acquire)) {
            (0, _) => debug!("Queue writer already stopped; nothing is left to write"),
            (_, true) => warn!(
                unwritten,
                "Storage writes issued after the queue writer shut down are not persisted"
            ),
            (_, false) => warn!(
                unwritten,
                "Queue writer stopped before its shutdown flush; unwritten storage writes are not persisted"
            ),
        }
        Ok(())
    }

    async fn lock_storage_dir(base_dir: &Path) -> Result<Option<std::fs::File>> {
        fs::create_dir_all(base_dir).await.map_err(|e| {
            MqttError::Configuration(format!(
                "Failed to create storage dir {}: {e}",
                base_dir.display()
            ))
        })?;
        let lock_path = base_dir.join(".lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| {
                MqttError::Configuration(format!(
                    "Failed to open storage lock {}: {e}",
                    lock_path.display()
                ))
            })?;
        let attempt = lock.try_lock();
        Self::directory_lock_outcome(lock, attempt, base_dir)
    }

    fn directory_lock_outcome(
        lock: std::fs::File,
        attempt: std::result::Result<(), std::fs::TryLockError>,
        base_dir: &Path,
    ) -> Result<Option<std::fs::File>> {
        match attempt {
            Ok(()) => Ok(Some(lock)),
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                warn!(
                    "File locking is not supported for storage directory {}; starting without the directory lock, so another broker could share it: {e}",
                    base_dir.display()
                );
                Ok(None)
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(MqttError::Configuration(format!(
                "Storage directory {} is already in use by another broker",
                base_dir.display()
            ))),
            Err(std::fs::TryLockError::Error(e)) => Err(MqttError::Configuration(format!(
                "Failed to lock storage directory {}: {e}",
                base_dir.display()
            ))),
        }
    }

    /// Waits until every queued-message write and delete issued so far has reached disk.
    pub async fn flush_queue_writes(&self) {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .queue_writer
            .send(WriterRequest::Flush(done_tx))
            .await
            .is_err()
        {
            debug!("Queue writer has stopped; nothing to flush");
            return;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), done_rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => debug!("Queue writer stopped before the flush finished"),
            Err(_) => warn!("Queue flush did not finish within 5 s"),
        }
    }

    async fn check_storage_version(base_dir: &Path) -> Result<StoredVersion> {
        let version_file = base_dir.join(".storage_version");

        if !version_file.exists() && base_dir.join("sessions").join(LOG_FILE).exists() {
            info!("Storage has a session log but no version; migrating it to {STORAGE_VERSION}");
            return Ok(StoredVersion::CaseFoldedNames);
        }

        if !version_file.exists()
            && (base_dir.join("retained").exists() || base_dir.join("sessions").exists())
        {
            info!("Storage has data but no version; migrating it to {STORAGE_VERSION}");
            return Ok(StoredVersion::SessionFiles);
        }

        if !version_file.exists() {
            fs::create_dir_all(base_dir).await.map_err(|e| {
                MqttError::Configuration(format!("Failed to create storage dir: {e}"))
            })?;
            Self::write_storage_version(base_dir, STORAGE_VERSION).await?;
            info!("Created new storage with version {STORAGE_VERSION}");
            return Ok(StoredVersion::Current);
        }

        let stored_version = fs::read_to_string(&version_file).await.map_err(|e| {
            MqttError::Configuration(format!("Failed to read storage version: {e}"))
        })?;

        match stored_version.trim() {
            STORAGE_VERSION => {
                debug!("Storage version verified: {STORAGE_VERSION}");
                Ok(StoredVersion::Current)
            }
            SESSION_FILES_STORAGE_VERSION => {
                info!("Migrating storage from version {SESSION_FILES_STORAGE_VERSION} to {STORAGE_VERSION}");
                Ok(StoredVersion::SessionFiles)
            }
            CASE_FOLDED_NAMES_STORAGE_VERSION => {
                info!("Migrating storage from version {CASE_FOLDED_NAMES_STORAGE_VERSION} to {STORAGE_VERSION}");
                Ok(StoredVersion::CaseFoldedNames)
            }
            stored_version => Err(MqttError::Configuration(format!(
                "Storage version mismatch: {} holds storage version {stored_version}, and this broker \
                 reads versions {SESSION_FILES_STORAGE_VERSION}, {CASE_FOLDED_NAMES_STORAGE_VERSION} \
                 and {STORAGE_VERSION} only.\n\
                 \n\
                 The directory was written by a newer broker, which changes the format in a way \
                 this broker cannot read. To recover, do one of:\n\
                 1. Run the broker version that wrote this directory, or a newer one.\n\
                 2. Restore the backup of the storage directory taken before that upgrade, and \
                 start this broker on it.\n\
                 \n\
                 The directory has not been modified.",
                base_dir.display(),
            ))),
        }
    }

    async fn write_storage_version(base_dir: &Path, version: &'static str) -> Result<()> {
        let base_dir = base_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            Self::write_storage_version_blocking(&base_dir, version)
        })
        .await
        .map_err(|e| MqttError::Configuration(format!("Failed to write storage version: {e}")))?
    }

    fn write_storage_version_blocking(base_dir: &Path, version: &str) -> Result<()> {
        use std::io::Write;
        let target = base_dir.join(".storage_version");
        let temp = base_dir.join(format!(
            ".storage_version.tmp.{}.{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::File::create(&temp)
            .and_then(|mut file| {
                file.write_all(version.as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&temp, &target));
        if let Err(e) = written {
            if let Err(cleanup) = std::fs::remove_file(&temp) {
                debug!("Could not remove {}: {cleanup}", temp.display());
            }
            return Err(MqttError::Configuration(format!(
                "Failed to write storage version: {e}"
            )));
        }
        sync_directory(base_dir)
    }

    fn topic_to_filename(topic: &str) -> String {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut result = String::with_capacity(topic.len());
        for byte in topic.bytes() {
            if byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'-' | b'_' | b'.')
            {
                result.push(char::from(byte));
            } else {
                result.push('%');
                result.push(char::from(HEX[usize::from(byte >> 4)]));
                result.push(char::from(HEX[usize::from(byte & 0x0F)]));
            }
        }
        result
    }

    fn filename_to_topic(filename: &str) -> Option<String> {
        let mut bytes = Vec::with_capacity(filename.len());
        let mut rest = filename.as_bytes();
        while let Some((&byte, tail)) = rest.split_first() {
            if byte == b'%' {
                let ([high, low], after) = tail.split_first_chunk::<2>()?;
                let high = char::from(*high).to_digit(16)?;
                let low = char::from(*low).to_digit(16)?;
                bytes.push(u8::try_from(high * 16 + low).ok()?);
                rest = after;
            } else {
                bytes.push(byte);
                rest = tail;
            }
        }
        String::from_utf8(bytes)
            .ok()
            .filter(|topic| is_valid_topic_name(topic))
    }

    fn retained_topic(path: &Path) -> Option<String> {
        let topic = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(Self::filename_to_topic);
        if topic.is_none() {
            warn!(
                file = %path.display(),
                "Skipping retained file whose name does not encode a valid topic"
            );
        }
        topic
    }

    fn retained_file_stem(topic: &str) -> String {
        let encoded = Self::topic_to_filename(topic);
        if encoded.len() <= MAX_ENCODED_TOPIC_LEN {
            encoded
        } else {
            format!("~{}", hex::encode(Sha256::digest(topic.as_bytes())))
        }
    }

    fn is_hashed_stem(stem: &str) -> bool {
        stem.strip_prefix('~').is_some_and(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    }

    fn holds_hashed_topic(stem: &str, message: Option<&RetainedMessage>) -> bool {
        message.is_some_and(|message| {
            is_valid_topic_name(&message.topic) && Self::retained_file_stem(&message.topic) == stem
        })
    }

    fn read_stored_retained(path: &Path) -> std::io::Result<Option<RetainedMessage>> {
        match std::fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice::<RetainedMessage>(&data).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn stored_retained_message(path: &Path) -> Option<RetainedMessage> {
        Self::read_stored_retained(path).ok().flatten()
    }

    fn has_legacy_token(stem: &str) -> bool {
        let lowered = stem.to_ascii_lowercase();
        ["_slash_", "_plus_", "_hash_", "_dollar_"]
            .iter()
            .any(|token| lowered.contains(token))
    }

    fn legacy_file_stem(topic: &str) -> String {
        topic
            .replace('/', "_slash_")
            .replace('+', "_plus_")
            .replace('#', "_hash_")
            .replace('$', "_dollar_")
    }

    fn held_topic(message: Option<&RetainedMessage>, name_path: &Path) -> Option<String> {
        let held = message
            .map(|message| &message.topic)
            .filter(|topic| is_valid_topic_name(topic));
        let stem = name_path.file_stem().and_then(|stem| stem.to_str());
        match held {
            Some(topic)
                if stem.is_some_and(|stem| {
                    stem.eq_ignore_ascii_case(&Self::legacy_file_stem(topic))
                }) =>
            {
                Some(topic.clone())
            }
            held => {
                let named_topic = Self::retained_topic(name_path)?;
                Some(held.cloned().unwrap_or(named_topic))
            }
        }
    }

    fn migrated_topic(
        content_path: &Path,
        name_path: &Path,
    ) -> Option<(String, Option<RetainedMessage>)> {
        let stored = Self::stored_retained_message(content_path);
        let topic = Self::held_topic(stored.as_ref(), name_path)?;
        Some((topic, stored))
    }

    async fn rename_retained_files(
        base_dir: PathBuf,
        retained_dir: PathBuf,
        scope: RetainedRenames,
    ) -> Result<RetainedMigration> {
        tokio::task::spawn_blocking(move || {
            Self::rename_retained_files_blocking(&base_dir, &retained_dir, scope)
        })
        .await
        .map_err(|e| MqttError::Io(format!("Failed to rename retained files: {e}")))?
    }

    fn json_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        Ok(std::fs::read_dir(dir)?
            .filter_map(|entry| match entry {
                Ok(entry) => Some(entry.path()),
                Err(e) => {
                    warn!("Skipping unreadable retained directory entry: {e}");
                    None
                }
            })
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "json"))
            .collect())
    }

    fn stage_retained_files(
        retained_dir: &Path,
        staging_dir: &Path,
        scope: RetainedRenames,
    ) -> RetainedMigration {
        let paths = match Self::json_files(retained_dir) {
            Ok(paths) => paths,
            Err(e) => {
                warn!(
                    "Retained directory {} is unreadable ({e}); its file names are migrated on a later start",
                    retained_dir.display()
                );
                return RetainedMigration::Incomplete;
            }
        };
        let mut migration = RetainedMigration::Complete;
        for path in paths {
            if scope == RetainedRenames::Undecodable && Self::filename_topic(&path).is_some() {
                continue;
            }
            if let Some(stem) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|stem| scope == RetainedRenames::Unfinished && Self::is_hashed_stem(stem))
            {
                match Self::read_stored_retained(&path) {
                    Ok(message) if Self::holds_hashed_topic(stem, message.as_ref()) => continue,
                    Ok(_) => {}
                    Err(e) => {
                        warn!(
                            "Retained file {} is unreadable ({e}); it keeps its name and is checked again on a later start",
                            path.display()
                        );
                        migration = RetainedMigration::Incomplete;
                        continue;
                    }
                }
            }
            let Some((topic, _)) = Self::migrated_topic(&path, &path) else {
                continue;
            };
            let target = retained_dir.join(format!("{}.json", Self::retained_file_stem(&topic)));
            if target == path {
                let unreadable = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|stem| Self::has_legacy_token(stem))
                    .and_then(|_| Self::read_stored_retained(&path).err());
                if let Some(e) = unreadable {
                    warn!(
                        "Retained file {} is unreadable ({e}); its name may be from 0.22.1 or earlier, so it is checked again on a later start",
                        path.display()
                    );
                    migration = RetainedMigration::Incomplete;
                }
                continue;
            }
            let Some(file_name) = path.file_name() else {
                continue;
            };
            let staged = std::fs::create_dir_all(staging_dir)
                .and_then(|()| std::fs::rename(&path, staging_dir.join(file_name)));
            if let Err(e) = staged {
                warn!(
                    "Could not stage retained file {} for renaming ({e}); its name is migrated on a later start",
                    path.display()
                );
                migration = RetainedMigration::Incomplete;
            }
        }
        migration
    }

    fn move_staged_retained_file(
        retained_dir: &Path,
        staging_dir: &Path,
        staged_path: &Path,
    ) -> StagedFile {
        let Some(file_name) = staged_path.file_name() else {
            return StagedFile::Restored;
        };
        let original = retained_dir.join(file_name);
        let Some((topic, stored)) = Self::migrated_topic(staged_path, &original) else {
            return match std::fs::rename(staged_path, &original) {
                Ok(()) => StagedFile::Restored,
                Err(e) => {
                    warn!(
                        "Could not restore retained file {}: {e}",
                        original.display()
                    );
                    StagedFile::Waiting
                }
            };
        };
        let target = retained_dir.join(format!("{}.json", Self::retained_file_stem(&topic)));
        let existing = match Self::read_stored_retained(&target) {
            Ok(existing) => existing,
            Err(e) => {
                warn!(
                    "Retained file {} is unreadable ({e}); {} stays in {} and is migrated on a later start",
                    target.display(),
                    original.display(),
                    staging_dir.display()
                );
                return StagedFile::Waiting;
            }
        };
        if existing.is_some_and(|existing| {
            stored
                .as_ref()
                .is_none_or(|stored| existing.stored_at_secs >= stored.stored_at_secs)
        }) {
            return match std::fs::remove_file(staged_path) {
                Ok(()) => {
                    warn!(
                        "Dropped retained file {} for topic {topic}: {} holds a newer message",
                        original.display(),
                        target.display()
                    );
                    StagedFile::Moved
                }
                Err(e) => {
                    warn!(
                        "Could not remove retained file {}: {e}",
                        staged_path.display()
                    );
                    StagedFile::Waiting
                }
            };
        }
        match std::fs::rename(staged_path, &target) {
            Ok(()) => StagedFile::Moved,
            Err(e) => {
                warn!(
                    "Could not rename retained file {} to {} ({e}); it stays in {} and is migrated on a later start",
                    original.display(),
                    target.display(),
                    staging_dir.display()
                );
                StagedFile::Waiting
            }
        }
    }

    fn rename_retained_files_blocking(
        base_dir: &Path,
        retained_dir: &Path,
        scope: RetainedRenames,
    ) -> Result<RetainedMigration> {
        let staging_dir = retained_dir.join(RETAINED_STAGING_DIR);
        let mut migration = Self::stage_retained_files(retained_dir, &staging_dir, scope);
        if scope == RetainedRenames::Undecodable
            && migration == RetainedMigration::Complete
            && !staging_dir.is_dir()
        {
            return Ok(migration);
        }
        if migration == RetainedMigration::Incomplete && !staging_dir.is_dir() {
            warn!(
                "Retained staging directory {} is missing; the storage version stays unchanged \
                 and the next start migrates the retained files",
                staging_dir.display()
            );
            return Ok(migration);
        }
        Self::write_storage_version_blocking(base_dir, STORAGE_VERSION)?;
        let staged = match Self::json_files(&staging_dir) {
            Ok(staged) => staged,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(migration),
            Err(e) => {
                warn!(
                    "Retained staging directory {} is unreadable ({e}); its files are migrated on a later start",
                    staging_dir.display()
                );
                return Ok(RetainedMigration::Incomplete);
            }
        };
        sync_directory(retained_dir)?;
        let mut renamed = 0;
        for staged_path in staged {
            match Self::move_staged_retained_file(retained_dir, &staging_dir, &staged_path) {
                StagedFile::Moved => renamed += 1,
                StagedFile::Restored => {}
                StagedFile::Waiting => migration = RetainedMigration::Incomplete,
            }
        }
        sync_directory(retained_dir)?;
        if migration == RetainedMigration::Complete {
            if let Err(e) = std::fs::remove_dir(&staging_dir) {
                debug!("Could not remove retained staging directory: {e}");
            }
        }
        if renamed > 0 {
            info!(renamed, "Renamed retained files to case-preserving names");
        }
        Ok(migration)
    }

    /// Serialises `data` and replaces `path` with it atomically and durably.
    ///
    /// The temp file is named uniquely per write. A name derived only from the destination
    /// would be shared by every concurrent writer of that path, letting one writer's
    /// `create` truncate another's in-flight file; the victim would then sync and rename
    /// zero or partial bytes into place, and a crash before its retry would make that
    /// permanent. The temp file is removed if the write or rename fails.
    async fn write_file_atomic<T: serde::Serialize>(&self, path: PathBuf, data: &T) -> Result<()> {
        Self::write_atomic(path, data, true).await
    }

    /// Serializes and atomically installs `data` at `path`; `durable` adds an fsync before the
    /// rename, which queue files skip because their loss is tolerated and their rate is high.
    async fn write_atomic<T: serde::Serialize>(
        path: PathBuf,
        data: &T,
        durable: bool,
    ) -> Result<()> {
        let serialized = serde_json::to_vec_pretty(data)
            .map_err(|e| MqttError::Configuration(format!("Failed to serialize data: {e}")))?;

        for attempt in 0..2u8 {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).await.map_err(|e| {
                    MqttError::Io(format!("Failed to create parent directory: {e}"))
                })?;
            }

            let temp_path = path.with_extension(format!(
                "tmp.{}.{}",
                std::process::id(),
                TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));

            match Self::write_temp_file(&temp_path, &serialized, durable).await {
                Ok(()) => {}
                Err(e) => {
                    let _ = fs::remove_file(&temp_path).await;
                    return Err(e);
                }
            }

            match fs::rename(&temp_path, &path).await {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempt == 0 => {
                    let _ = fs::remove_file(&temp_path).await;
                    debug!("Atomic write race detected, retrying: {e}");
                }
                Err(e) => {
                    let _ = fs::remove_file(&temp_path).await;
                    return Err(MqttError::Io(format!("Failed to rename temp file: {e}")));
                }
            }
        }

        Ok(())
    }

    /// Writes the payload to `temp_path` and makes it durable before it is renamed into place.
    async fn write_temp_file(temp_path: &Path, serialized: &[u8], durable: bool) -> Result<()> {
        let mut file = File::create(temp_path)
            .await
            .map_err(|e| MqttError::Io(format!("Failed to create temp file: {e}")))?;

        file.write_all(serialized)
            .await
            .map_err(|e| MqttError::Io(format!("Failed to write temp file: {e}")))?;

        file.flush()
            .await
            .map_err(|e| MqttError::Io(format!("Failed to flush temp file: {e}")))?;

        if durable {
            file.sync_data()
                .await
                .map_err(|e| MqttError::Io(format!("Failed to sync temp file: {e}")))?;
        }

        Ok(())
    }

    /// Reads and deserializes a stored item, reporting an unreadable one as absent.
    ///
    /// Persisted state is untrusted input: it can be truncated by a crash, a full disk, or a
    /// partial write, and it may have been written by an older schema. A single unreadable
    /// item must therefore never fail the surrounding load — that would let data the broker
    /// wrote itself prevent the broker from starting, an outage recoverable only by manually
    /// deleting files. The offending file is quarantined and treated as missing; callers
    /// already skip `None`. Genuine I/O errors still propagate.
    async fn read_file<T: serde::de::DeserializeOwned>(&self, path: PathBuf) -> Result<Option<T>> {
        match fs::read(&path).await {
            Ok(data) => match serde_json::from_slice(&data) {
                Ok(value) => Ok(Some(value)),
                Err(e) => {
                    self.quarantine_unreadable(&path, &e.to_string()).await;
                    Ok(None)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(MqttError::Io(format!(
                "Failed to read {}: {}",
                path.display(),
                e
            ))),
        }
    }

    /// Moves an unreadable file aside, keeping it for diagnosis instead of deleting it.
    ///
    /// The `.corrupt` extension also takes it out of the directory listings, which filter on
    /// the storage extension, so a bad file is reported once rather than on every load.
    async fn quarantine_unreadable(&self, path: &Path, reason: &str) {
        let quarantined = path.with_extension("corrupt");
        if let Err(e) = fs::rename(path, &quarantined).await {
            warn!(
                "Ignoring unreadable storage file {} ({reason}); could not quarantine it: {e}",
                path.display()
            );
            return;
        }
        warn!(
            "Quarantined unreadable storage file {} as {} and skipped it: {reason}",
            path.display(),
            quarantined.display()
        );
    }

    fn retained_path(&self, topic: &str) -> PathBuf {
        self.retained_dir
            .join(format!("{}.json", Self::retained_file_stem(topic)))
    }

    async fn read_retained(&self, path: PathBuf) -> Result<Option<RetainedMessage>> {
        Ok(self
            .read_file::<RetainedMessage>(path)
            .await?
            .map(|mut message| {
                message.recompute_expiry();
                message
            }))
    }

    async fn read_retained_where(
        &self,
        wanted: impl Fn(&str) -> bool + Send,
    ) -> Result<Vec<(String, RetainedMessage)>> {
        let shared = self.shared_while_migrating().await;
        let found = self.read_retained_unlocked(wanted).await;
        drop(shared);
        found
    }

    async fn read_retained_unlocked(
        &self,
        wanted: impl Fn(&str) -> bool + Send,
    ) -> Result<Vec<(String, RetainedMessage)>> {
        let files = self.list_files(&self.retained_dir, "json").await?;
        let mut messages = Vec::new();
        let mut unreadable_stems = Vec::new();
        let mut unreadable_waiting_names = Vec::new();

        for file_path in files {
            let Some(stem) = file_path.file_stem().and_then(|stem| stem.to_str()) else {
                warn!(file = %file_path.display(), "Skipping retained file with a non-UTF-8 name");
                continue;
            };
            let named_topic = if stem.starts_with('~') {
                None
            } else {
                let Some(topic) = Self::retained_topic(&file_path) else {
                    continue;
                };
                let unmigrated = self.retained_migration == RetainedMigration::Incomplete
                    && (Self::retained_file_stem(&topic) != stem || Self::has_legacy_token(stem));
                if unmigrated || !wanted(&topic) {
                    continue;
                }
                Some(topic)
            };
            match self.read_retained(file_path.clone()).await {
                Ok(Some(message)) => match named_topic {
                    Some(topic) => messages.push((topic, message)),
                    None if !is_valid_topic_name(&message.topic)
                        || Self::retained_file_stem(&message.topic) != stem =>
                    {
                        warn!(
                            file = %file_path.display(),
                            "Skipping retained file whose name is not the hash of a valid topic it holds"
                        );
                    }
                    None if wanted(&message.topic) => {
                        messages.push((message.topic.clone(), message));
                    }
                    None => {}
                },
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        file = %file_path.display(),
                        "Skipping unreadable retained message: {e}"
                    );
                    unreadable_stems.push(stem.to_string());
                }
            }
        }

        for file_path in self.unmigrated_files().await {
            match self.read_unmigrated(&file_path).await {
                Ok(Some((topic, message)))
                    if wanted(&topic)
                        && !unreadable_stems.contains(&Self::retained_file_stem(&topic)) =>
                {
                    match messages.iter_mut().find(|(served, _)| *served == topic) {
                        Some(served) if served.1.stored_at_secs >= message.stored_at_secs => {}
                        Some(served) => *served = (topic, message),
                        None => messages.push((topic, message)),
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        file = %file_path.display(),
                        "Skipping unreadable retained message: {e}"
                    );
                    unreadable_waiting_names.extend(Self::waiting_copy_name(&file_path));
                }
            }
        }

        messages.retain(|(topic, message)| {
            !message.is_expired()
                && !unreadable_waiting_names
                    .iter()
                    .any(|named| Self::may_name_same_topic(named, topic))
        });
        Ok(messages)
    }

    async fn read_unmigrated(&self, path: &Path) -> Result<Option<(String, RetainedMessage)>> {
        if self.retained_migration == RetainedMigration::Complete
            && Self::retained_topic(path).is_none()
        {
            return Ok(None);
        }
        Ok(self
            .read_retained(path.to_path_buf())
            .await?
            .and_then(|message| {
                Self::held_topic(Some(&message), path).map(|topic| (topic, message))
            }))
    }

    async fn unmigrated_files(&self) -> Vec<PathBuf> {
        if !self.unmigrated_left.load(Ordering::Acquire) {
            return Vec::new();
        }
        let staging_dir = self.retained_dir.join(RETAINED_STAGING_DIR);
        let (mut unmigrated, staging_listed) =
            match self.list_files_reporting_skips(&staging_dir, "json").await {
                Ok((files, skipped)) => (files, !skipped),
                Err(e) => {
                    warn!(
                        "Skipping retained files waiting in {}: {e}",
                        staging_dir.display()
                    );
                    (Vec::new(), false)
                }
            };
        let (root, root_listed) = match self
            .list_files_reporting_skips(&self.retained_dir, "json")
            .await
        {
            Ok((files, skipped)) => (files, !skipped),
            Err(e) => {
                warn!("Skipping retained files with old names: {e}");
                (Vec::new(), false)
            }
        };
        for path in root {
            let stem = path.file_stem().and_then(|stem| stem.to_str());
            if stem.is_some_and(|stem| {
                !stem.starts_with('~')
                    && (Self::filename_to_topic(stem)
                        .is_none_or(|topic| Self::retained_file_stem(&topic) != stem)
                        || (self.retained_migration == RetainedMigration::Incomplete
                            && Self::has_legacy_token(stem)))
            }) {
                unmigrated.push(path);
            }
        }
        if unmigrated.is_empty() && staging_listed && root_listed {
            self.unmigrated_left.store(false, Ordering::Release);
        }
        unmigrated
    }

    async fn waiting_copies(
        &self,
        topic: &str,
    ) -> (Vec<(PathBuf, RetainedMessage)>, Option<MqttError>) {
        let mut copies = Vec::new();
        let mut unreadable = None;
        let current_path = self.retained_path(topic);
        for path in self.unmigrated_files().await {
            if path == current_path {
                continue;
            }
            match self.read_unmigrated(&path).await {
                Ok(Some((held, message))) if held == topic => copies.push((path, message)),
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        file = %path.display(),
                        "Skipping unreadable retained file with an old name: {e}"
                    );
                    let named = Self::waiting_copy_name(&path);
                    if named.is_some_and(|named| Self::may_name_same_topic(&named, topic)) {
                        unreadable.get_or_insert(e);
                    }
                }
            }
        }
        (copies, unreadable)
    }

    async fn all_waiting_copies(&self, topic: &str) -> Result<Vec<(PathBuf, RetainedMessage)>> {
        match self.waiting_copies(topic).await {
            (copies, None) => Ok(copies),
            (_, Some(e)) => Err(e),
        }
    }

    fn filename_topic(path: &Path) -> Option<String> {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(Self::filename_to_topic)
    }

    fn waiting_copy_name(path: &Path) -> Option<String> {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
    }

    fn may_name_same_topic(stem: &str, topic: &str) -> bool {
        let named = Self::filename_to_topic(stem).unwrap_or_else(|| stem.to_string());
        let legacy = named
            .replace("_slash_", "/")
            .replace("_plus_", "+")
            .replace("_hash_", "#")
            .replace("_dollar_", "$");
        Self::legacy_name_may_match(stem, topic)
            || Self::levels_may_match(&named, topic)
            || Self::levels_may_match(&legacy, topic)
    }

    fn legacy_name_may_match(stem: &str, topic: &str) -> bool {
        fn segments(name: &str) -> Vec<String> {
            let mut lowered = name.to_ascii_lowercase();
            for (token, separator) in [
                ("_slash_", "\u{0}/\u{0}"),
                ("_plus_", "\u{0}+\u{0}"),
                ("_hash_", "\u{0}#\u{0}"),
                ("_dollar_", "\u{0}$\u{0}"),
            ] {
                lowered = lowered.replace(token, separator);
            }
            lowered.split('\u{0}').map(str::to_string).collect()
        }
        let stored = segments(stem);
        let expected = segments(&Self::legacy_file_stem(topic));
        stored.len() == expected.len()
            && stored.iter().zip(&expected).all(|(stored, expected)| {
                stored == expected || !stored.is_ascii() || !expected.is_ascii()
            })
    }

    fn levels_may_match(named: &str, topic: &str) -> bool {
        named.split('/').count() == topic.split('/').count()
            && named
                .split('/')
                .zip(topic.split('/'))
                .all(|(named, topic)| {
                    !named.is_ascii() || !topic.is_ascii() || named.eq_ignore_ascii_case(topic)
                })
    }

    async fn is_directory(path: &Path) -> bool {
        fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
    }

    fn named_current_topic(path: &Path) -> Option<String> {
        let stem = path.file_stem().and_then(|stem| stem.to_str())?;
        Self::filename_to_topic(stem).filter(|topic| Self::retained_file_stem(topic) == stem)
    }

    async fn shared_while_migrating(&self) -> Option<RwLockReadGuard<'_, ()>> {
        if self.unmigrated_left.load(Ordering::Acquire) {
            Some(self.retained_expiry.read().await)
        } else {
            None
        }
    }

    async fn retained_write_guard(
        &self,
    ) -> (
        Option<RwLockWriteGuard<'_, ()>>,
        Option<RwLockReadGuard<'_, ()>>,
    ) {
        if self.unmigrated_left.load(Ordering::Acquire) {
            (Some(self.retained_expiry.write().await), None)
        } else {
            (None, Some(self.retained_expiry.read().await))
        }
    }

    async fn remove_superseded_waiting_copies(
        stored: &RetainedMessage,
        waiting: Vec<(PathBuf, RetainedMessage)>,
    ) -> Result<()> {
        for (path, copy) in waiting {
            match Self::delete_retained_file(&path).await {
                Ok(()) => {}
                Err(e) if copy.stored_at_secs <= stored.stored_at_secs => {
                    warn!(
                        file = %path.display(),
                        "Keeping retained file with an old name that the stored message supersedes: {e}"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn read_current(&self, path: &Path) -> Result<Option<RetainedMessage>> {
        if Self::is_directory(path).await {
            return Ok(None);
        }
        self.read_retained(path.to_path_buf()).await
    }

    fn newest(
        current: Option<RetainedMessage>,
        waiting: impl IntoIterator<Item = RetainedMessage>,
    ) -> Option<RetainedMessage> {
        waiting
            .into_iter()
            .fold(current, |served, message| match served {
                Some(served) if served.stored_at_secs >= message.stored_at_secs => Some(served),
                _ => Some(message),
            })
    }

    fn served_last_order(
        current: Option<(PathBuf, Option<u64>)>,
        waiting: Vec<(PathBuf, RetainedMessage)>,
    ) -> Vec<PathBuf> {
        let mut copies: Vec<(DeletionRank, PathBuf)> = waiting
            .into_iter()
            .enumerate()
            .map(|(listed, (path, message))| {
                (
                    ((false, message.stored_at_secs), false, Reverse(listed)),
                    path,
                )
            })
            .collect();
        copies.extend(current.map(|(path, stored_at)| {
            (
                (
                    stored_at.map_or((true, 0), |stored_at| (false, stored_at)),
                    true,
                    Reverse(0),
                ),
                path,
            )
        }));
        copies.sort();
        copies.into_iter().map(|(_, path)| path).collect()
    }

    async fn delete_retained_files(paths: Vec<PathBuf>) -> Result<()> {
        for path in paths {
            Self::delete_retained_file(&path).await?;
        }
        Ok(())
    }

    async fn remove_served_last(
        &self,
        current_path: PathBuf,
        waiting: Vec<(PathBuf, RetainedMessage)>,
    ) -> Result<()> {
        let current = match self.read_current(&current_path).await {
            Ok(Some(message)) => Some((current_path, Some(message.stored_at_secs))),
            Ok(None) => None,
            Err(e) => {
                warn!(
                    file = %current_path.display(),
                    "Removing unreadable retained file after its older copies: {e}"
                );
                Some((current_path, None))
            }
        };
        Self::delete_retained_files(Self::served_last_order(current, waiting)).await
    }

    async fn store_retained_unlocked(&self, topic: &str, message: &RetainedMessage) -> Result<()> {
        let waiting = self.all_waiting_copies(topic).await?;
        self.write_file_atomic(self.retained_path(topic), message)
            .await?;
        Self::remove_superseded_waiting_copies(message, waiting).await
    }

    async fn remove_retained_unlocked(&self, topic: &str) -> Result<()> {
        let current_path = self.retained_path(topic);
        let waiting = self.all_waiting_copies(topic).await?;
        if waiting.is_empty() && Self::is_directory(&current_path).await {
            Ok(())
        } else if waiting.is_empty() {
            Self::delete_retained_file(&current_path).await
        } else {
            self.remove_served_last(current_path, waiting).await
        }
    }

    async fn expire_retained_topic(&self, topic: &str) -> Result<bool> {
        let exclusive = self.retained_expiry.write().await;
        let expired = self.expire_retained_unlocked(topic).await;
        drop(exclusive);
        expired
    }

    async fn expire_retained_unlocked(&self, topic: &str) -> Result<bool> {
        let waiting = self.all_waiting_copies(topic).await?;
        let current_path = self.retained_path(topic);
        let current = self.read_current(&current_path).await?;
        let newest = Self::newest(
            current.clone(),
            waiting.iter().map(|(_, message)| message.clone()),
        );
        let doomed = if newest.is_some_and(|message| message.is_expired()) {
            Self::served_last_order(
                current.map(|message| (current_path, Some(message.stored_at_secs))),
                waiting,
            )
        } else {
            current
                .filter(RetainedMessage::is_expired)
                .map(|_| current_path)
                .into_iter()
                .chain(
                    waiting
                        .into_iter()
                        .filter(|(_, message)| message.is_expired())
                        .map(|(path, _)| path),
                )
                .collect()
        };
        let expired = !doomed.is_empty();
        Self::delete_retained_files(doomed).await?;
        Ok(expired)
    }

    async fn delete_retained_file(path: &Path) -> Result<()> {
        match fs::remove_file(path).await {
            Ok(()) => {
                debug!("Removed retained message file {}", path.display());
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MqttError::Io(format!(
                "Failed to remove retained message file: {e}"
            ))),
        }
    }

    async fn list_files(&self, dir: &Path, extension: &str) -> Result<Vec<PathBuf>> {
        self.list_files_reporting_skips(dir, extension)
            .await
            .map(|(files, _)| files)
    }

    async fn list_files_reporting_skips(
        &self,
        dir: &Path,
        extension: &str,
    ) -> Result<(Vec<PathBuf>, bool)> {
        let mut files = Vec::new();
        let mut skipped = false;

        let mut entries = match fs::read_dir(dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((files, skipped)),
            Err(e) => {
                return Err(MqttError::Io(format!(
                    "Failed to read directory {}: {e}",
                    dir.display()
                )))
            }
        };

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| MqttError::Io(format!("Failed to read directory entry: {e}")))?
        {
            let path = entry.path();
            match fs::metadata(&path).await {
                Ok(metadata)
                    if metadata.is_file()
                        && path.extension().is_some_and(|ext| ext == extension) =>
                {
                    files.push(path);
                }
                Ok(_) => {}
                Err(e) => {
                    debug!(
                        "Skipping unreadable directory entry {}: {e}",
                        path.display()
                    );
                    skipped = true;
                }
            }
        }

        Ok((files, skipped))
    }

    async fn cleanup_expired_inflight(&self) -> Result<usize> {
        let mut removed = 0;
        if self.inflight_dir.exists() {
            if let Ok(mut inflight_entries) = fs::read_dir(&self.inflight_dir).await {
                while let Ok(Some(entry)) = inflight_entries.next_entry().await {
                    let client_dir = entry.path();
                    let is_dir = fs::metadata(&client_dir).await.is_ok_and(|m| m.is_dir());
                    if is_dir {
                        let files = match self.list_files(&client_dir, "json").await {
                            Ok(files) => files,
                            Err(e) => {
                                warn!(
                                    dir = %client_dir.display(),
                                    "Skipping unreadable inflight directory during expiry cleanup: {e}"
                                );
                                continue;
                            }
                        };
                        for file_path in files {
                            match self.read_file::<InflightMessage>(file_path.clone()).await {
                                Ok(Some(msg)) if msg.is_expired() => {
                                    self.write_behind.expire_inflight((
                                        msg.client_id,
                                        msg.packet_id,
                                        msg.direction,
                                    ));
                                    removed += 1;
                                }
                                Ok(_) => {}
                                Err(e) => warn!(
                                    file = %file_path.display(),
                                    "Skipping unreadable inflight message during expiry cleanup: {e}"
                                ),
                            }
                        }

                        let emptied_client = client_dir.file_name().and_then(|name| name.to_str());
                        if let (Some(client_id), Ok(mut dir)) =
                            (emptied_client, fs::read_dir(&client_dir).await)
                        {
                            if dir.next_entry().await.ok().flatten().is_none() {
                                self.write_behind.prune_inflight_dir(client_id);
                            }
                        }
                    }
                }
            }
        }
        Ok(removed)
    }
}

impl StorageBackend for FileBackend {
    async fn store_retained_message(&self, topic: &str, message: RetainedMessage) -> Result<()> {
        let guard = self.retained_write_guard().await;
        debug!("Storing retained message for topic: {topic}");
        let stored = self.store_retained_unlocked(topic, &message).await;
        drop(guard);
        stored
    }

    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
        let shared = self.shared_while_migrating().await;
        let current = self.read_current(&self.retained_path(topic)).await?;
        let waiting = self.all_waiting_copies(topic).await?;
        drop(shared);
        match Self::newest(current, waiting.into_iter().map(|(_, message)| message)) {
            Some(message) if message.is_expired() => {
                if let Err(e) = self.expire_retained_topic(topic).await {
                    warn!(topic, "Could not remove expired retained message: {e}");
                }
                Ok(None)
            }
            message => Ok(message),
        }
    }

    async fn remove_retained_message(&self, topic: &str) -> Result<()> {
        let guard = self.retained_write_guard().await;
        let removed = self.remove_retained_unlocked(topic).await;
        drop(guard);
        removed
    }

    async fn get_retained_messages(
        &self,
        topic_filter: &str,
    ) -> Result<Vec<(String, RetainedMessage)>> {
        self.read_retained_where(|topic| topic_matches_filter(topic, topic_filter))
            .await
    }

    async fn get_all_retained_messages(&self) -> Result<Vec<(String, RetainedMessage)>> {
        self.read_retained_where(|_| true).await
    }

    async fn store_session(&self, session: ClientSession) -> Result<()> {
        let client_id = session.client_id.clone();
        self.sessions
            .apply(&client_id, |_| {
                (Some(SessionChange::Put(Box::new(session))), ())
            })
            .await
    }

    fn get_session(
        &self,
        client_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<ClientSession>>> + Send {
        std::future::ready(Ok(self
            .sessions
            .get(client_id)
            .filter(|session| !session.is_expired())))
    }

    async fn remove_expired_session(&self, client_id: &str) -> Result<bool> {
        self.sessions
            .apply(client_id, |current| {
                if current.is_some_and(ClientSession::is_expired) {
                    (Some(SessionChange::Remove), true)
                } else {
                    (None, false)
                }
            })
            .await
    }

    fn session_client_ids(&self) -> impl std::future::Future<Output = Result<Vec<String>>> + Send {
        std::future::ready(Ok(self.sessions.client_ids()))
    }

    async fn update_session<F>(
        &self,
        client_id: &str,
        connection_token: u64,
        update: F,
    ) -> Result<bool>
    where
        F: FnOnce(&mut ClientSession) + Send,
    {
        self.sessions
            .apply(client_id, |current| {
                match current.filter(|session| session.connection_token == connection_token) {
                    Some(current) => {
                        let mut updated = current.clone();
                        update(&mut updated);
                        (Some(SessionChange::Put(Box::new(updated))), true)
                    }
                    None => (None, false),
                }
            })
            .await
    }

    async fn remove_owned_session(&self, client_id: &str, connection_token: u64) -> Result<bool> {
        self.sessions
            .apply(client_id, |current| {
                if current.is_some_and(|session| session.connection_token == connection_token) {
                    (Some(SessionChange::Remove), true)
                } else {
                    (None, false)
                }
            })
            .await
    }

    async fn remove_session(&self, client_id: &str) -> Result<()> {
        self.sessions
            .apply(client_id, |current| {
                (current.map(|_| SessionChange::Remove), ())
            })
            .await?;
        debug!("Removed session for client: {client_id}");
        Ok(())
    }

    fn queue_handle(&self, client_id: &str) -> QueueHandle {
        self.queues.handle(client_id)
    }

    fn queued_client_ids(&self) -> Vec<String> {
        self.queues.occupied_client_ids()
    }

    fn queue_message(
        &self,
        message: QueuedMessage,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        let client_id = message.client_id.clone();
        self.queues.handle(&client_id).push(message);
        debug!("Queued message for client: {}", client_id);
        std::future::ready(Ok(()))
    }

    async fn get_queued_messages(&self, client_id: &str) -> Result<Vec<QueuedMessage>> {
        Ok(self.queues.handle(client_id).peek_all().await)
    }

    fn remove_queued_messages(
        &self,
        client_id: &str,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        self.queues.handle(client_id).clear(None);
        debug!("Removed all queued messages for client: {}", client_id);
        std::future::ready(Ok(()))
    }

    fn store_inflight_message(
        &self,
        message: InflightMessage,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        self.write_behind.store_inflight(message);
        std::future::ready(Ok(()))
    }

    async fn get_inflight_messages(&self, client_id: &str) -> Result<Vec<InflightMessage>> {
        self.flush_queue_writes().await;
        let client_dir = self.inflight_dir.join(client_id);
        let files = match self.list_files(&client_dir, "json").await {
            Ok(files) => files,
            Err(e) => {
                warn!(
                    dir = %client_dir.display(),
                    "Skipping unreadable inflight directory: {e}"
                );
                return Ok(Vec::new());
            }
        };
        let mut messages = Vec::new();

        for file_path in files {
            match self.read_file::<InflightMessage>(file_path.clone()).await {
                Ok(Some(msg)) if msg.is_expired() => {
                    self.write_behind.expire_inflight((
                        msg.client_id,
                        msg.packet_id,
                        msg.direction,
                    ));
                }
                Ok(Some(msg)) => messages.push(msg),
                Ok(None) => {}
                Err(e) => warn!(
                    file = %file_path.display(),
                    "Skipping unreadable inflight message: {e}"
                ),
            }
        }

        Ok(messages)
    }

    fn remove_inflight_message(
        &self,
        client_id: &str,
        packet_id: u16,
        direction: InflightDirection,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        self.write_behind
            .remove_inflight(client_id, packet_id, direction);
        std::future::ready(Ok(()))
    }

    fn remove_all_inflight_messages(
        &self,
        client_id: &str,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        self.write_behind.clear_inflight(client_id);
        std::future::ready(Ok(()))
    }

    async fn cleanup_expired(&self) -> Result<()> {
        let mut removed_count = 0;

        let retained_files = self.list_files(&self.retained_dir, "json").await?;
        let waiting_files = self.unmigrated_files().await;
        let visited = retained_files
            .into_iter()
            .map(|path| (path, true))
            .chain(waiting_files.into_iter().map(|path| (path, false)));
        for (file_path, in_root) in visited {
            let topic = match self.read_unmigrated(&file_path).await {
                Ok(Some((held, message))) if message.is_expired() => {
                    Self::named_current_topic(&file_path)
                        .filter(|_| in_root)
                        .unwrap_or(held)
                }
                Ok(_) => continue,
                Err(e) => {
                    warn!(
                        file = %file_path.display(),
                        "Failed to read retained message during expiry cleanup: {e}"
                    );
                    continue;
                }
            };
            match self.expire_retained_topic(&topic).await {
                Ok(true) => removed_count += 1,
                Ok(false) => {}
                Err(e) => warn!(
                    file = %file_path.display(),
                    "Failed to remove expired retained message: {e}"
                ),
            }
        }

        for queue in self.queues.handles() {
            removed_count += queue.purge_expired();
        }
        self.queues.evict_idle();

        removed_count += self.cleanup_expired_inflight().await?;

        if removed_count > 0 {
            info!("Cleaned up {} expired storage entries", removed_count);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::storage::{InflightPhase, RetainedMessage};
    use crate::packet::publish::PublishPacket;
    use crate::QoS;

    fn retained(topic: &str, payload: Vec<u8>) -> RetainedMessage {
        let mut packet = PublishPacket::new(topic.to_string(), payload, QoS::AtMostOnce);
        packet.retain = true;
        RetainedMessage::new(packet)
    }

    fn queued(client: &str, tag: &str) -> QueuedMessage {
        QueuedMessage::new(
            PublishPacket::new(
                format!("q/{tag}"),
                tag.as_bytes().to_vec(),
                QoS::AtLeastOnce,
            ),
            client.to_string(),
            QoS::AtLeastOnce,
            None,
        )
    }

    fn topics(messages: &[QueuedMessage]) -> Vec<&str> {
        messages.iter().map(|m| m.topic.as_str()).collect()
    }

    #[tokio::test]
    async fn take_before_the_writer_persists_still_returns_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();
        let queue = backend.queue_handle("fast");
        queue.push(queued("fast", "m1"));
        let taken = queue.take(1).await;
        assert_eq!(topics(&taken), ["q/m1"]);
        assert_eq!(queue.count(), 0);
        backend.flush_queue_writes().await;
        let client_dir = backend.queues_dir.join("fast");
        let files = if client_dir.exists() {
            backend.list_files(&client_dir, "json").await.unwrap()
        } else {
            Vec::new()
        };
        assert!(
            files.is_empty(),
            "a taken message must leave no file behind"
        );
    }

    #[tokio::test]
    async fn restart_rebuilds_count_and_order_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        {
            let backend = FileBackend::new(dir.path()).await.unwrap();
            let queue = backend.queue_handle("persist");
            for tag in ["a", "b", "c", "d", "e"] {
                queue.push(queued("persist", tag));
            }
            let taken = queue.take(2).await;
            assert_eq!(topics(&taken), ["q/a", "q/b"]);
            queue.requeue_front(vec![queued("persist", "r1"), queued("persist", "r2")]);
            backend.shutdown().await.unwrap();
        }
        let reopened = FileBackend::new(dir.path()).await.unwrap();
        let queue = reopened.queue_handle("persist");
        assert_eq!(queue.count(), 5);
        let taken = queue.take(10).await;
        assert_eq!(topics(&taken), ["q/r1", "q/r2", "q/c", "q/d", "q/e"]);
        queue.push(queued("persist", "after"));
        assert!(queue.next_seq() > SEQ_FLOOR);
    }

    #[tokio::test]
    async fn dropping_a_shut_down_backend_releases_the_directory_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();
        backend
            .queue_handle("closing")
            .push(queued("closing", "last"));
        backend.shutdown().await.unwrap();
        drop(backend);
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(".lock"))
            .unwrap();
        let attempt = lock.try_lock();
        let written =
            std::fs::read_dir(dir.path().join("queues").join("closing")).map_or(0, Iterator::count);
        assert!(
            attempt.is_ok() && written == 1,
            "lock attempt {attempt:?}, queue files written {written}"
        );
    }

    #[tokio::test]
    async fn writes_after_shutdown_return_without_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();
        backend.shutdown().await.unwrap();
        backend.queue_handle("late").push(queued("late", "after"));
        let flushed = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            backend.flush_queue_writes().await;
            backend.shutdown().await
        })
        .await;
        assert!(
            matches!(flushed, Ok(Ok(()))),
            "flush and shutdown after shutdown must return at once: {flushed:?}"
        );
        assert!(
            !dir.path().join("queues").join("late").exists(),
            "a write issued after shutdown reached disk"
        );
    }

    #[tokio::test]
    async fn restart_accounts_scanned_entries_exactly_as_pushed() {
        let message = |tag: &str| {
            QueuedMessage::new(
                PublishPacket::new(format!("q/{tag}"), vec![b'x'; 200], QoS::AtLeastOnce),
                "c".to_string(),
                QoS::AtLeastOnce,
                None,
            )
        };
        let limits = QueueLimits {
            max_messages: 1000,
            max_bytes: 6 * crate::broker::storage::client_queue::entry_bytes(&message("a")),
        };
        let dir = tempfile::tempdir().unwrap();
        {
            let backend = FileBackend::with_queue_limits(dir.path(), limits)
                .await
                .unwrap();
            let queue = backend.queue_handle("c");
            for tag in ["a", "b", "c", "d", "e"] {
                queue.push(message(tag));
            }
            assert_eq!(queue.count(), 5);
            backend.shutdown().await.unwrap();
        }
        let reopened = FileBackend::with_queue_limits(dir.path(), limits)
            .await
            .unwrap();
        let queue = reopened.queue_handle("c");
        assert_eq!(
            queue.count(),
            5,
            "restart must not evict a within-cap backlog"
        );
        queue.push(message("f"));
        assert_eq!(queue.count(), 6, "the sixth entry fills the cap exactly");
        queue.push(message("g"));
        assert_eq!(queue.count(), 6, "the seventh evicts the oldest");
    }

    #[tokio::test]
    async fn legacy_queue_files_are_migrated_and_ordered_first() {
        let dir = tempfile::tempdir().unwrap();
        let client_dir = dir.path().join("queues").join("legacy");
        tokio::fs::create_dir_all(&client_dir).await.unwrap();
        for (index, tag) in ["old0", "old1", "old2"].iter().enumerate() {
            let message = queued("legacy", tag);
            let path = client_dir.join(format!("1700000000000_{index}.json"));
            tokio::fs::write(&path, serde_json::to_vec(&message).unwrap())
                .await
                .unwrap();
        }
        let backend = FileBackend::new(dir.path()).await.unwrap();
        let queue = backend.queue_handle("legacy");
        assert_eq!(queue.count(), 3);
        queue.push(queued("legacy", "new"));
        let taken = queue.take(10).await;
        assert_eq!(topics(&taken), ["q/old0", "q/old1", "q/old2", "q/new"]);
        let remaining = backend.list_files(&client_dir, "json").await.unwrap();
        assert!(
            remaining
                .iter()
                .all(|p| !p.file_name().unwrap().to_str().unwrap().contains('_')),
            "legacy names must be gone after migration"
        );
    }

    /// A file the broker cannot read must not stop it from loading the rest.
    ///
    /// This is the failure that took a broker down: an empty retained file made
    /// `get_retained_messages` fail, which failed `router.initialize()`, which made `run()`
    /// return before any listener was bound.
    #[tokio::test]
    async fn unreadable_retained_file_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();

        backend
            .store_retained_message("good/topic", retained("good/topic", b"keep me".to_vec()))
            .await
            .unwrap();

        let corrupt = dir.path().join("retained").join(format!(
            "{}.json",
            FileBackend::topic_to_filename("bad/topic")
        ));
        fs::write(&corrupt, b"").await.unwrap();

        let messages = backend
            .get_retained_messages("#")
            .await
            .expect("an unreadable file must not fail the load");

        assert_eq!(messages.len(), 1, "the readable message must still load");
        assert_eq!(messages[0].0, "good/topic");
        assert!(!corrupt.exists(), "the bad file must be moved aside");
        assert!(
            corrupt.with_extension("corrupt").exists(),
            "the bad file must be quarantined for diagnosis, not deleted"
        );
    }

    /// Truncated (rather than empty) JSON must be tolerated the same way.
    #[tokio::test]
    async fn partially_written_retained_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();

        let corrupt = dir.path().join("retained").join(format!(
            "{}.json",
            FileBackend::topic_to_filename("bad/topic")
        ));
        fs::write(&corrupt, b"{\"payload\":[1,2").await.unwrap();

        let messages = backend.get_retained_messages("#").await.unwrap();
        assert!(messages.is_empty());
        assert!(corrupt.with_extension("corrupt").exists());
    }

    /// Concurrent writers to one topic must not truncate each other's temp file.
    ///
    /// A temp name derived only from the destination is shared by every writer of that path,
    /// so one writer's `create` truncates another's in-flight bytes and the victim renames a
    /// zero-length file into place. That is how the zero-byte file was produced.
    #[tokio::test]
    async fn concurrent_writes_to_one_topic_never_leave_it_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(FileBackend::new(dir.path()).await.unwrap());

        for _ in 0..20 {
            let writers: Vec<_> = (0..8)
                .map(|i| {
                    let backend = Arc::clone(&backend);
                    tokio::spawn(async move {
                        backend
                            .store_retained_message("hot/topic", retained("hot/topic", vec![i; 64]))
                            .await
                    })
                })
                .collect();
            for w in writers {
                w.await.unwrap().unwrap();
            }

            let messages = backend.get_retained_messages("hot/topic").await.unwrap();
            assert_eq!(
                messages.len(),
                1,
                "a concurrently written retained message must always be readable"
            );
        }
    }

    /// A failed write must not leave its temp file behind now that temp names are unique.
    #[tokio::test]
    async fn successful_write_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path()).await.unwrap();
        backend
            .store_retained_message("some/topic", retained("some/topic", b"payload".to_vec()))
            .await
            .unwrap();

        let mut entries = fs::read_dir(dir.path().join("retained")).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp"), "temp file left behind: {name}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn storage_version_is_replaced_by_rename_not_rewritten_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join(".storage_version");
        std::fs::write(&version, "1").unwrap();
        std::fs::set_permissions(&version, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new()
            .write(true)
            .open(&version)
            .is_ok()
        {
            return;
        }
        let backend = FileBackend::new(dir.path()).await;
        assert!(backend.is_ok(), "migration failed: {:?}", backend.err());
        assert_eq!(std::fs::read_to_string(&version).unwrap(), STORAGE_VERSION);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn newer_storage_version_names_the_recovery_steps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".storage_version"), "4").unwrap();
        let Err(error) = FileBackend::new(dir.path()).await else {
            panic!("a newer storage version was opened");
        };
        let message = error.to_string();
        assert!(message.contains("backup"), "{message}");
        assert!(!message.contains("rm -rf"), "{message}");
        assert!(!message.contains("mqttv5 storage"), "{message}");
    }

    fn lock_outcome(
        attempt: std::result::Result<(), std::fs::TryLockError>,
    ) -> Result<Option<std::fs::File>> {
        let dir = tempfile::tempdir().unwrap();
        let lock = std::fs::File::create(dir.path().join(".lock")).unwrap();
        FileBackend::directory_lock_outcome(lock, attempt, dir.path())
    }

    #[test]
    fn unsupported_file_locking_starts_without_the_lock() {
        let attempt = Err(std::fs::TryLockError::Error(std::io::Error::from(
            std::io::ErrorKind::Unsupported,
        )));
        assert!(lock_outcome(attempt).unwrap().is_none());
    }

    #[test]
    fn held_lock_refuses_the_directory() {
        let error = lock_outcome(Err(std::fs::TryLockError::WouldBlock)).unwrap_err();
        assert!(error.to_string().contains("already in use"), "{error}");
    }

    #[test]
    fn other_lock_errors_refuse_the_directory() {
        let attempt = Err(std::fs::TryLockError::Error(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )));
        let error = lock_outcome(attempt).unwrap_err();
        assert!(error.to_string().contains("Failed to lock"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cleanup_survives_inflight_directories_removed_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(FileBackend::new(dir.path()).await.unwrap());
        let clients: Vec<String> = (0..64).map(|index| format!("gone-{index}")).collect();
        for _ in 0..50 {
            for client_id in &clients {
                let publish = PublishPacket::new("t".to_string(), b"x".to_vec(), QoS::ExactlyOnce)
                    .with_packet_id(1);
                backend
                    .store_inflight_message(InflightMessage::from_publish(
                        &publish,
                        client_id.clone(),
                        InflightDirection::Outbound,
                        InflightPhase::AwaitingPubrec,
                    ))
                    .await
                    .unwrap();
            }
            backend.flush_queue_writes().await;
            let remover = Arc::clone(&backend);
            let client_ids = clients.clone();
            let removal = tokio::spawn(async move {
                for client_id in &client_ids {
                    remover
                        .remove_all_inflight_messages(client_id)
                        .await
                        .unwrap();
                    remover.flush_queue_writes().await;
                }
            });
            let cleaned = backend.cleanup_expired().await;
            removal.await.unwrap();
            assert!(cleaned.is_ok(), "{cleaned:?}");
        }
    }
}
