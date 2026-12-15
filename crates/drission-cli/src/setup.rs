//! Merge local stdio MCP entries into the selected client configuration.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde_json::{Map, Value, json};

use crate::protocol::{BackendKind, JsonResponse, McpToolset};

/// Which editor/client to configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum SetupTarget {
    /// Configure both Cursor and Codex.
    Both,
    /// Configure Cursor only.
    Cursor,
    /// Configure Codex only.
    Codex,
    /// Gemini CLI (.gemini/settings.json).
    #[value(alias = "gemini-cli")]
    Gemini,
    /// Claude Code (project .mcp.json or user .claude.json).
    #[value(alias = "claude-code")]
    Claude,
    /// Qwen Code (.qwen/settings.json).
    #[value(alias = "qwen-code")]
    Qwen,
    /// Antigravity CLI (.agents/mcp_config.json in a workspace).
    #[value(alias = "agy")]
    Antigravity,
    /// GitHub Copilot CLI and the native Copilot harness in VS Code.
    #[value(alias = "github-copilot")]
    Copilot,
    /// VS Code editor-managed servers (.vscode/mcp.json).
    #[value(alias = "vs-code")]
    Vscode,
}

/// Where to write the MCP config. Codex retains its global location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum SetupScope {
    /// Project-local settings (default).
    Project,
    /// User-level settings.
    Global,
}

pub struct SetupOptions {
    pub target: SetupTarget,
    pub scope: SetupScope,
    pub dir: Option<PathBuf>,
    pub backend: BackendKind,
    pub headless: bool,
    pub name: String,
    pub tools: McpToolset,
    pub dry_run: bool,
}

fn tools_env_value(tools: McpToolset) -> &'static str {
    match tools {
        McpToolset::Core => "core",
        McpToolset::Browser => "browser",
        McpToolset::Identity => "identity",
        McpToolset::All => "all",
    }
}

/// Resolve the absolute path to the running `drs` binary so the generated MCP
/// config does not depend on the editor inheriting the user's `PATH`.
fn drs_exe() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "drs".to_string())
}

fn server_args(backend: BackendKind, headless: bool) -> Vec<String> {
    let mut args = vec![
        "mcp".to_string(),
        "--backend".to_string(),
        backend.to_string(),
    ];
    if headless {
        args.push("--headless".to_string());
    }
    args
}

fn home_dir() -> Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .context("cannot locate home directory")
}

fn json_config_path(client: SetupTarget, opts: &SetupOptions) -> Result<PathBuf> {
    use SetupTarget::*;
    let global = opts.scope == SetupScope::Global;
    let base = if global {
        home_dir()?
    } else if let Some(dir) = &opts.dir {
        dir.clone()
    } else {
        std::env::current_dir().context("resolve current directory")?
    };
    let relative = match client {
        Cursor => ".cursor/mcp.json",
        Gemini => ".gemini/settings.json",
        Qwen => ".qwen/settings.json",
        Claude if global => ".claude.json",
        Copilot if global => {
            let dir = std::env::var_os("COPILOT_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| base.join(".copilot"));
            return Ok(dir.join("mcp-config.json"));
        }
        Claude | Copilot => ".mcp.json",
        Antigravity if global => ".gemini/config/mcp_config.json",
        Antigravity => ".agents/mcp_config.json",
        Vscode if global => {
            let dirs =
                directories::BaseDirs::new().context("cannot locate user config directory")?;
            return Ok(dirs.config_dir().join("Code/User/mcp.json"));
        }
        Vscode => ".vscode/mcp.json",
        Both | Codex => anyhow::bail!("expected a single JSON client"),
    };
    Ok(base.join(relative))
}

fn codex_config_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".codex").join("config.toml"))
}

fn object_entry<'a>(
    obj: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Map<String, Value>> {
    obj.entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("expected an object at {key}"))
}

/// Only replace the fields managed by drs. In particular, keep user restrictions
/// such as includeTools/excludeTools and never enable automatic approval.
fn merge_stdio(
    root: &mut Value,
    client: SetupTarget,
    opts: &SetupOptions,
    exe: &str,
    args: &[String],
) -> Result<bool> {
    let key = if client == SetupTarget::Vscode {
        "servers"
    } else {
        "mcpServers"
    };
    let servers = object_entry(root.as_object_mut().context("expected a JSON object")?, key)?;
    let existed = servers.contains_key(&opts.name);
    let entry = object_entry(servers, &opts.name)?;
    ensure!(
        !["url", "httpUrl", "serverUrl"]
            .iter()
            .any(|k| entry.contains_key(*k))
            && entry
                .get("type")
                .is_none_or(|v| v == "stdio" || v == "local"),
        "not a stdio server: {}; choose another --name",
        opts.name
    );
    if matches!(
        client,
        SetupTarget::Claude | SetupTarget::Copilot | SetupTarget::Vscode
    ) {
        entry.insert("type".into(), json!("stdio"));
    }
    if client == SetupTarget::Copilot {
        entry.entry("tools").or_insert_with(|| json!(["*"]));
    }
    entry.insert("command".into(), json!(exe));
    entry.insert("args".into(), json!(args));
    object_entry(entry, "env")?.insert("DRS_MCP_TOOLS".into(), json!(tools_env_value(opts.tools)));
    Ok(existed)
}

async fn configure_json(
    client: SetupTarget,
    opts: &SetupOptions,
    exe: &str,
    args: &[String],
) -> Result<Value> {
    let path = json_config_path(client, opts)?;
    let mut root: Value = if path.exists() {
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("read {}", path.display()))?;
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text)
                .with_context(|| format!("parse existing {}", path.display()))?
        }
    } else {
        json!({})
    };

    let existed = merge_stdio(&mut root, client, opts, exe, args)
        .with_context(|| format!("merge MCP config in {}", path.display()))?;

    if !opts.dry_run {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let pretty = serde_json::to_string_pretty(&root)? + "\n";
        tokio::fs::write(&path, pretty)
            .await
            .with_context(|| format!("write {}", path.display()))?;
    }

    Ok(json!({
        "client": client.to_possible_value().expect("named client").get_name(),
        "path": path.display().to_string(),
        "action": if existed { "updated" } else { "created" },
        "scope": match opts.scope { SetupScope::Global => "global", SetupScope::Project => "project" },
        "written": !opts.dry_run,
    }))
}

/// Insert or update the `[mcp_servers.<name>]` table in Codex `config.toml`.
async fn configure_codex(opts: &SetupOptions, exe: &str, args: &[String]) -> Result<Value> {
    let path = codex_config_path()?;
    let text = if path.exists() {
        tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };

    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parse existing {}", path.display()))?;

    let existed = doc
        .get("mcp_servers")
        .and_then(|s| s.get(&opts.name))
        .is_some();

    // Ensure a `[mcp_servers]` parent table that is *implicit* (only the
    // `[mcp_servers.<name>]` child headers are printed, matching Codex style).
    let servers = doc["mcp_servers"].or_insert(toml_edit::table());
    if let Some(table) = servers.as_table_mut() {
        table.set_implicit(true);
    }

    let mut arr = toml_edit::Array::new();
    for a in args {
        arr.push(a.as_str());
    }
    let mut entry = toml_edit::Table::new();
    entry["command"] = toml_edit::value(exe);
    entry["args"] = toml_edit::value(arr);
    entry["startup_timeout_sec"] = toml_edit::value(120);
    let mut env = toml_edit::Table::new();
    env["DRS_MCP_TOOLS"] = toml_edit::value(tools_env_value(opts.tools));
    entry["env"] = toml_edit::Item::Table(env);
    doc["mcp_servers"][&opts.name] = toml_edit::Item::Table(entry);

    if !opts.dry_run {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&path, doc.to_string())
            .await
            .with_context(|| format!("write {}", path.display()))?;
    }

    Ok(json!({
        "client": "codex",
        "path": path.display().to_string(),
        "action": if existed { "updated" } else { "created" },
        "written": !opts.dry_run,
    }))
}

pub async fn run_setup(opts: SetupOptions) -> Result<JsonResponse> {
    let exe = drs_exe();
    ensure!(!opts.name.trim().is_empty(), "empty server name");
    let mut args = server_args(opts.backend, opts.headless);
    // Legacy targets keep their startup semantics. New clients can probe MCP
    // capabilities without waiting for a browser download or starting a daemon.
    if !matches!(
        opts.target,
        SetupTarget::Both | SetupTarget::Codex | SetupTarget::Cursor
    ) {
        args.push("--lazy".to_string());
    }
    let mut results = Vec::new();

    match opts.target {
        SetupTarget::Both => {
            results.push(configure_json(SetupTarget::Cursor, &opts, &exe, &args).await?);
            results.push(configure_codex(&opts, &exe, &args).await?);
        }
        SetupTarget::Codex => results.push(configure_codex(&opts, &exe, &args).await?),
        client => results.push(configure_json(client, &opts, &exe, &args).await?),
    }

    let mut steps = vec!["Reload the selected MCP client and check its tool list.".to_string()];
    if opts.target == SetupTarget::Gemini {
        steps.push("Run gemini mcp list in the project; use /mcp in a trusted workspace.".into());
    }
    let mut response = json!({
        "serverName": opts.name,
        "command": exe,
        "args": args,
        "tools": tools_env_value(opts.tools),
        "dryRun": opts.dry_run,
        "configured": results,
        "nextSteps": steps,
    });
    if matches!(opts.target, SetupTarget::Both | SetupTarget::Cursor) {
        response["cursorServerId"] = json!(format!("user-{}", opts.name));
    }
    Ok(JsonResponse::ok(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(target: SetupTarget, dir: PathBuf) -> SetupOptions {
        SetupOptions {
            target,
            scope: SetupScope::Project,
            dir: Some(dir),
            backend: BackendKind::Cdp,
            headless: true,
            name: "drs".into(),
            tools: McpToolset::Core,
            dry_run: false,
        }
    }

    #[tokio::test]
    async fn project_targets_preserve_settings_and_are_idempotent() {
        use SetupTarget::*;
        let dir = std::env::temp_dir().join(format!("drs-mcp-{}", rand::random::<u64>()));
        for (client, key, rel) in [
            (Gemini, "gemini", ".gemini/settings.json"),
            (Qwen, "qwen", ".qwen/settings.json"),
            (Claude, "claude", ".mcp.json"),
            (Copilot, "copilot", ".mcp.json"),
            (Antigravity, "antigravity", ".agents/mcp_config.json"),
            (Vscode, "vscode", ".vscode/mcp.json"),
        ] {
            let base = dir.join(key);
            let file = base.join(rel);
            let mut opts = project(client, base.clone());
            opts.dry_run = true;
            let preview = run_setup(opts).await.unwrap().data.unwrap();
            assert_eq!(preview["configured"][0]["client"], key);
            assert_eq!(preview["configured"][0]["written"], false);
            assert_eq!(preview["configured"][0]["path"], file.display().to_string());
            assert!(preview.get("cursorServerId").is_none());
            assert!(!base.exists());

            let field = if client == Vscode {
                "servers"
            } else {
                "mcpServers"
            };
            let mut doc = json!({"theme":"keep"});
            doc[field] = json!({
                "other":{"command":"keep"},
                "custom":{"env":{"EXTRA":"keep"},"excludeTools":["browser_click"],"timeout":5000}
            });
            tokio::fs::create_dir_all(file.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&file, doc.to_string()).await.unwrap();
            let mut before = None;
            for _ in 0..2 {
                let mut opts = project(client, base.clone());
                opts.name = "custom".to_owned();
                opts.tools = McpToolset::Browser;
                opts.headless = false;
                let data = run_setup(opts).await.unwrap().data.unwrap();
                assert_eq!(data["configured"][0]["action"], "updated");
                let bytes = tokio::fs::read(&file).await.unwrap();
                let after: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(after["theme"], "keep");
                assert_eq!(after[field]["other"], doc[field]["other"]);
                let entry = &after[field]["custom"];
                assert_eq!(entry["command"], drs_exe());
                assert_eq!(entry["args"], json!(["mcp", "--backend", "cdp", "--lazy"]));
                assert_eq!(
                    entry["env"],
                    json!({"EXTRA":"keep","DRS_MCP_TOOLS":"browser"})
                );
                assert_eq!(entry["excludeTools"], json!(["browser_click"]));
                assert_eq!(entry["timeout"], 5000);
                assert!(entry.get("trust").is_none());
                if matches!(client, Claude | Copilot | Vscode) {
                    assert_eq!(entry["type"], "stdio");
                }
                if client == Copilot {
                    assert_eq!(entry["tools"], json!(["*"]));
                }
                if let Some(prev) = before.replace(bytes.clone()) {
                    assert_eq!(prev, bytes);
                }
            }
        }
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn gemini_refuses_invalid_settings_or_remote_collision_without_writing() {
        let dir = std::env::temp_dir().join(format!("drs-bad-mcp-{}", rand::random::<u64>()));
        let file = dir.join(".gemini/settings.json");
        tokio::fs::create_dir_all(file.parent().unwrap())
            .await
            .unwrap();
        for bad in [
            "{",
            "[]",
            r#"{"mcpServers":[]}"#,
            r#"{"mcpServers":{"drs":{"env":false}}}"#,
            r#"{"mcpServers":{"drs":{"httpUrl":"remote"}}}"#,
        ] {
            tokio::fs::write(&file, bad).await.unwrap();
            assert!(
                run_setup(project(SetupTarget::Gemini, dir.clone()))
                    .await
                    .is_err()
            );
            assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), bad);
        }
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn global_paths_ignore_project_dir() {
        use SetupTarget::*;
        for (client, rel) in [
            (Gemini, ".gemini/settings.json"),
            (Qwen, ".qwen/settings.json"),
            (Claude, ".claude.json"),
            (Antigravity, ".gemini/config/mcp_config.json"),
            (Cursor, ".cursor/mcp.json"),
        ] {
            let mut opts = project(client, PathBuf::from("unused"));
            opts.scope = SetupScope::Global;
            assert_eq!(
                json_config_path(client, &opts).unwrap(),
                home_dir().unwrap().join(rel)
            );
        }
    }

    #[tokio::test]
    async fn cursor_config_merges_without_clobbering() {
        let dir = std::env::temp_dir().join(format!("drs-setup-cursor-{}", std::process::id()));
        let cfg = dir.join(".cursor").join("mcp.json");
        tokio::fs::create_dir_all(cfg.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&cfg, r#"{"mcpServers":{"other":{"command":"x"}}}"#)
            .await
            .unwrap();

        let data = run_setup(project(SetupTarget::Cursor, dir.clone()))
            .await
            .unwrap()
            .data
            .unwrap();
        assert_eq!(data["cursorServerId"], "user-drs");
        assert_eq!(
            data["args"],
            json!(["mcp", "--backend", "cdp", "--headless"])
        );

        let text = tokio::fs::read_to_string(&cfg).await.unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["mcpServers"]["other"]["command"], "x");
        assert_eq!(value["mcpServers"]["drs"]["command"], drs_exe());
        assert_eq!(value["mcpServers"]["drs"]["args"][0], "mcp");
        assert_eq!(value["mcpServers"]["drs"]["env"]["DRS_MCP_TOOLS"], "core");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn codex_toml_renders_header_table_and_preserves_others() {
        let mut doc: toml_edit::DocumentMut =
            "model = \"gpt-5\"\n\n[mcp_servers.node_repl]\ncommand = \"x\"\n\n[mcp_servers.node_repl.env]\nFOO = \"bar\"\n"
                .parse()
                .unwrap();

        let servers = doc["mcp_servers"].or_insert(toml_edit::table());
        if let Some(table) = servers.as_table_mut() {
            table.set_implicit(true);
        }
        let mut arr = toml_edit::Array::new();
        for a in server_args(BackendKind::Cdp, true) {
            arr.push(a.as_str());
        }
        let mut entry = toml_edit::Table::new();
        entry["command"] = toml_edit::value("/abs/drs");
        entry["args"] = toml_edit::value(arr);
        entry["startup_timeout_sec"] = toml_edit::value(120);
        doc["mcp_servers"]["drs"] = toml_edit::Item::Table(entry);

        let out = doc.to_string();
        assert!(out.contains("[mcp_servers.drs]"), "got:\n{out}");
        assert!(out.contains("[mcp_servers.node_repl]"));
        assert!(out.contains("FOO = \"bar\""));
        assert!(out.contains("model = \"gpt-5\""));
        // must still be valid TOML after edit
        let _: toml_edit::DocumentMut = out.parse().unwrap();
    }
}
