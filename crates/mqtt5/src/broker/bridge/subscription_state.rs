use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::AsyncWriteExt;
use tracing::{debug, warn};

const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) type RemoteFilters = BTreeMap<String, BTreeSet<String>>;

pub(crate) fn state_file(dir: &Path, bridge_name: &str) -> PathBuf {
    let mut name = String::with_capacity(bridge_name.len() + 5);
    for byte in bridge_name.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            name.push(char::from(byte));
        } else {
            name.push('%');
            name.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            name.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
        }
    }
    name.push_str(".json");
    dir.join(name)
}

pub(crate) async fn load(path: &Path) -> RemoteFilters {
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

pub(crate) async fn save(path: &Path, filters: &RemoteFilters) -> std::io::Result<()> {
    let serialized = serde_json::to_vec(filters)?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let installed = match write_synced(&temp, &serialized).await {
        Ok(()) => tokio::fs::rename(&temp, path).await,
        Err(e) => Err(e),
    };
    if installed.is_err() {
        if let Err(e) = tokio::fs::remove_file(&temp).await {
            debug!(path = %temp.display(), error = %e, "Could not remove bridge subscription state temp file");
        }
    }
    installed
}

async fn write_synced(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = tokio::fs::File::create(path).await?;
    file.write_all(contents).await?;
    file.sync_all().await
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
        assert_eq!(percent, dir.join("%252F.json"));
        assert_eq!(slashed.parent(), Some(dir));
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
