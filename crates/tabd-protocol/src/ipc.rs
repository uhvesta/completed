//! Optional `0600` Unix domain socket IPC serving [`StatusSnapshot`] for `tabd status`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tabd_core::hash_bytes;
use tabd_engine::{StatusSnapshot, TabdEngine};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Errors returned by Unix socket IPC server or client queries.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC Unix domain sockets are not supported on this platform")]
    UnsupportedPlatform,

    #[error("IPC I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Computes the 16-hex-char workspace hash matching [`TabdEngine`] (`sha256[..8]`).
pub fn workspace_hash(workspace_root: Option<&Path>) -> String {
    match workspace_root {
        Some(p) => {
            let norm = p.to_string_lossy();
            let digest = hash_bytes(norm.as_bytes());
            hex::encode(&digest[..8])
        }
        None => {
            let mut hasher = Sha256::new();
            hasher.update(b"ephemeral-workspace");
            let out: [u8; 32] = hasher.finalize().into();
            hex::encode(&out[..8])
        }
    }
}

/// Resolves the canonical IPC socket path:
/// `$XDG_RUNTIME_DIR/tabd/<workspace-hash>.sock`, falling back to
/// `/tmp/tabd-<uid>/<workspace-hash>.sock`.
pub fn ipc_socket_path(workspace_root: Option<&Path>) -> PathBuf {
    let hash = workspace_hash(workspace_root);
    let base_dir = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("tabd"),
        _ => PathBuf::from(format!("/tmp/tabd-{}", current_uid())),
    };
    base_dir.join(format!("{hash}.sock"))
}

#[cfg(unix)]
fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;

    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(meta) = std::fs::metadata(home) {
            return meta.uid();
        }
    }
    if let Ok(output) = std::process::Command::new("id").arg("-u").output() {
        if output.status.success() {
            if let Ok(uid) = String::from_utf8_lossy(&output.stdout).trim().parse::<u32>() {
                return uid;
            }
        }
    }
    0
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

/// Unix domain socket server exposing [`StatusSnapshot`] JSON for `tabd status`.
#[cfg(unix)]
pub struct IpcServer {
    engine: Arc<Mutex<TabdEngine>>,
    socket_path: PathBuf,
    listener: tokio::net::UnixListener,
}

#[cfg(unix)]
impl IpcServer {
    /// Binds an IPC socket at the canonical path for `workspace_root` with `0600` permissions.
    pub async fn bind(
        engine: Arc<Mutex<TabdEngine>>,
        workspace_root: Option<&Path>,
    ) -> Result<Self, IpcError> {
        let path = ipc_socket_path(workspace_root);
        Self::bind_at(engine, path).await
    }

    /// Binds an IPC socket at an explicit `socket_path` with `0600` permissions.
    pub async fn bind_at(
        engine: Arc<Mutex<TabdEngine>>,
        socket_path: PathBuf,
    ) -> Result<Self, IpcError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(parent).map_err(|source| IpcError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }

        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener =
            tokio::net::UnixListener::bind(&socket_path).map_err(|source| IpcError::Io {
                path: socket_path.display().to_string(),
                source,
            })?;

        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |source| IpcError::Io {
                path: socket_path.display().to_string(),
                source,
            },
        )?;

        Ok(Self {
            engine,
            socket_path,
            listener,
        })
    }

    /// Returns the filesystem path of the bound Unix domain socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Serves incoming `tabd status` connections until `cancel` is triggered.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), IpcError> {
        use tokio::io::AsyncWriteExt;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = self.listener.accept() => {
                    let (mut stream, _) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            tracing::warn!(error = %e, "IPC accept error");
                            continue;
                        }
                    };
                    let snap = {
                        let engine = self.engine.lock().await;
                        engine.status_snapshot()
                    };
                    let mut payload = serde_json::to_vec(&snap)?;
                    payload.push(b'\n');
                    if let Err(e) = stream.write_all(&payload).await {
                        tracing::debug!(error = %e, "IPC client write failed");
                    }
                    let _ = stream.shutdown().await;
                }
            }
        }
        Ok(())
    }

    /// Spawns the IPC server loop onto the Tokio runtime.
    pub fn spawn(self, cancel: CancellationToken) -> tokio::task::JoinHandle<Result<(), IpcError>> {
        tokio::spawn(async move { self.run(cancel).await })
    }
}

#[cfg(unix)]
impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Queries the running daemon's [`StatusSnapshot`] over the canonical Unix domain socket
/// for `workspace_root`.
pub async fn query_daemon_status(
    workspace_root: Option<&Path>,
) -> Result<StatusSnapshot, IpcError> {
    let path = ipc_socket_path(workspace_root);
    query_daemon_status_at(&path).await
}

/// Queries a running daemon's [`StatusSnapshot`] at an explicit Unix socket `socket_path`.
#[cfg(unix)]
pub async fn query_daemon_status_at(socket_path: &Path) -> Result<StatusSnapshot, IpcError> {
    use tokio::io::AsyncReadExt;

    let mut stream =
        tokio::net::UnixStream::connect(socket_path)
            .await
            .map_err(|source| IpcError::Io {
                path: socket_path.display().to_string(),
                source,
            })?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .map_err(|source| IpcError::Io {
            path: socket_path.display().to_string(),
            source,
        })?;
    let snap: StatusSnapshot = serde_json::from_slice(&buf)?;
    Ok(snap)
}

#[cfg(not(unix))]
pub async fn query_daemon_status_at(_socket_path: &Path) -> Result<StatusSnapshot, IpcError> {
    Err(IpcError::UnsupportedPlatform)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tabd_core::{BackendPreset, Config, NoopTraceSink, TriggerPreset, VirtualClock};

    #[tokio::test]
    async fn unix_socket_ipc_roundtrip_and_0600_perms() {
        let cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Balanced);
        let clock = Arc::new(VirtualClock::new(1_000));
        let ws = PathBuf::from("/tmp/tabd_ipc_ws_test");
        let engine = TabdEngine::new(
            cfg,
            clock,
            None,
            None,
            Arc::new(NoopTraceSink),
            Some(&ws),
        )
        .unwrap();
        let expected_snap = engine.status_snapshot();
        let engine = Arc::new(Mutex::new(engine));

        let temp_dir = std::env::temp_dir().join(format!(
            "tabd_ipc_test_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let sock_path = temp_dir.join("test.sock");
        let server = IpcServer::bind_at(engine, sock_path.clone()).await.unwrap();

        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let cancel = CancellationToken::new();
        let task = server.spawn(cancel.clone());

        let got = query_daemon_status_at(&sock_path).await.unwrap();
        assert_eq!(got, expected_snap);

        cancel.cancel();
        task.await.unwrap().unwrap();
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn canonical_path_uses_xdg_runtime_or_tmp_fallback() {
        let p = ipc_socket_path(Some(Path::new("/tmp/my-repo")));
        assert!(p.to_string_lossy().ends_with(".sock"));
        assert_eq!(workspace_hash(None).len(), 16);
    }
}
