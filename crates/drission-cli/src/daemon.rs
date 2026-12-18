use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rand::{Rng, distributions::Alphanumeric};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};

use crate::engine::BrowserState;
use crate::paths;
use crate::protocol::{BackendKind, DaemonRequest, EngineCommand, JsonResponse, StateFile};

/// Default idle auto-reclaim window (5 minutes) when users or MCP agents forget
/// to run `drs stop`. Cookies persist in the on-disk profile, and MCP /
/// `--ensure-serve` transparently restarts the daemon on the next command.
/// Pass `--idle-timeout-secs 0` or `DRS_IDLE_TIMEOUT_SECS=0` to disable.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

/// Shorter idle auto-reclaim window (60 seconds) once all tabs have been closed
/// via `drs close` / `browser_close`.
const EMPTY_TABS_IDLE_TIMEOUT_SECS: u64 = 60;

const PING_TIMEOUT: Duration = Duration::from_secs(3);

fn resolve_idle_timeout_secs(explicit: Option<u64>) -> u64 {
    explicit
        .or_else(|| {
            std::env::var("DRS_IDLE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)
}

fn effective_idle_timeout(configured_secs: u64, tab_count: usize) -> Option<Duration> {
    if configured_secs == 0 {
        return None;
    }
    let secs = if tab_count == 0 {
        configured_secs.min(EMPTY_TABS_IDLE_TIMEOUT_SECS)
    } else {
        configured_secs
    };
    Some(Duration::from_secs(secs))
}

pub async fn run_server(
    backend: BackendKind,
    headless: bool,
    user_data_dir: Option<PathBuf>,
    idle_timeout_secs: Option<u64>,
) -> Result<()> {
    paths::ensure_cli_dir().await?;

    // The startup lock belongs to the caller of ensure_daemon, not the server.
    // Hold a separate lease until state cleanup, including for direct `serve`.
    #[cfg(unix)]
    let _owner = lock_file(paths::cli_dir()?.join("drs-server.owner"), libc::LOCK_NB)
        .context("cannot claim daemon directory; another drs serve may be running")?;
    if let Ok(previous) = read_state_file().await {
        if pid_is_alive(previous.pid) || ping_daemon(&previous).await {
            anyhow::bail!(
                "an existing daemon owns this directory; use drs ensure-serve or drs stop"
            );
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let token = random_token();
    let my_pid = std::process::id();
    let state_file = StateFile {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        token,
        pid: my_pid,
        backend,
    };
    let browser = BrowserState::launch(backend, headless, user_data_dir).await?;
    write_state_file(&state_file).await?;
    let browser = Arc::new(Mutex::new(browser));
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let idle_secs = resolve_idle_timeout_secs(idle_timeout_secs);
    let epoch = Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));

    println!(
        "drs serve listening on {} (backend={backend}, pid={}, idle_timeout_secs={idle_secs})",
        state_file.endpoint(),
        state_file.pid
    );

    let mut idle_ticker = tokio::time::interval(Duration::from_secs(5));
    idle_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
                let Ok((stream, _)) = accept else {
                    break;
                };
                touch_activity(&last_activity_ms, epoch);
                let browser = browser.clone();
                let token = state_file.token.clone();
                let stop_tx = stop_tx.clone();
                let last_activity_ms = last_activity_ms.clone();
                let in_flight = in_flight.clone();
                tokio::spawn(async move {
                    in_flight.fetch_add(1, Ordering::SeqCst);
                    touch_activity(&last_activity_ms, epoch);
                    let _ = handle_connection(stream, browser, token, stop_tx).await;
                    touch_activity(&last_activity_ms, epoch);
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                });
            }
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    break;
                }
            }
            _ = idle_ticker.tick(), if idle_secs > 0 => {
                if in_flight.load(Ordering::SeqCst) > 0 {
                    continue;
                }
                let elapsed = now_offset_ms(epoch)
                    .saturating_sub(last_activity_ms.load(Ordering::SeqCst));
                let Ok(guard) = browser.try_lock() else {
                    continue;
                };
                if guard.has_active_session_guard() {
                    touch_activity(&last_activity_ms, epoch);
                    continue;
                }
                if let Some(limit) = effective_idle_timeout(idle_secs, guard.tab_count()) {
                    if Duration::from_millis(elapsed) >= limit {
                        break;
                    }
                }
            }
            _ = shutdown_signal() => {
                break;
            }
        }
    }

    // Guarantee browser termination on every exit path (explicit `stop`, idle
    // auto-reclaim, SIGTERM/SIGINT/SIGHUP, or listener error).
    {
        let mut guard = browser.lock().await;
        let _ = guard.shutdown().await;
    }
    let _ = remove_state_file_for_pid(my_pid).await;
    Ok(())
}

fn now_offset_ms(epoch: Instant) -> u64 {
    epoch.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn touch_activity(last_activity_ms: &AtomicU64, epoch: Instant) {
    last_activity_ms.store(now_offset_ms(epoch), Ordering::SeqCst);
}

/// Wait for OS termination signal (`SIGINT`, plus `SIGTERM` / `SIGHUP` on Unix)
/// so killed daemons or standalone MCP servers tear down their browser process
/// instead of leaving orphaned Chrome icons in the macOS Dock.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match &mut sigterm {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match &mut sighup {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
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
            if !pid_is_alive(state.pid) {
                let _ = remove_state_file_for_pid(state.pid).await;
            }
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

async fn remove_state_file_for_pid(expected_pid: u32) -> Result<()> {
    if let Ok(current) = read_state_file().await {
        if current.pid == expected_pid {
            return remove_state_file().await;
        }
    }
    Ok(())
}

fn pid_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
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
    let ping = tokio::time::timeout(PING_TIMEOUT, async {
        let Ok(mut stream) = TcpStream::connect(state.endpoint()).await else {
            if !pid_is_alive(state.pid) {
                let _ = remove_state_file_for_pid(state.pid).await;
            }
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
    })
    .await;
    ping.unwrap_or(false)
}

#[cfg(unix)]
fn lock_file(path: PathBuf, flags: libc::c_int) -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // SAFETY: the file owns this descriptor for the entire call. Closing it
    // releases the lock, including on abnormal daemon termination.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | flags) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(file)
}

/// Start `drs serve` in the background when no healthy daemon exists.
pub async fn ensure_daemon(
    backend: BackendKind,
    headless: bool,
    user_data_dir: Option<PathBuf>,
    idle_timeout_secs: Option<u64>,
) -> Result<StateFile> {
    if daemon_is_healthy().await {
        return read_state_file().await;
    }

    // Serialize concurrent `ensure_daemon` callers (e.g. multiple MCP servers
    // or parallel agent tool calls) so only one `drs serve` + Chrome instance
    // is spawned and everyone else reuses it.
    #[cfg(unix)]
    let _startup_lock = {
        paths::ensure_cli_dir().await?;
        let path = paths::daemon_lock_path()?;
        tokio::task::spawn_blocking(move || lock_file(path, 0)).await??
    };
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

    // A slow status RPC is not permission to replace a busy daemon. Allow
    // a shutting-down owner a brief window to remove its own state.
    #[cfg(unix)]
    if let Ok(previous) = read_state_file().await {
        if pid_is_alive(previous.pid) {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !pid_is_alive(previous.pid) || !paths::state_path()?.exists() {
                    break;
                }
            }
            if pid_is_alive(previous.pid) && paths::state_path()?.exists() {
                if daemon_is_healthy().await {
                    return read_state_file().await;
                }
                anyhow::bail!(
                    "existing drs daemon is busy or unresponsive; not starting a second browser"
                );
            }
        }
    }
    spawn_daemon(backend, headless, user_data_dir, idle_timeout_secs)?;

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
    idle_timeout_secs: Option<u64>,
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
    if let Some(secs) = idle_timeout_secs {
        cmd.arg("--idle-timeout-secs").arg(secs.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn daemon_owner_excludes_competitors_until_drop() {
        let path = std::env::temp_dir().join(format!("drs-owner-{}", random_token()));
        let owner = lock_file(path.clone(), libc::LOCK_NB).unwrap();
        assert!(lock_file(path.clone(), libc::LOCK_NB).is_err());
        drop(owner);
        drop(lock_file(path.clone(), libc::LOCK_NB).unwrap());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn effective_idle_timeout_honors_zero_and_shortens_empty_tabs() {
        assert_eq!(effective_idle_timeout(0, 2), None);
        assert_eq!(effective_idle_timeout(0, 0), None);
        assert_eq!(
            effective_idle_timeout(300, 1),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            effective_idle_timeout(300, 0),
            Some(Duration::from_secs(EMPTY_TABS_IDLE_TIMEOUT_SECS))
        );
        assert_eq!(effective_idle_timeout(15, 0), Some(Duration::from_secs(15)));
    }
}
