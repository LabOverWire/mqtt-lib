use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{debug, warn};

const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";
const MAX_ENCODED_NAME_LEN: usize = 200;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) type RemoteFilters = BTreeMap<String, BTreeSet<String>>;

pub(crate) fn state_file(dir: &Path, bridge_name: &str) -> PathBuf {
    let mut name = String::with_capacity(bridge_name.len() + 5);
    for byte in bridge_name.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_' {
            name.push(char::from(byte));
        } else {
            name.push('%');
            name.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            name.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
        }
    }
    if name.len() > MAX_ENCODED_NAME_LEN {
        name = format!("~{}", hex::encode(Sha256::digest(bridge_name.as_bytes())));
    }
    name.push_str(".json");
    dir.join(name)
}

pub(crate) async fn load(path: &Path) -> RemoteFilters {
    remove_temp_files(path).await;
    match tokio::fs::read(path).await {
        Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
            warn!(path = %path.display(), error = %e, "Ignoring unreadable bridge subscription state; filters removed from the configuration stay subscribed on a remote that kept the session");
            RemoteFilters::new()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RemoteFilters::new(),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "Could not read bridge subscription state; filters removed from the configuration stay subscribed on a remote that kept the session");
            RemoteFilters::new()
        }
    }
}

async fn remove_temp_files(path: &Path) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else {
        return;
    };
    let prefix = format!("{stem}.tmp.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            if let Err(e) = tokio::fs::remove_file(entry.path()).await {
                debug!(path = %entry.path().display(), error = %e, "Could not remove bridge subscription state temp file");
            }
        }
    }
}

pub(crate) async fn save(path: &Path, filters: &RemoteFilters) -> std::io::Result<()> {
    let serialized = serde_json::to_vec(filters)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || save_blocking(&path, &serialized))
        .await
        .map_err(std::io::Error::other)?
}

fn save_blocking(path: &Path, serialized: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let installed = write_synced(&temp, serialized).and_then(|()| std::fs::rename(&temp, path));
    if installed.is_err() {
        if let Err(e) = std::fs::remove_file(&temp) {
            debug!(path = %temp.display(), error = %e, "Could not remove bridge subscription state temp file");
        }
    }
    installed
}

fn write_synced(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_file_names_are_distinct_and_free_of_separators() {
        let dir = Path::new("/state");
        let plain = state_file(dir, "edge-to_cloud1");
        let slashed = state_file(dir, "../a/b");
        let percent = state_file(dir, "%2F");
        assert_eq!(plain, dir.join("edge-to_cloud1.json"));
        assert_eq!(slashed, dir.join("%2E%2E%2Fa%2Fb.json"));
        assert_eq!(percent, dir.join("%252%46.json"));
        assert_eq!(slashed.parent(), Some(dir));
        assert_eq!(state_file(dir, "Edge"), dir.join("%45dge.json"));
        assert_ne!(state_file(dir, "Edge"), state_file(dir, "edge"));
    }

    #[test]
    fn long_names_get_a_hashed_file_name() {
        let dir = Path::new("/state");
        let fits = "a".repeat(200);
        assert_eq!(state_file(dir, &fits), dir.join(format!("{fits}.json")));
        for long in ["a".repeat(201), "B".repeat(84)] {
            let name = state_file(dir, &long)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .unwrap();
            assert!(name.starts_with('~') && name.len() == 70, "{name}");
        }
        assert_ne!(
            state_file(dir, &"a".repeat(201)),
            state_file(dir, &"a".repeat(202))
        );
    }

    #[tokio::test]
    async fn load_removes_leftover_temp_files_of_its_bridge_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file(dir.path(), "b");
        std::fs::write(dir.path().join("b.tmp.1.2"), b"partial").unwrap();
        std::fs::write(dir.path().join("c.tmp.1.2"), b"other").unwrap();
        assert!(load(&path).await.is_empty());
        assert!(!dir.path().join("b.tmp.1.2").exists());
        assert!(dir.path().join("c.tmp.1.2").exists());
    }

    #[tokio::test]
    async fn saved_state_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file(dir.path(), "b");
        let mut filters = RemoteFilters::new();
        filters
            .entry("remote:1883".to_string())
            .or_default()
            .extend(["a/#".to_string(), "$share/g/b/#".to_string()]);
        save(&path, &filters).await.unwrap();
        assert_eq!(load(&path).await, filters);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("b.json")]);
    }

    #[tokio::test]
    async fn missing_empty_or_malformed_state_loads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file(dir.path(), "b");
        assert!(load(&path).await.is_empty());
        for contents in [&b""[..], b"{not json", b"[1,2]", b"{\"remote\":\"a/#\"}"] {
            std::fs::write(&path, contents).unwrap();
            assert!(load(&path).await.is_empty(), "{contents:?}");
        }
    }

    #[tokio::test]
    async fn save_replaces_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file(dir.path(), "b");
        std::fs::write(&path, b"{not json").unwrap();
        let mut filters = RemoteFilters::new();
        filters
            .entry("remote:1883".to_string())
            .or_default()
            .insert("a/#".to_string());
        save(&path, &filters).await.unwrap();
        assert_eq!(load(&path).await, filters);
    }
}
