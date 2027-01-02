#![cfg(all(feature = "broker", unix))]

use mqtt5::broker::FileBackend;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn log_of_start_with_unreadable(name: &str, captured: &Captured) -> String {
    captured
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.path().join(".storage_version"), "3").expect("version");
    let path = retained_dir.join(name);
    std::fs::write(&path, b"{}").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend.shutdown().await.expect("shutdown");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(PoisonError::into_inner)).to_string()
}

#[tokio::test]
async fn unreadable_undecodable_tilde_name_leaves_a_migrated_directory_complete() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .expect("subscriber");
    let control = log_of_start_with_unreadable("bad%zz.json", &captured).await;
    let tilde = log_of_start_with_unreadable("~bad%zz.json", &captured).await;
    assert!(!control.contains("kept their old names"), "{control}");
    assert!(!tilde.contains("kept their old names"), "{tilde}");
}
