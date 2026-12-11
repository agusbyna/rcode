//! Provider client (OpenAI-compatible), conversation state, tool loop.

use crate::mcp::{self, Server, ToolSpec};
use crate::sse::{self, StreamAcc};
use crate::tools;
use serde_json::{Value, json};
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::time::Duration;

pub trait Ui {
    fn token(&mut self, text: &str);
    fn tool_start(&mut self, name: &str, args: &str);
    fn tool_done(&mut self, name: &str, output: &str);
    /// Blocking confirmation for mutating tools.
    fn ask(&mut self, question: &str) -> bool;
    /// Token usage from one provider request, when the provider reports it.
    fn usage(&mut self, prompt: u64, completion: u64) {
        let _ = (prompt, completion);
    }
}

pub struct Headless {
    pub approve: bool,
}

impl Ui for Headless {
    fn token(&mut self, text: &str) {
        print!("{text}");
        let _ = std::io::stdout().flush();
    }
    fn tool_start(&mut self, name: &str, args: &str) {
        eprintln!("\n[tool] {name} {args}");
    }
    fn tool_done(&mut self, name: &str, output: &str) {
        let first = output.lines().next().unwrap_or("");
        eprintln!("\n[tool done] {name}: {first}");
    }
    fn ask(&mut self, question: &str) -> bool {
        eprintln!("\n[confirm] {question} -> {}", if self.approve { "yes" } else { "no" });
        self.approve
    }
}

#[derive(Clone)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone)]
pub enum Msg {
    User(String),
    Assistant { content: String, calls: Vec<Call> },
    Tool { id: String, content: String },
}

impl Msg {
    fn json(&self) -> Value {
        match self {
            Msg::User(text) => json!({"role":"user","content":text}),
            Msg::Assistant { content, calls } => {
                let calls: Vec<Value> = calls
                    .iter()
                    .map(|c| {
                        json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments}})
                    })
                    .collect();
                if calls.is_empty() {
                    json!({"role":"assistant","content":content})
                } else {
                    json!({"role":"assistant","content":content,"tool_calls":calls})
                }
            }
            Msg::Tool { id, content } => {
                json!({"role":"tool","tool_call_id":id,"content":content})
            }
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub max_turns: usize,
}

pub struct Chat {
    cfg: Config,
    root: PathBuf,
    history: Vec<Msg>,
    client: reqwest::blocking::Client,
    mcp: Vec<Server>,
    mcp_tools: Vec<ToolSpec>,
    notes: Vec<String>,
}

impl Chat {
    pub fn new(cfg: Config, root: PathBuf) -> Self {
        let system = format!(
            "You are rcode, a terminal coding agent working in {}. Use the tools to inspect and change files. \
             Prefer read/edit over rewriting whole files. Run commands to verify changes. Keep replies short.",
            root.display()
        );
        let (mcp, mcp_tools, notes) = mcp::start_all(&root);
        // Long streamed replies outlive reqwest's 30s default; only cap connecting.
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(None::<Duration>)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self {
            cfg,
            root,
            history: vec![Msg::User(system)],
            client,
            mcp,
            mcp_tools,
            notes,
        }
    }

    /// Startup diagnostics (MCP servers, config errors); show them once.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Drop the conversation, keeping the system prompt.
    pub fn clear(&mut self) {
        self.history.truncate(1);
    }

    fn tool_specs(&self) -> Value {
        let mut specs = tools::specs().as_array().cloned().unwrap_or_default();
        for tool in &self.mcp_tools {
            specs.push(json!({
                "type": "function",
                "function": {
                    "name": tool.exposed,
                    "description": tool.description,
                    "parameters": tool.schema
                }
            }));
        }
        Value::Array(specs)
    }

    fn exec_tool(&mut self, name: &str, args: &Value, ui: &mut dyn Ui) -> String {
        let Some(index) = self.mcp_tools.iter().position(|t| t.exposed == name) else {
            return tools::exec(name, args, &self.root, ui);
        };
        let spec = self.mcp_tools[index].clone();
        ui.tool_start(name, &args.to_string());
        if !ui.ask(&format!("allow MCP tool {name}?")) {
            let denied = format!("tool '{name}' denied by user");
            ui.tool_done(name, &denied);
            return denied;
        }
        let result = match self.mcp[spec.server].call(&spec.real, args.clone()) {
            Ok(text) => text,
            Err(e) => format!("error: {e}"),
        };
        let result = tools::clip(result);
        ui.tool_done(name, &result);
        result
    }

    pub fn send(&mut self, input: &str, ui: &mut dyn Ui) -> anyhow::Result<()> {
        self.history.push(Msg::User(input.to_string()));
        for _ in 0..self.cfg.max_turns {
            let (content, calls, usage) = self.turn(ui)?;
            if let Some(usage) = usage {
                ui.usage(usage.prompt, usage.completion);
            }
            self.history.push(Msg::Assistant {
                content: content.clone(),
                calls: calls.clone(),
            });
            if calls.is_empty() {
                if content.trim().is_empty() {
                    anyhow::bail!("model returned an empty reply");
                }
                return Ok(());
            }
            for call in &calls {
                let args: Value = serde_json::from_str(&call.arguments)
                    .unwrap_or_else(|e| json!({"_parse_error": e.to_string()}));
                let result = if args.get("_parse_error").is_some() {
                    format!("error: invalid tool arguments: {}", call.arguments)
                } else {
                    self.exec_tool(&call.name, &args, ui)
                };
                self.history.push(Msg::Tool {
                    id: call.id.clone(),
                    content: result,
                });
            }
        }
        anyhow::bail!("stopped after {} turns without a final answer", self.cfg.max_turns)
    }

    fn turn(
        &mut self,
        ui: &mut dyn Ui,
    ) -> anyhow::Result<(String, Vec<Call>, Option<sse::Usage>)> {
        let messages: Vec<Value> = self.history.iter().map(Msg::json).collect();
        let body = json!({
            "model": self.cfg.model,
            "messages": messages,
            "tools": self.tool_specs(),
            "stream": true,
            "stream_options": {"include_usage": true}
        });
        let url = format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
        let mut req = self.client.post(&url).json(&body);
        if !self.cfg.api_key.is_empty() {
            req = req.bearer_auth(&self.cfg.api_key);
        }
        let resp = req.send()?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            anyhow::bail!("provider {status}: {}", text.trim());
        }

        let mut acc = StreamAcc::default();
        let mut stream_error = None;
        sse::read_events(BufReader::new(resp), |data| {
            if data.trim() == "[DONE]" {
                return false;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                return true;
            };
            if let Some(err) = chunk.get("error") {
                stream_error = Some(err.to_string());
                return false;
            }
            let text = chunk
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .and_then(|c| c.get("delta"))
                .and_then(|d| d.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !text.is_empty() {
                ui.token(text);
            }
            sse::ingest(&mut acc, &chunk);
            true
        })?;
        if let Some(err) = stream_error {
            anyhow::bail!("stream error: {err}");
        }

        let usage = acc.usage;
        let calls = acc
            .calls
            .into_iter()
            .map(|(_, c)| Call {
                id: c.id,
                name: c.name,
                arguments: c.args,
            })
            .collect();
        Ok((acc.content, calls, usage))
    }
}
