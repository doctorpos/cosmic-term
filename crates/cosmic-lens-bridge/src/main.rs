#![forbid(unsafe_code)]
//! `cosmic-lens-bridge`: lightweight always-on PC daemon exposing a private `0600`
//! Unix Domain Socket (`~/.local/state/herdr-lens/lens.sock`) multiplexed over a
//! single auto-reconnecting `ssh -T <host> ~/.local/bin/herdr-lens --bridge`
//! session. Zero TCP ports are opened on `127.0.0.1` and `sshd` retains
//! `AllowStreamLocalForwarding remote` unchanged.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cosmic_lens_core::protocol::{
    RequestKind, ResponsePayload, WireRequest, WireResponse, default_client_socket_path,
    read_frame, write_frame,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, mpsc};

struct UpstreamClient {
    tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<WireResponse>>>>,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("cosmic-lens-bridge {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let ssh_host = std::env::var("COSMIC_LENS_SSH_HOST").unwrap_or_else(|_| "my-vps".into());
    let mut remote_cmd = std::env::var("COSMIC_LENS_REMOTE_CMD")
        .unwrap_or_else(|_| "~/.local/bin/herdr-lens --bridge".into());
    if !remote_cmd.split_whitespace().any(|tok| tok == "--bridge") {
        remote_cmd.push_str(" --bridge");
    }
    let socket_path = default_client_socket_path();

    let listener = bind_private_socket(&socket_path).expect("bind local 0600 lens socket");
    eprintln!(
        "cosmic-lens-bridge listening on {} (mode 0600) -> ssh {ssh_host}",
        socket_path.display()
    );

    let (events_tx, _) = broadcast::channel::<WireResponse>(64);
    let upstream: Arc<Mutex<Option<Arc<UpstreamClient>>>> = Arc::new(Mutex::new(None));
    let next_wire_id = Arc::new(AtomicU64::new(1));

    // Supervisor task maintaining one persistent SSH stdio bridge with exponential backoff.
    let sup_upstream = Arc::clone(&upstream);
    let sup_events = events_tx.clone();
    let sup_host = ssh_host.clone();
    let sup_cmd = remote_cmd.clone();
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match spawn_ssh_upstream(&sup_host, &sup_cmd, sup_events.clone()).await {
                Ok((client, wait_task)) => {
                    *sup_upstream.lock().await = Some(Arc::clone(&client));
                    // Subscribe once on upstream so pushed `lens` events fan out to all windows.
                    let sub = WireRequest {
                        id: 0,
                        kind: RequestKind::Subscribe,
                    };
                    if let Ok(bytes) = serde_json::to_vec(&sub) {
                        let _ = client.tx.send(bytes).await;
                    }
                    backoff = Duration::from_secs(1);
                    let _ = wait_task.await;
                    *sup_upstream.lock().await = None;
                    // Fail any in-flight local waiters immediately on drop.
                    for (id, waiter) in client.pending.lock().await.drain() {
                        let _ = waiter
                            .send(WireResponse {
                                id,
                                payload: ResponsePayload::Error {
                                    code: "tunnel_down".into(),
                                    message: "SSH bridge disconnected".into(),
                                },
                            })
                            .await;
                    }
                }
                Err(err) => {
                    eprintln!("cosmic-lens-bridge ssh connect error: {err}");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    });

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let up = Arc::clone(&upstream);
                        let ev = events_tx.clone();
                        let id_gen = Arc::clone(&next_wire_id);
                        tokio::spawn(async move {
                            handle_local_client(stream, up, ev, id_gen).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("cosmic-lens-bridge accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    let _ = std::fs::remove_file(&socket_path);
}

fn bind_private_socket(socket_path: &PathBuf) -> Result<UnixListener, String> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    if socket_path.exists() {
        std::fs::remove_file(socket_path)
            .map_err(|e| format!("remove stale socket {}: {e}", socket_path.display()))?;
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("bind {}: {e}", socket_path.display()))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", socket_path.display()))?;
    Ok(listener)
}

async fn spawn_ssh_upstream(
    host: &str,
    remote_cmd: &str,
    events: broadcast::Sender<WireResponse>,
) -> Result<(Arc<UpstreamClient>, tokio::task::JoinHandle<()>), String> {
    let mut cmd = Command::new("ssh");
    cmd.arg("-T")
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("IPQoS=lowdelay")
        .arg("-o")
        .arg("ConnectTimeout=10")
        .arg("-o")
        .arg("ServerAliveInterval=15")
        .arg("-o")
        .arg("ServerAliveCountMax=3")
        .arg(host)
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("spawn ssh failed: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing ssh stdin".to_owned())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing ssh stdout".to_owned())?;

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);
    let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<WireResponse>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let client = Arc::new(UpstreamClient {
        tx,
        pending: Arc::clone(&pending),
    });

    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut stdin, &frame).await.is_err() {
                break;
            }
        }
    });

    let reader_pending = Arc::clone(&pending);
    let reader = tokio::spawn(async move {
        while let Ok(Some(raw)) = read_frame(&mut stdout).await {
            let Ok(resp) = serde_json::from_slice::<WireResponse>(&raw) else {
                continue;
            };
            if matches!(resp.payload, ResponsePayload::Event { .. }) {
                let _ = events.send(resp);
            } else if let Some(waiter) = reader_pending.lock().await.remove(&resp.id) {
                let _ = waiter.send(resp).await;
            }
        }
    });

    let wait_task = tokio::spawn(async move {
        tokio::select! {
            _ = reader => {}
            _ = writer => {}
            _ = child.wait() => {}
        }
        let _ = child.kill().await;
    });

    Ok((client, wait_task))
}

async fn handle_local_client(
    stream: UnixStream,
    upstream: Arc<Mutex<Option<Arc<UpstreamClient>>>>,
    events: broadcast::Sender<WireResponse>,
    next_wire_id: Arc<AtomicU64>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<WireResponse>(64);

    let writer_task = tokio::spawn(async move {
        while let Some(resp) = out_rx.recv().await {
            let Ok(bytes) = serde_json::to_vec(&resp) else {
                continue;
            };
            if write_frame(&mut writer, &bytes).await.is_err() {
                break;
            }
        }
    });

    let mut sub_task: Option<tokio::task::JoinHandle<()>> = None;

    while let Ok(Some(raw)) = read_frame(&mut reader).await {
        let Ok(req) = serde_json::from_slice::<WireRequest>(&raw) else {
            let _ = out_tx
                .send(WireResponse {
                    id: 0,
                    payload: ResponsePayload::Error {
                        code: "bad_request".into(),
                        message: "invalid JSON".into(),
                    },
                })
                .await;
            continue;
        };

        if matches!(req.kind, RequestKind::Subscribe) {
            if sub_task.is_none() {
                let mut rx = events.subscribe();
                let sub_out = out_tx.clone();
                sub_task = Some(tokio::spawn(async move {
                    while let Ok(ev) = rx.recv().await {
                        if sub_out.send(ev).await.is_err() {
                            break;
                        }
                    }
                }));
            }
            let _ = out_tx
                .send(WireResponse {
                    id: req.id,
                    payload: ResponsePayload::Subscribed,
                })
                .await;
            continue;
        }

        let Some(up) = upstream.lock().await.clone() else {
            let _ = out_tx
                .send(WireResponse {
                    id: req.id,
                    payload: ResponsePayload::Error {
                        code: "tunnel_down".into(),
                        message: "SSH bridge offline".into(),
                    },
                })
                .await;
            continue;
        };

        let wire_id = next_wire_id.fetch_add(1, Ordering::Relaxed);
        let client_id = req.id;
        let forwarded = WireRequest {
            id: wire_id,
            kind: req.kind,
        };
        let Ok(bytes) = serde_json::to_vec(&forwarded) else {
            continue;
        };
        let (resp_tx, mut resp_rx) = mpsc::channel::<WireResponse>(1);
        up.pending.lock().await.insert(wire_id, resp_tx);
        if up.tx.send(bytes).await.is_err() {
            up.pending.lock().await.remove(&wire_id);
            let _ = out_tx
                .send(WireResponse {
                    id: client_id,
                    payload: ResponsePayload::Error {
                        code: "tunnel_down".into(),
                        message: "SSH bridge write failed".into(),
                    },
                })
                .await;
            continue;
        }

        let reply_tx = out_tx.clone();
        tokio::spawn(async move {
            if let Some(mut resp) = resp_rx.recv().await {
                resp.id = client_id;
                let _ = reply_tx.send(resp).await;
            }
        });
    }

    if let Some(h) = sub_task {
        h.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}
