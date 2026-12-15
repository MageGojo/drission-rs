//! Offline stdio discovery must not require a working browser or a writable profile.
#![cfg(feature = "cdp")]

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn gemini_setup_supports_discovery_before_browser_start() {
    tokio::time::timeout(Duration::from_secs(15), discover())
        .await
        .expect("MCP handshake or shutdown timed out");
}

async fn discover() {
    let bin = env!("CARGO_BIN_EXE_drs");
    let dir = std::env::temp_dir().join(format!("drs-gemini-{}", rand::random::<u64>()));
    let out = Command::new(bin)
        .args(["--json", "setup", "--target", "gemini-cli", "--dir"])
        .arg(&dir)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    let file = std::fs::read(dir.join(".gemini/settings.json")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let config: Value = serde_json::from_slice(&file).unwrap();
    let server = &config["mcpServers"]["drs"];
    let args: Vec<String> = serde_json::from_value(server["args"].clone()).unwrap();
    let mut child = Command::new(server["command"].as_str().unwrap())
        .args(args)
        .env(
            "DRS_MCP_TOOLS",
            server["env"]["DRS_MCP_TOOLS"].as_str().unwrap(),
        )
        // A regular file cannot contain a daemon state or a profile.
        .env("DRS_CLI_DIR", bin)
        .env("DRISSION_CACHE", bin)
        .env("CHROME_BIN", bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for req in [
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
            "protocolVersion":"2025-06-18", "capabilities":{},
            "clientInfo":{"name":"fixture","version":"1"}
        }}),
        json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0", "id":2, "method":"ping"}),
        json!({"jsonrpc":"2.0", "id":3, "method":"tools/list"}),
    ] {
        input
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        if let Some(id) = req.get("id") {
            let line = lines.next_line().await.unwrap().expect("MCP response");
            let msg: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(msg["id"], *id);
            assert!(msg["result"].is_object(), "{line}");
            if id == 3 {
                let tools = msg["result"]["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 14);
                assert!(tools.iter().any(|tool| tool["name"] == "browser_snapshot"));
                assert!(
                    tools
                        .iter()
                        .all(|tool| tool["inputSchema"]["type"] == "object")
                );
            }
        }
    }
    drop(input);
    assert!(child.wait().await.unwrap().success());
}
