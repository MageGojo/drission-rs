use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rand::{Rng, distributions::Alphanumeric};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};

use crate::engine::BrowserState;
use crate::paths;
use crate::protocol::{BackendKind, DaemonRequest, EngineCommand, JsonResponse, StateFile};

pub async fn run_server(
    backend: BackendKind,
    headless: bool,
    user_data_dir: Option<PathBuf>,
) -> Result<()> {
    paths::ensure_cli_dir().await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let token = random_token();
    let state_file = StateFile {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        token,
        pid: std::process::id(),
        backend,
    };
    let browser = BrowserState::launch(backend, headless, user_data_dir).await?;
    write_state_file(&state_file).await?;
    let browser = Arc::new(Mutex::new(browser));
    let (stop_tx, mut stop_rx) = watch::channel(false);

    println!(
        "drs serve listening on {} (backend={backend}, pid={})",
        state_file.endpoint(),
        state_file.pid
    );

    // The browser can exit without a final RPC. Reap it even with idle shutdown disabled.
    let mut child_check = tokio::time::interval(Duration::from_secs(1));
    child_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = child_check.tick() => {
                if browser.try_lock().is_ok_and(|guard| guard.browser_exited()) {
                    break;
                }
            }
            accept = listener.accept() => {
                let (stream, _) = accept?;
                let browser = browser.clone();
                let token = state_file.token.clone();
                let stop_tx = stop_tx.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(stream, browser, token, stop_tx).await;
                });
            }
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = remove_state_file().await;
    Ok(())
}

fn daemon_rpc_timeout_ms() -> u64 {
    std::env::var("DRS_DAEMON_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000)
}

pub async fn send_to_daemon(command: EngineCommand) -> Result<JsonResponse> {
    let state = match read_state_file().await {
        Ok(state) => state,
        Err(e) => {
            return Ok(JsonResponse::err(
                "daemon_not_running",
                format!("drs daemon is not running: {e}"),
                Some("start it with `drs serve --headless`".to_string()),
            ));
        }
    };
    let mut stream = match TcpStream::connect(state.endpoint()).await {
        Ok(stream) => stream,
        Err(e) => {
            let _ = remove_state_file().await;
            return Ok(JsonResponse::err(
                "daemon_unreachable",
                format!("cannot connect to drs daemon: {e}"),
                Some("start it with `drs serve --headless`".to_string()),
            ));
        }
    };
    let req = DaemonRequest {
        token: state.token,
        command,
    };
    let line = serde_json::to_string(&req)? + "\n";
    stream.write_all(line.as_bytes()).await?;
    stream.flush().await?;

    let timeout_ms = daemon_rpc_timeout_ms();
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    match tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        reader.read_line(&mut buf),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            return Ok(JsonResponse::err(
                "daemon_error",
                format!("failed reading daemon response: {e}"),
                Some("retry the request; the daemon may have crashed".to_string()),
            ));
        }
        Err(_) => {
            return Ok(JsonResponse::err(
                "timeout",
                format!("daemon command timed out after {timeout_ms}ms"),
                Some(
                    "page may be automation-hostile; try `drs snapshot` / browser_snapshot, or raise DRS_DAEMON_TIMEOUT_MS"
                        .to_string(),
                ),
            ));
        }
    }
    if buf.trim().is_empty() {
        return Ok(JsonResponse::err(
            "empty_response",
            "daemon closed without a response",
            Some("check the `drs serve` terminal for errors".to_string()),
        ));
    }
    Ok(serde_json::from_str(buf.trim())?)
}

pub async fn read_state_file() -> Result<StateFile> {
    let path = paths::state_path()?;
    let data = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("read {}", path.display()))?;
    Ok(serde_json::from_str(&data)?)
}

pub async fn write_state_file(state: &StateFile) -> Result<()> {
    let path = paths::state_path()?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&path, serde_json::to_string_pretty(state)?).await?;
    Ok(())
}

pub async fn remove_state_file() -> Result<()> {
    let path = paths::state_path()?;
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Return true when the on-disk daemon state responds to `status`.
pub async fn daemon_is_healthy() -> bool {
    let Ok(state) = read_state_file().await else {
        return false;
    };
    ping_daemon(&state).await
}

async fn ping_daemon(state: &StateFile) -> bool {
    let Ok(mut stream) = TcpStream::connect(state.endpoint()).await else {
        let _ = remove_state_file().await;
        return false;
    };
    let req = DaemonRequest {
        token: state.token.clone(),
        command: EngineCommand::Status,
    };
    let Ok(line) = serde_json::to_string(&req) else {
        return false;
    };
    if stream.write_all((line + "\n").as_bytes()).await.is_err() {
        return false;
    }
    if stream.flush().await.is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    if reader.read_line(&mut buf).await.is_err() {
        return false;
    }
    serde_json::from_str::<JsonResponse>(buf.trim())
        .ok()
        .is_some_and(|resp| resp.ok)
}

/// Start `drs serve` in the background when no healthy daemon exists.
pub async fn ensure_daemon(
    backend: BackendKind,
    headless: bool,
    user_data_dir: Option<PathBuf>,
) -> Result<StateFile> {
    if daemon_is_healthy().await {
        return read_state_file().await;
    }

    // 首次下载可能超过后台进程的 30 秒就绪窗口。在前台准备好,下载失败
    // 也能把具体错误交给调用者,而不是丢进已脱离的 serve 的 stderr。
    #[cfg(all(target_os = "macos", feature = "cdp"))]
    if backend == BackendKind::Cdp && headless {
        drission::cdp::fetch::ensure_chrome_for_launch(headless).await?;
        if daemon_is_healthy().await {
            return read_state_file().await;
        }
    }

    spawn_daemon(backend, headless, user_data_dir)?;

    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(state) = read_state_file().await {
            if ping_daemon(&state).await {
                return Ok(state);
            }
        }
    }

    anyhow::bail!("timed out waiting for `drs serve` to become ready")
}

fn spawn_daemon(
    backend: BackendKind,
    headless: bool,
    user_data_dir: Option<PathBuf>,
) -> Result<()> {
    let exe = std::env::current_exe().context("resolve current drs executable")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("serve").arg("--backend").arg(backend.to_string());
    if headless {
        cmd.arg("--headless");
    }
    if let Some(dir) = user_data_dir {
        cmd.arg("--user-data-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach into its own process group so the daemon (and its browser + login
    // state) survives even when the spawning CLI/MCP process is killed, e.g.
    // when Cursor restarts the MCP server.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .context("spawn background `drs serve` process")?;
    Ok(())
}

async fn handle_connection(
    stream: TcpStream,
    browser: Arc<Mutex<BrowserState>>,
    token: String,
    stop_tx: watch::Sender<bool>,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;

    let response = match serde_json::from_str::<DaemonRequest>(line.trim()) {
        Ok(req) if req.token == token => {
            let mut guard = browser.lock().await;
            if guard.browser_exited() {
                // Never report a dead browser as healthy from cached tab metadata.
                let _ = stop_tx.send(true);
                JsonResponse::err("browser_exited", "managed browser exited", None)
            } else {
                match guard.execute(req.command).await {
                    Ok(result) => {
                        if result.stop {
                            let _ = stop_tx.send(true);
                        }
                        JsonResponse::ok(result.data)
                    }
                    Err(e) => JsonResponse::err("command_failed", e.to_string(), None),
                }
            }
        }
        Ok(_) => JsonResponse::err(
            "unauthorized",
            "daemon token mismatch",
            Some("delete the stale state file or restart `drs serve`".to_string()),
        ),
        Err(e) => JsonResponse::err("bad_request", e.to_string(), None),
    };

    let mut stream = reader.into_inner();
    stream
        .write_all((serde_json::to_string(&response)? + "\n").as_bytes())
        .await?;
    stream.flush().await?;
    Ok(())
}

fn random_token() -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect()
}
