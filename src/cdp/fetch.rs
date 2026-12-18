//! **Chrome for Testing** 自动下载与分发(CDP 后端)。
//!
//! 对标 CloakBrowser / Camoufox 的「首次运行自动下载浏览器二进制」体验,但走 Google 官方
//! **Chrome for Testing** 分发(三平台齐全):解析平台 → 查询 last-known-good JSON →
//! 选匹配资产 → 流式下载 zip → 解压(unix 保留可执行位与符号链接,mac `.app` 内有符号链接)
//! → 定位 chrome 可执行文件。与 [`super::locate`](定位系统已装 Chrome)互补。
//!
//! 解析优先级([`ensure_chrome`]):
//! 1. 环境变量 `CHROME_BIN` / `DRISSION_CHROME`(经 [`super::locate`]);
//! 2. 系统已安装的 Chrome / Edge / Brave / Chromium(经 [`super::locate`],Windows 含注册表);
//! 3. 缓存目录(`~/.cache/drission/chrome/<platform>`)中已下载的 Chrome for Testing;
//! 4. 从 Chrome for Testing 下载当前平台最新 Stable。
//!
//! 跨平台预取:[`download_chrome_for`] 可下载**任意**平台(如在 mac 上预取 `win64`),
//! 用于分发 / 打包(对应「mac 和 win 都要」)。

use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::{Error, Result};

/// Chrome for Testing 已知良好版本索引(含各平台下载直链)。
const CFT_ENDPOINT: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
/// 每个里程碑(主版本)最新版索引(用于**锁定指定主版本**,如 137——与 wreq TLS 指纹对齐)。
const CFT_MILESTONE_ENDPOINT: &str = "https://googlechromelabs.github.io/chrome-for-testing/latest-versions-per-milestone-with-downloads.json";
const USER_AGENT: &str = concat!("drission-rs/", env!("CARGO_PKG_VERSION"));

/// 默认下载渠道。
pub const DEFAULT_CHANNEL: &str = "Stable";

#[derive(Debug, Deserialize)]
struct CftIndex {
    channels: std::collections::HashMap<String, Channel>,
}

/// 里程碑索引:`milestones["137"] = { version, downloads }`(复用 [`Channel`] 的形状)。
#[derive(Debug, Deserialize)]
struct CftMilestoneIndex {
    milestones: std::collections::HashMap<String, Channel>,
}

#[derive(Debug, Deserialize)]
struct Channel {
    #[serde(default)]
    version: String,
    downloads: Downloads,
}

#[derive(Debug, Deserialize)]
struct Downloads {
    #[serde(default)]
    chrome: Vec<Download>,
}

#[derive(Debug, Deserialize)]
struct Download {
    platform: String,
    url: String,
}

/// 当前平台对应的 Chrome for Testing 平台标记(资产命名 `chrome-<platform>.zip`)。
///
/// `mac-arm64` / `mac-x64` / `win64` / `win32` / `linux64`。
pub fn cft_platform() -> Result<&'static str> {
    let p = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "mac-arm64",
        ("macos", "x86_64") => "mac-x64",
        ("windows", "x86_64") => "win64",
        ("windows", "x86") => "win32",
        ("linux", "x86_64") => "linux64",
        (os, arch) => {
            return Err(Error::UnsupportedPlatform(format!(
                "Chrome for Testing 无 {os}/{arch} 资产"
            )));
        }
    };
    Ok(p)
}

/// 缓存根目录:`~/.cache/drission`(可用 `DRISSION_CACHE` 覆盖)。
pub fn cache_root() -> PathBuf {
    if let Ok(custom) = std::env::var("DRISSION_CACHE") {
        return PathBuf::from(custom);
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".cache").join("drission")
}

/// 给定平台解压后的 Chrome 可执行文件名(用于在解出目录里定位)。
fn chrome_exe_name(platform: &str) -> &'static str {
    if platform.starts_with("mac") {
        "Google Chrome for Testing"
    } else if platform.starts_with("win") {
        "chrome.exe"
    } else {
        "chrome"
    }
}

/// 确保本机有可用的 Chrome,返回其可执行文件路径。必要时自动下载 Chrome for Testing。
///
/// 优先级见[模块文档](self):环境变量 / 系统已装 → 缓存 → 下载当前平台 Stable。
pub async fn ensure_chrome() -> Result<PathBuf> {
    ensure_chrome_for_launch(false).await
}

/// 按启动模式预取 Chromium。macOS 无头默认只用独立的 Chrome for Testing,
/// 并准备带 `LSBackgroundOnly = true` 的后台 `.app` 副本,让无头进程作为后台应用启动;
/// 仍尊重显式 CHROME_BIN / DRISSION_CHROME。其它情况与 [`ensure_chrome`] 一致。
pub async fn ensure_chrome_for_launch(headless: bool) -> Result<PathBuf> {
    let resolved = if let Some(p) = super::locate::chrome_path_for_launch(headless) {
        tracing::debug!(path = %p.display(), "使用系统已定位的 Chrome");
        p
    } else {
        let platform = cft_platform()?;
        let result = download_chrome_for(platform, DEFAULT_CHANNEL).await;
        if cfg!(target_os = "macos") && headless {
            result.map_err(|e| Error::msg(format!(
                "CDP: macOS 无头模式需要独立的 Chrome for Testing,请检查下载或用 DRISSION_CHROME 指定测试版可执行文件: {e}"
            )))?
        } else {
            result?
        }
    };
    if headless {
        prepare_headless_exe(&resolved).await
    } else {
        Ok(resolved)
    }
}

/// 为无头启动准备可执行文件:macOS 下若目标位于 `.app/Contents/MacOS/<exe>` 应用包内
/// 且未声明 `LSBackgroundOnly = true`,在缓存目录克隆一份带 `LSBackgroundOnly = true` 并重签名的
/// 后台应用包,防止 `--headless=new` 注册到 LaunchServices 后出现在 Dock 栏 / 最近使用区。
/// 非 `.app` 二进制(如 `/usr/bin/false` 或 `chrome-headless-shell`)与非 macOS 平台原样返回。
pub(crate) async fn prepare_headless_exe(exe: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        if matches!(
            std::env::var("DRISSION_MACOS_DOCK").ok().as_deref(),
            Some("1") | Some("true") | Some("on")
        ) {
            return Ok(exe.to_path_buf());
        }
        // A visible fallback silently reintroduces the Dock collision. Only the
        // explicit opt-out above may launch the unmodified app bundle.
        let exe_owned = exe.to_path_buf();
        tokio::task::spawn_blocking(move || prepare_macos_headless_bundle_sync(&exe_owned))
            .await
            .map_err(|e| Error::msg(format!("macOS 无头应用包准备任务失败: {e}")))?
            .map_err(|e| Error::msg(format!("macOS 无头应用包准备失败,未启动原应用: {e}")))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(exe.to_path_buf())
    }
}

/// 确保**指定平台**的 Chrome for Testing 已下载到缓存,返回其可执行文件路径。
///
/// - 当前平台:返回的路径可直接传给 [`super::ChromiumBrowser::launch_with`] 启动;
/// - **其它平台**(跨平台预取,如在 mac 上取 `win64`):返回的可执行文件**无法在本机运行**,
///   仅用于分发 / 打包。
///
/// 缓存命中(`~/.cache/drission/chrome/<platform>` 下已有可执行文件)则直接复用、不重复下载。
pub async fn download_chrome_for(platform: &str, channel: &str) -> Result<PathBuf> {
    let chrome_root = cache_root().join("chrome");
    let dest = chrome_root.join(platform);
    let exe_name = chrome_exe_name(platform);

    // 缓存命中(已解压)。
    if let Some(found) = find_executable(&dest, exe_name) {
        tracing::debug!(path = %found.display(), "复用缓存中的 Chrome for Testing");
        return Ok(found);
    }

    tokio::fs::create_dir_all(&dest).await?;
    let zip_path = chrome_root.join(format!("chrome-{platform}.zip"));

    // 若已有预下载好的 zip(如外部下载器预置到 `~/.cache/drission/chrome/chrome-<platform>.zip`),
    // 直接解压复用,免重复网络下载;否则查 Chrome for Testing 索引并流式下载。
    if zip_path.exists() {
        tracing::info!(path = %zip_path.display(), "发现预下载的 Chrome zip,直接解压复用");
    } else {
        let (version, url) = pick_asset(platform, channel).await?;
        tracing::info!(%version, %platform, %channel, "缓存未命中,开始下载 Chrome for Testing …");
        download(&url, &zip_path).await?;
    }

    let dest_clone = dest.clone();
    let zip_clone = zip_path.clone();
    tokio::task::spawn_blocking(move || extract_zip(&zip_clone, &dest_clone))
        .await
        .map_err(|e| Error::Other(format!("解压任务 join 失败: {e}")))??;

    // 删除下载的 zip(失败不致命)。
    let _ = tokio::fs::remove_file(&zip_path).await;

    let found = find_executable(&dest, exe_name).ok_or_else(|| {
        Error::BrowserNotFound(format!(
            "解压后未找到 Chrome 可执行文件({exe_name}),目录: {}",
            dest.display()
        ))
    })?;

    // unix:确保主可执行文件有执行位(下载非本机平台时无意义但无害)。
    #[cfg(unix)]
    ensure_executable_bit(&found);

    Ok(found)
}

/// 确保**指定主版本(里程碑)**的 Chrome for Testing 已下载到缓存,返回可执行文件路径。
///
/// 用于把内置浏览器**锁定到某个 Chrome 主版本**(如 `137`),让其 TLS/JA3 指纹与 `wreq` 的
/// 模拟档(同主版本、同为 BoringSSL)对齐 —— 这样浏览器过盾拿到的 `cf_clearance` 能被 `wreq`
/// 协议请求复用更久(详见调用方 pgid_auto 的说明)。
///
/// 缓存目录 `~/.cache/drission/chrome/<platform>-m<milestone>`(与 Stable 缓存隔离,不互相覆盖)。
pub async fn download_chrome_milestone(platform: &str, milestone: &str) -> Result<PathBuf> {
    let chrome_root = cache_root().join("chrome");
    let dest = chrome_root.join(format!("{platform}-m{milestone}"));
    let exe_name = chrome_exe_name(platform);

    if let Some(found) = find_executable(&dest, exe_name) {
        tracing::debug!(path = %found.display(), "复用缓存中的 Chrome for Testing(指定里程碑)");
        return Ok(found);
    }

    tokio::fs::create_dir_all(&dest).await?;
    let zip_path = chrome_root.join(format!("chrome-{platform}-m{milestone}.zip"));
    if zip_path.exists() {
        tracing::info!(path = %zip_path.display(), "发现预下载的 Chrome zip(里程碑),直接解压复用");
    } else {
        let (version, url) = pick_asset_milestone(platform, milestone).await?;
        tracing::info!(%version, %platform, %milestone, "缓存未命中,下载指定里程碑 Chrome for Testing …");
        download(&url, &zip_path).await?;
    }

    let dest_clone = dest.clone();
    let zip_clone = zip_path.clone();
    tokio::task::spawn_blocking(move || extract_zip(&zip_clone, &dest_clone))
        .await
        .map_err(|e| Error::Other(format!("解压任务 join 失败: {e}")))??;
    let _ = tokio::fs::remove_file(&zip_path).await;

    let found = find_executable(&dest, exe_name).ok_or_else(|| {
        Error::BrowserNotFound(format!(
            "解压后未找到 Chrome 可执行文件({exe_name}),目录: {}",
            dest.display()
        ))
    })?;
    #[cfg(unix)]
    ensure_executable_bit(&found);
    Ok(found)
}

/// 查询里程碑索引,返回指定平台 / 主版本的 (version, url)。
async fn pick_asset_milestone(platform: &str, milestone: &str) -> Result<(String, String)> {
    let client = reqwest::Client::builder().user_agent(USER_AGENT).build()?;
    let index: CftMilestoneIndex = client
        .get(CFT_MILESTONE_ENDPOINT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let m = index.milestones.get(milestone).ok_or_else(|| {
        Error::BrowserNotFound(format!("Chrome for Testing 无里程碑 `{milestone}`"))
    })?;
    for dl in &m.downloads.chrome {
        if dl.platform == platform {
            return Ok((m.version.clone(), dl.url.clone()));
        }
    }
    Err(Error::BrowserNotFound(format!(
        "里程碑 `{milestone}` 无平台 `{platform}` 的 chrome 资产"
    )))
}

/// 查询 Chrome for Testing 索引,返回指定平台 / 渠道的 (version, url)。
async fn pick_asset(platform: &str, channel: &str) -> Result<(String, String)> {
    let client = reqwest::Client::builder().user_agent(USER_AGENT).build()?;
    let index: CftIndex = client
        .get(CFT_ENDPOINT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let ch = index.channels.get(channel).ok_or_else(|| {
        Error::BrowserNotFound(format!(
            "Chrome for Testing 无渠道 `{channel}`(可选 Stable/Beta/Dev/Canary)"
        ))
    })?;

    for dl in &ch.downloads.chrome {
        if dl.platform == platform {
            return Ok((ch.version.clone(), dl.url.clone()));
        }
    }
    Err(Error::BrowserNotFound(format!(
        "Chrome for Testing 渠道 `{channel}` 无平台 `{platform}` 的 chrome 资产"
    )))
}

/// 流式下载到文件(每 16 MiB 打一次进度日志)。Chrome / Lightpanda 共用。
pub(crate) async fn download(url: &str, dest: &Path) -> Result<()> {
    let client = reqwest::Client::builder().user_agent(USER_AGENT).build()?;
    let resp = client.get(url).send().await?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0);

    let mut file = tokio::fs::File::create(dest).await?;
    let mut downloaded: u64 = 0;
    let mut last_logged: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        if downloaded - last_logged > 16 * 1024 * 1024 {
            last_logged = downloaded;
            if total > 0 {
                tracing::info!(
                    "下载进度 {:.1}% ({}/{} MiB)",
                    downloaded as f64 / total as f64 * 100.0,
                    downloaded / 1024 / 1024,
                    total / 1024 / 1024
                );
            }
        }
    }
    file.flush().await?;
    Ok(())
}

/// 在目录下(有界深度)递归查找指定名字的可执行文件。
///
/// 深度给到 8,足以覆盖 mac `.app` 的嵌套(`chrome-mac-*/...app/Contents/MacOS/<exe>`)。
fn find_executable(root: &Path, target: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_file() && entry.file_name().to_string_lossy() == target {
                return Some(path);
            }
            if ft.is_dir() {
                subdirs.push(path);
            }
        }
        for sub in subdirs {
            if let Some(found) = walk(&sub, target, depth - 1) {
                return Some(found);
            }
        }
        None
    }
    walk(root, target, 8)
}

/// 同步解压 zip 到目标目录(在 unix 上保留权限与符号链接)。
fn extract_zip(zip_path: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let rel = match entry.enclosed_name() {
            Some(p) => p,
            None => continue, // 跳过不安全/非法路径
        };
        let outpath = dest.join(rel);

        let mode = entry.unix_mode();
        let is_symlink = mode.map(|m| m & 0o170000 == 0o120000).unwrap_or(false);

        if entry.is_dir() {
            std::fs::create_dir_all(&outpath)?;
            continue;
        }

        if let Some(parent) = outpath.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if is_symlink {
            #[cfg(unix)]
            {
                use std::io::Read;
                let mut target = String::new();
                entry.read_to_string(&mut target)?;
                // 已存在则先删,避免 symlink 创建失败
                let _ = std::fs::remove_file(&outpath);
                std::os::unix::fs::symlink(&target, &outpath)?;
            }
            #[cfg(not(unix))]
            {
                // 非 unix 平台:把符号链接当普通文件落地
                let mut out = std::fs::File::create(&outpath)?;
                std::io::copy(&mut entry, &mut out)?;
            }
            continue;
        }

        let mut out = std::fs::File::create(&outpath)?;
        std::io::copy(&mut entry, &mut out)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(m) = mode {
                std::fs::set_permissions(&outpath, std::fs::Permissions::from_mode(m))?;
            }
        }
    }
    Ok(())
}

/// 确保 unix 下文件带执行位(`u+x`),解压若丢了执行位时兜底。
#[cfg(unix)]
fn ensure_executable_bit(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perm = meta.permissions();
        let mode = perm.mode();
        if mode & 0o111 == 0 {
            perm.set_mode(mode | 0o755);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
}

/// 解析 macOS `<App>.app/Contents/MacOS/<exe>` 结构,返回 `(<App>.app, Info.plist, <exe_name>)`。
#[cfg(target_os = "macos")]
fn macos_app_bundle_parts(exe: &Path) -> Option<(PathBuf, PathBuf, std::ffi::OsString)> {
    if !exe.is_file() {
        return None;
    }
    let exe_name = exe.file_name()?.to_os_string();
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension()?.to_str()? != "app" {
        return None;
    }
    let plist = contents_dir.join("Info.plist");
    if !plist.is_file() {
        return None;
    }
    Some((app_dir.to_path_buf(), plist, exe_name))
}

#[cfg(target_os = "macos")]
fn plist_has_background_only_true(plist: &Path) -> bool {
    std::process::Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", "Print :LSBackgroundOnly"])
        .arg(plist)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .is_some_and(|out| {
            matches!(
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "true" | "1" | "yes"
            )
        })
}

#[cfg(target_os = "macos")]
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(target_os = "macos")]
fn file_stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}:{}", meta.len(), mtime)
        }
        Err(_) => "missing".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn prepare_macos_headless_bundle_sync(exe: &Path) -> Result<PathBuf> {
    prepare_macos_headless_bundle_in(exe, &cache_root())
}

#[cfg(target_os = "macos")]
fn prepare_macos_headless_bundle_in(exe: &Path, cache_base: &Path) -> Result<PathBuf> {
    use std::os::unix::io::AsRawFd;

    let Some((app_dir, src_plist, exe_name)) = macos_app_bundle_parts(exe) else {
        return Ok(exe.to_path_buf());
    };
    if plist_has_background_only_true(&src_plist) {
        return Ok(exe.to_path_buf());
    }

    let canonical_app = std::fs::canonicalize(&app_dir).unwrap_or_else(|_| app_dir.clone());
    let slot_hash = fnv1a64(canonical_app.as_os_str().to_string_lossy().as_bytes());
    let headless_root = cache_base.join("chrome").join("macos-headless");
    std::fs::create_dir_all(&headless_root)?;

    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(headless_root.join(".prepare.lock"))?;
    // 串行化并发无头启动的首次克隆与重签名,防止两个进程同时改写同一缓存副本。
    let lock_rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    if lock_rc != 0 {
        return Err(Error::Other(format!(
            "flock macos-headless lock failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // Do not overwrite a v1 copy in use. LSUIElement made Chromium 159
    // fail to resolve icudtl.dat before the debugging endpoint was ready.
    let slot_dir = headless_root.join(format!("v2-{slot_hash:016x}"));
    std::fs::create_dir_all(&slot_dir)?;
    let app_name = app_dir
        .file_name()
        .ok_or_else(|| Error::Other("invalid .app bundle name".to_string()))?;
    let target_app = slot_dir.join(app_name);
    let target_exe = target_app.join("Contents").join("MacOS").join(&exe_name);
    let stamp_path = slot_dir.join(".stamp-v2");
    let expected_stamp = format!(
        "v2|{}|{}|{}",
        canonical_app.display(),
        file_stamp(exe),
        file_stamp(&src_plist)
    );

    if target_exe.is_file()
        && std::fs::read_to_string(&stamp_path).ok().as_deref() == Some(expected_stamp.as_str())
        && plist_has_background_only_true(&target_app.join("Contents").join("Info.plist"))
    {
        return Ok(target_exe);
    }

    let staging_dir = slot_dir.join(format!(".staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::create_dir_all(&staging_dir)?;
    let staging_app = staging_dir.join(app_name);

    let build_res = (|| -> Result<()> {
        clone_macos_app_bundle(&app_dir, &staging_app)?;
        let _ = std::process::Command::new("/usr/bin/xattr")
            .arg("-cr")
            .arg(&staging_app)
            .status();

        let staging_plist = staging_app.join("Contents").join("Info.plist");
        let _ = std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Delete :LSBackgroundOnly"])
            .arg(&staging_plist)
            .output();
        let add_out = std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Add :LSBackgroundOnly bool true"])
            .arg(&staging_plist)
            .output()?;
        if !add_out.status.success() {
            return Err(Error::Other(format!(
                "PlistBuddy Add LSBackgroundOnly failed: {}",
                String::from_utf8_lossy(&add_out.stderr).trim()
            )));
        }

        if !plist_has_background_only_true(&staging_plist) {
            return Err(Error::msg("macOS 后台应用标记校验失败"));
        }
        codesign_macos_chromium_bundle(&staging_app)?;
        Ok(())
    })();

    if let Err(e) = build_res {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(e);
    }

    let _ = std::fs::remove_dir_all(&target_app);
    std::fs::rename(&staging_app, &target_app)?;
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::write(&stamp_path, expected_stamp.as_bytes())?;
    ensure_executable_bit(&target_exe);
    Ok(target_exe)
}

#[cfg(target_os = "macos")]
fn clone_macos_app_bundle(src_app: &Path, dst_app: &Path) -> Result<()> {
    // 同卷 APFS 优先走 `cp -cR`(clonefile 写时复制,零额外磁盘块、毫秒级完成,且完整保留符号链接)。
    let cow = std::process::Command::new("/bin/cp")
        .arg("-cR")
        .arg(src_app)
        .arg(dst_app)
        .output();
    if matches!(cow, Ok(ref out) if out.status.success()) {
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(dst_app);
    let out = std::process::Command::new("/bin/cp")
        .arg("-a")
        .arg(src_app)
        .arg(dst_app)
        .output()?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "cp -a {} -> {} failed: {}",
            src_app.display(),
            dst_app.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_codesign_adhoc(target: &Path) -> Result<()> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--preserve-metadata=entitlements", "--sign", "-"])
        .arg(target)
        .output()?;
    if !out.status.success() {
        return Err(Error::Other(format!(
            "codesign {} failed: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn is_real_entry(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink())
        .unwrap_or(false)
}

/// 由内向外对 Chromium `.app` 包执行保留权限(`allow-jit` 等)的 ad-hoc 重签名:
/// 1. `Libraries/*.dylib|*.so` → 2. `Helpers` 下独立可执行文件与嵌套 `Helper*.app` →
/// 3. `*.framework` → 4. `XPCServices`/`Library/LaunchServices` → 5. 顶层 `.app`,
/// 确保修改 `Info.plist` 后主进程与所有 Helper 子进程签名身份一致,满足 macOS arm64 与
/// Chromium `MachPortRendezvous` 校验。
#[cfg(target_os = "macos")]
fn codesign_macos_chromium_bundle(app_dir: &Path) -> Result<()> {
    fn sign_dylibs_recursive(dir: &Path) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !is_real_entry(&p) {
                continue;
            }
            if p.is_dir() {
                sign_dylibs_recursive(&p)?;
            } else if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("dylib") | Some("so")
            ) {
                run_codesign_adhoc(&p)?;
            }
        }
        Ok(())
    }

    fn sign_helpers_dir(helpers_dir: &Path) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(helpers_dir) else {
            return Ok(());
        };
        let mut helper_apps = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !is_real_entry(&p) {
                continue;
            }
            if p.is_dir() && p.extension().and_then(|e| e.to_str()) == Some("app") {
                helper_apps.push(p);
            } else if p.is_file() {
                run_codesign_adhoc(&p)?;
            }
        }
        for helper_app in helper_apps {
            sign_dylibs_recursive(&helper_app)?;
            run_codesign_adhoc(&helper_app)?;
        }
        Ok(())
    }

    let contents = app_dir.join("Contents");
    let frameworks_dir = contents.join("Frameworks");
    if frameworks_dir.is_dir() && is_real_entry(&frameworks_dir) {
        if let Ok(entries) = std::fs::read_dir(&frameworks_dir) {
            let mut frameworks = Vec::new();
            let mut nested_apps = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if !is_real_entry(&p) {
                    continue;
                }
                match p.extension().and_then(|e| e.to_str()) {
                    Some("framework") if p.is_dir() => frameworks.push(p),
                    Some("app") if p.is_dir() => nested_apps.push(p),
                    Some("dylib") | Some("so") if p.is_file() => run_codesign_adhoc(&p)?,
                    _ if p.is_file() => run_codesign_adhoc(&p)?,
                    _ => {}
                }
            }
            for nested_app in nested_apps {
                sign_dylibs_recursive(&nested_app)?;
                run_codesign_adhoc(&nested_app)?;
            }
            for fw in frameworks {
                let versions_dir = fw.join("Versions");
                if versions_dir.is_dir() && is_real_entry(&versions_dir) {
                    if let Ok(vers) = std::fs::read_dir(&versions_dir) {
                        for ver in vers.flatten() {
                            let vp = ver.path();
                            // 跳过 `Versions/Current` 符号链接,避免同一版本目录重复签名。
                            if !is_real_entry(&vp) || !vp.is_dir() {
                                continue;
                            }
                            sign_dylibs_recursive(&vp.join("Libraries"))?;
                            sign_helpers_dir(&vp.join("Helpers"))?;
                        }
                    }
                } else {
                    sign_dylibs_recursive(&fw)?;
                    sign_helpers_dir(&fw.join("Helpers"))?;
                }
                run_codesign_adhoc(&fw)?;
            }
        }
    }

    for sub in [
        contents.join("XPCServices"),
        contents.join("Library").join("LaunchServices"),
    ] {
        if sub.is_dir() && is_real_entry(&sub) {
            if let Ok(entries) = std::fs::read_dir(&sub) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if is_real_entry(&p) {
                        run_codesign_adhoc(&p)?;
                    }
                }
            }
        }
    }

    run_codesign_adhoc(app_dir)?;

    let verify = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app_dir)
        .output()?;
    if !verify.status.success() {
        return Err(Error::Other(format!(
            "codesign verify {} failed: {}",
            app_dir.display(),
            String::from_utf8_lossy(&verify.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cft_platform_is_known() {
        // 当前平台至少应解析成功(五个已知标记之一)。
        let p = cft_platform().expect("当前平台应被支持");
        assert!(["mac-arm64", "mac-x64", "win64", "win32", "linux64"].contains(&p));
    }

    #[test]
    fn chrome_exe_name_per_platform() {
        assert_eq!(chrome_exe_name("mac-arm64"), "Google Chrome for Testing");
        assert_eq!(chrome_exe_name("mac-x64"), "Google Chrome for Testing");
        assert_eq!(chrome_exe_name("win64"), "chrome.exe");
        assert_eq!(chrome_exe_name("win32"), "chrome.exe");
        assert_eq!(chrome_exe_name("linux64"), "chrome");
    }

    #[test]
    fn cache_root_under_home_or_override() {
        let r = cache_root();
        assert!(r.ends_with("drission") || std::env::var("DRISSION_CACHE").is_ok());
    }

    #[test]
    fn find_executable_locates_nested_file() {
        // 造一个嵌套目录里的目标文件,验证有界递归能找到。
        let base = std::env::temp_dir().join(format!(
            "drission_fetch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let nested = base.join("chrome-x").join("a.app").join("Contents");
        std::fs::create_dir_all(&nested).expect("建嵌套目录");
        let exe = nested.join("target-exe");
        std::fs::write(&exe, b"x").expect("写目标文件");

        assert_eq!(
            find_executable(&base, "target-exe").as_deref(),
            Some(exe.as_path())
        );
        assert!(find_executable(&base, "no-such-file").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_headless_bundle_sets_background_only_and_preserves_nested_signing() {
        let base = std::env::temp_dir().join(format!(
            "drission_macos_hl_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let src_root = base.join("src");
        let cache_dir = base.join("cache");

        // 非 .app 可执行文件必须原样返回且不创建无头缓存包。
        assert_eq!(
            prepare_macos_headless_bundle_in(Path::new("/usr/bin/false"), &cache_dir)
                .expect("non-bundle binary"),
            PathBuf::from("/usr/bin/false")
        );

        // 构造带嵌套 Framework/Versions/A/Helpers/Helper.app + Versions/Current 符号链接的模拟 Chromium 包。
        let app = src_root.join("Google Chrome for Testing.app");
        let macos_dir = app.join("Contents").join("MacOS");
        let fw_ver_a = app
            .join("Contents")
            .join("Frameworks")
            .join("Google Chrome for Testing Framework.framework")
            .join("Versions")
            .join("A");
        let helper_macos = fw_ver_a
            .join("Helpers")
            .join("Google Chrome for Testing Helper (Renderer).app")
            .join("Contents")
            .join("MacOS");
        std::fs::create_dir_all(&macos_dir).unwrap();
        std::fs::create_dir_all(&helper_macos).unwrap();

        let write_macho = |dst: &Path| {
            use std::os::unix::fs::PermissionsExt;
            let bytes = std::fs::read("/bin/echo").expect("read /bin/echo");
            std::fs::write(dst, bytes).expect("write test binary");
            std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))
                .expect("chmod +x");
        };
        let main_exe = macos_dir.join("Google Chrome for Testing");
        write_macho(&main_exe);
        let crashpad = fw_ver_a.join("Helpers").join("chrome_crashpad_handler");
        write_macho(&crashpad);
        let helper_exe = helper_macos.join("Google Chrome for Testing Helper (Renderer)");
        write_macho(&helper_exe);
        write_macho(&fw_ver_a.join("Google Chrome for Testing Framework"));

        let plist_xml = |exe_name: &str, bundle_id: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>{exe_name}</string>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
</dict>
</plist>
"#
            )
        };
        std::fs::write(
            app.join("Contents").join("Info.plist"),
            plist_xml("Google Chrome for Testing", "com.google.chrome.for.testing"),
        )
        .unwrap();
        std::fs::write(
            helper_macos.parent().unwrap().join("Info.plist"),
            plist_xml(
                "Google Chrome for Testing Helper (Renderer)",
                "com.google.chrome.for.testing.helper.renderer",
            ),
        )
        .unwrap();
        std::fs::create_dir_all(fw_ver_a.join("Resources")).unwrap();
        std::fs::write(
            fw_ver_a.join("Resources").join("Info.plist"),
            plist_xml(
                "Google Chrome for Testing Framework",
                "com.google.chrome.for.testing.framework",
            ),
        )
        .unwrap();

        let versions_dir = fw_ver_a.parent().unwrap();
        std::os::unix::fs::symlink("A", versions_dir.join("Current")).unwrap();

        let prepared_exe =
            prepare_macos_headless_bundle_in(&main_exe, &cache_dir).expect("prepare bundle");
        assert_ne!(
            prepared_exe, main_exe,
            "应切换到带 LSBackgroundOnly 的缓存副本"
        );
        assert!(prepared_exe.is_file());

        // 原包不得被污染(保持有头模式可用)。
        assert!(!plist_has_background_only_true(
            &app.join("Contents").join("Info.plist")
        ));

        let prepared_app = prepared_exe
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .expect("prepared .app root");
        assert!(plist_has_background_only_true(
            &prepared_app.join("Contents").join("Info.plist")
        ));

        let ui_element = std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :LSUIElement"])
            .arg(prepared_app.join("Contents/Info.plist"))
            .output()
            .unwrap();
        assert!(
            !ui_element.status.success(),
            "must not turn the browser into a UI agent"
        );
        let verify = std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(prepared_app)
            .output()
            .unwrap();
        assert!(
            verify.status.success(),
            "codesign verify failed: {}",
            String::from_utf8_lossy(&verify.stderr)
        );

        let run = std::process::Command::new(&prepared_exe)
            .arg("headless-ok")
            .output()
            .unwrap();
        assert!(run.status.success());
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "headless-ok");

        // 第二次调用应直接命中 stamp 缓存,返回同一路径。
        let prepared_again =
            prepare_macos_headless_bundle_in(&main_exe, &cache_dir).expect("reuse cached bundle");
        assert_eq!(prepared_again, prepared_exe);

        let _ = std::fs::remove_dir_all(&base);
    }
}
