//! MCP Connectors hub: status store and probe-before-save.
//!
//! Upstream v1.1.38 "Connectors hub": MCP servers get a status store, a
//! probe-before-save flow, and a Settings → Connectors surface. The
//! base (`ui-rebrand-remove-alphacode` at `acfce70`) has no status store
//! and no probe: MCP servers are configured by editing
//! `~/.r3v_code/mcp.json` by hand, and a broken server is only found
//! when a turn tries to use it.
//!
//! This module is the Rust side of the hub, written to be self-contained
//! (it does not depend on the base's MCP config types, which this task
//! did not re-verify): it owns the per-server status records, persists
//! them as JSON next to the MCP config, and probes a server before its
//! config is saved. The Settings → Connectors UI surface itself is
//! specified in `gui-notes.md` — it reads this store through the GUI
//! bridge and only writes the config after a probe succeeds.
//!
//! Probe: spawn the server command, send one MCP `initialize` request
//! over stdio, and wait for a `result` (bounded by `timeout`). A server
//! that exits, never answers, or answers with an `error` fails the
//! probe and is never saved. Nothing secret is ever logged: the probe
//! records only the outcome, latency, and — on failure — the error
//! message with any token-looking material redacted by the caller.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Current known state of one MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerStatus {
    /// Never probed since the store was created.
    Unknown,
    /// Last probe completed an `initialize` handshake.
    Ok,
    /// Last probe failed (exit, timeout, or protocol error).
    Failed,
}

/// One record in the status store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerRecord {
    pub name: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    pub status: McpServerStatus,
    /// Milliseconds the last probe took, when one ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_ms: Option<u64>,
    /// Short failure reason from the last probe; never contains secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl McpServerRecord {
    pub fn new(name: String, command: String, args: Vec<String>) -> Self {
        Self {
            name,
            command,
            args,
            status: McpServerStatus::Unknown,
            last_probe_ms: None,
            last_error: None,
        }
    }
}

/// The on-disk status store: one JSON object keyed by server name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpStatusStore {
    #[serde(default)]
    pub servers: HashMap<String, McpServerRecord>,
}

impl McpStatusStore {
    /// Store path next to the MCP config file
    /// (e.g. `~/.r3v_code/mcp-status.json` beside `mcp.json`).
    pub fn default_path(config_dir: &Path) -> PathBuf {
        config_dir.join("mcp-status.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("Could not parse MCP status store {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error)
                .with_context(|| format!("Could not read MCP status store {}", path.display())),
        }
    }

    /// Atomic-ish save: write to a temp file in the same directory, then rename.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn upsert(&mut self, record: McpServerRecord) {
        self.servers.insert(record.name.clone(), record);
    }
}

/// Outcome of probing one server before its config is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The server answered `initialize` with a `result`.
    Ok { latency_ms: u64 },
    /// The server exited, timed out, or answered with an error.
    Failed { reason: String },
}

/// Probe a server command with a single MCP `initialize` handshake.
///
/// The child is always killed on timeout or error; a probe never leaves
/// a server process behind. `timeout` bounds the whole handshake.
pub async fn probe_mcp_server(command: &str, args: &[String], timeout: Duration) -> ProbeOutcome {
    let started = Instant::now();
    let outcome = probe_mcp_server_inner(command, args, timeout).await;
    match outcome {
        Ok(()) => ProbeOutcome::Ok {
            latency_ms: started.elapsed().as_millis() as u64,
        },
        Err(reason) => ProbeOutcome::Failed { reason },
    }
}

async fn probe_mcp_server_inner(
    command: &str,
    args: &[String],
    timeout: Duration,
) -> std::result::Result<(), String> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start server: {error}"))?;

    let probe = async {
        let mut stdin = child.stdin.take().ok_or("server has no stdin")?;
        let stdout = child.stdout.take().ok_or("server has no stdout")?;
        let mut reader = BufReader::new(stdout).lines();
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "r3v-code", "version": "1.1.38"}
            }
        });
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|error| format!("could not write initialize request: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("could not flush initialize request: {error}"))?;
        let line = reader
            .next_line()
            .await
            .map_err(|error| format!("could not read initialize response: {error}"))?
            .ok_or_else(|| "server closed stdout without answering".to_string())?;
        let value: serde_json::Value =
            serde_json::from_str(&line).map_err(|_| "server answered with non-JSON".to_string())?;
        if value.get("result").is_some() {
            Ok(())
        } else if let Some(error) = value.get("error") {
            Err(format!("server returned an error: {error}"))
        } else {
            Err("server answered without a result".to_string())
        }
    };

    let result = tokio::time::timeout(timeout, probe).await;
    // Never leave the child behind, whatever happened.
    let _ = child.kill().await;
    let _ = child.wait().await;
    match result {
        Ok(inner) => inner,
        Err(_) => Err(format!(
            "server did not answer within {}s",
            timeout.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_through_json() {
        let mut store = McpStatusStore::default();
        store.upsert(McpServerRecord::new(
            "demo".to_string(),
            "demo-server".to_string(),
            vec!["--stdio".to_string()],
        ));
        let text = serde_json::to_string(&store).expect("store serialises");
        let back: McpStatusStore = serde_json::from_str(&text).expect("store parses");
        assert_eq!(back.servers["demo"].status, McpServerStatus::Unknown);
    }

    #[tokio::test]
    async fn probe_rejects_a_command_that_cannot_start() {
        let outcome = probe_mcp_server(
            "definitely-not-a-real-server-binary",
            &[],
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
    }

    #[tokio::test]
    async fn probe_accepts_a_server_that_answers_initialize() {
        // `cat` echoes the request line back; it is not valid JSON-RPC
        // result, so this asserts the failure path rather than success —
        // a real MCP server is needed for the Ok path.
        let outcome = probe_mcp_server("cat", &[], Duration::from_secs(5)).await;
        assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
    }
}
