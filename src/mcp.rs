//! Minimal MCP stdio client: initialize, tools/list, tools/call.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ToolSpec {
    pub server: usize,
    pub exposed: String,
    pub real: String,
    pub description: String,
    pub schema: Value,
}

pub struct Server {
    pub name: String,
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    timeout: Duration,
}

impl Server {
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Server {
    fn start(name: &str, spec: &Value) -> anyhow::Result<(Self, Vec<ToolSpec>)> {
        let command = spec
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing \"command\""))?;
        let mut cmd = Command::new(command);
        if let Some(args) = spec.get("args").and_then(Value::as_array) {
            cmd.args(args.iter().filter_map(Value::as_str));
        }
        if let Some(env) = spec.get("env").and_then(Value::as_object) {
            for (k, v) in env {
                if let Some(v) = v.as_str() {
                    cmd.env(k, v);
                }
            }
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("spawn {command}: {e}"))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(std::mem::take(&mut line)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let timeout_secs = spec
            .get("timeout")
            .and_then(Value::as_u64)
            .or_else(|| std::env::var("MCP_TIMEOUT").ok().and_then(|v| v.parse().ok()))
            .unwrap_or(60)
            .clamp(1, 600);
        let mut server = Server {
            name: sanitize(name),
            child,
            stdin,
            lines,
            next_id: 0,
            timeout: Duration::from_secs(timeout_secs),
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "rcode", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        server.notify("notifications/initialized", json!({}))?;
        let tools = server.list_tools()?;
        Ok((server, tools))
    }

    fn write_line(&mut self, value: &Value) -> anyhow::Result<()> {
        writeln!(self.stdin, "{value}")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write_line(&json!({"jsonrpc":"2.0","method":method,"params":params}))
    }

    fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write_line(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.kill();
                anyhow::bail!("timeout after {}s during {method}", self.timeout.as_secs());
            }
            let line = match self.lines.recv_timeout(remaining) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    self.kill();
                    anyhow::bail!("timeout after {}s during {method}", self.timeout.as_secs());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("server exited during {method}")
                }
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                anyhow::bail!("{err}");
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn list_tools(&mut self) -> anyhow::Result<Vec<ToolSpec>> {
        let mut specs = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("tools/list", params)?;
            for tool in result.get("tools").and_then(Value::as_array).into_iter().flatten() {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let exposed = format!("{}__{}", self.name, sanitize(name));
                specs.push(ToolSpec {
                    server: 0,
                    exposed: truncate(exposed, 64),
                    real: name.to_string(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP tool")
                        .to_string(),
                    schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type":"object","properties":{}})),
                });
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(specs)
    }

    pub fn call(&mut self, tool: &str, arguments: Value) -> anyhow::Result<String> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .map(|p| match p.get("text").and_then(Value::as_str) {
                        Some(t) => t.to_string(),
                        None => p.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| result.to_string());
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            Ok(format!("error: {text}"))
        } else {
            Ok(text)
        }
    }
}

/// Reads `.mcp.json` (`{"mcpServers": {...}}`) and starts every server.
pub fn start_all(root: &Path) -> (Vec<Server>, Vec<ToolSpec>, Vec<String>) {
    let mut servers = Vec::new();
    let mut specs = Vec::new();
    let mut notes = Vec::new();
    let path = root.join(".mcp.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (servers, specs, notes);
    };
    let config: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            notes.push(format!(".mcp.json: {e}"));
            return (servers, specs, notes);
        }
    };
    let Some(map) = config.get("mcpServers").and_then(Value::as_object) else {
        notes.push(".mcp.json: missing \"mcpServers\"".into());
        return (servers, specs, notes);
    };
    for (name, spec) in map {
        match Server::start(name, spec) {
            Ok((server, mut tools)) => {
                notes.push(format!("mcp {}: {} tool(s)", server.name, tools.len()));
                let index = servers.len();
                for tool in &mut tools {
                    tool.server = index;
                }
                specs.extend(tools);
                servers.push(server);
            }
            Err(e) => notes.push(format!("mcp {name}: {e}")),
        }
    }
    (servers, specs, notes)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect()
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        s.truncate(max);
    }
    s
}
