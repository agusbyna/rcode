//! Provider client (OpenAI-compatible), conversation state, tool loop.

use crate::mcp::{self, Server, ToolSpec};
use crate::session::Session;
use crate::skills::{self, Skill};
use crate::sse::{self, StreamAcc};
use crate::tools;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Answer to an approval prompt. `AlwaysAllow` also flips the session's
/// auto-approve mode on, so later mutating tools stop asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    AlwaysAllow,
    Deny,
}

pub trait Ui {
    fn token(&mut self, text: &str);
    fn tool_start(&mut self, name: &str, args: &str);
    fn tool_done(&mut self, name: &str, output: &str);
    /// Blocking confirmation for mutating tools.
    fn ask(&mut self, question: &str) -> Decision;
    /// Token usage from one provider request, when the provider reports it.
    fn usage(&mut self, prompt: u64, completion: u64) {
        let _ = (prompt, completion);
    }
    /// Informational output from a local command.
    fn info(&mut self, text: &str) {
        let _ = text;
    }
    /// The active model changed.
    fn model(&mut self, name: &str) {
        let _ = name;
    }
    /// The approval mode changed.
    fn auto_approve(&mut self, on: bool) {
        let _ = on;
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
    fn ask(&mut self, question: &str) -> Decision {
        eprintln!("\n[confirm] {question} -> {}", if self.approve { "yes" } else { "no" });
        if self.approve { Decision::Allow } else { Decision::Deny }
    }
    fn info(&mut self, text: &str) {
        eprintln!("\n[info] {text}");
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
    /// Models to switch to, in order, when the active model hits a
    /// rate/quota limit, a provider 5xx, or a context-length error.
    pub fallback_models: Vec<String>,
    pub base_url: String,
    pub api_key: String,
    pub max_turns: usize,
    /// Context window of the model in tokens; 0 disables auto-compact.
    pub context_tokens: u64,
    /// In-place retries for transient overload errors before falling back
    /// to the next model (idea adopted from pi-bansos' 429 triage).
    pub transient_retries: usize,
}

/// Parse a comma-separated fallback list, dropping blanks and duplicates.
pub fn parse_fallback_models(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in raw.split(',') {
        let name = name.trim();
        if !name.is_empty() && !out.iter().any(|m| m == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Whether a provider failure is worth retrying on the next fallback model:
/// rate/quota limits, payment walls, transient 5xx, and context-length
/// errors (a fallback may have a larger window).
fn retryable_status(status: u16, body: &str) -> bool {
    if matches!(status, 402 | 404 | 408 | 425 | 429 | 500 | 502 | 503 | 504) {
        return true;
    }
    status == 400 && retryable_message(body)
}

/// Transient overload: worth retrying the same model after a short backoff
/// instead of immediately burning a fallback switch.
fn transient_message(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "overloaded",
        "temporarily unavailable",
        "try again",
        "service unavailable",
        "capacity",
        "server busy",
        "too many concurrent",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn transient_status(status: u16, body: &str) -> bool {
    matches!(status, 429 | 502 | 503 | 504) && transient_message(body)
}

fn retryable_message(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "rate limit",
        "rate_limit",
        "quota",
        "overloaded",
        "context length",
        "context_length",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "unknown model",
        "model not found",
        "no such model",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// A provider failure, tagged with whether a fallback model may succeed.
enum ProviderError {
    /// Transient overload: retry the same model after backoff.
    Transient(String),
    /// Limit/provider failure: switch to the next fallback model.
    Retryable(String),
    Fatal(anyhow::Error),
}

impl ProviderError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            ProviderError::Transient(message) | ProviderError::Retryable(message) => {
                anyhow::anyhow!(message)
            }
            ProviderError::Fatal(error) => error,
        }
    }
}

impl From<anyhow::Error> for ProviderError {
    fn from(error: anyhow::Error) -> Self {
        ProviderError::Fatal(error)
    }
}

#[derive(Clone, Copy, Default)]
pub struct Totals {
    pub prompt: u64,
    pub completion: u64,
    pub requests: u64,
}

pub struct Chat {
    cfg: Config,
    root: PathBuf,
    history: Vec<Msg>,
    client: reqwest::blocking::Client,
    mcp: Vec<Server>,
    mcp_tools: Vec<ToolSpec>,
    notes: Vec<String>,
    model: String,
    default_model: String,
    /// Fallback models not yet tried in this session, in order.
    fallbacks: Vec<String>,
    usage: Totals,
    /// Prompt tokens of the most recent request; drives auto-compact.
    last_prompt: u64,
    auto_approve: bool,
    instructions: Vec<String>,
    skills: Vec<Skill>,
    session: Option<Session>,
}

impl Chat {
    pub fn new(cfg: Config, root: PathBuf) -> Self {
        let (instructions, instruction_names) = load_instructions(&root);
        let mut system = format!(
            "You are rcode, a terminal coding agent working in {}. Use the tools to inspect and change files. \
             Prefer read/edit over rewriting whole files. Run commands to verify changes. Keep replies short.",
            root.display()
        );
        for (name, text) in &instructions {
            system.push_str(&format!("\n\n# {name}\n{text}"));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let skills = skills::discover(&root, home.as_deref());
        system.push_str(&skills::catalog(&skills));
        let (mcp, mcp_tools, notes) = mcp::start_all(&root);
        // Long streamed replies outlive reqwest's 30s default; only cap connecting.
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(None::<Duration>)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        let model = cfg.model.clone();
        let fallbacks = cfg
            .fallback_models
            .iter()
            .filter(|name| *name != &model)
            .cloned()
            .collect();
        Self {
            model: model.clone(),
            default_model: model,
            fallbacks,
            cfg,
            root,
            history: vec![Msg::User(system)],
            client,
            mcp,
            mcp_tools,
            notes,
            usage: Totals::default(),
            last_prompt: 0,
            auto_approve: false,
            instructions: instruction_names,
            skills,
            session: None,
        }
    }

    /// Attach a persistent session, replaying its messages after the
    /// freshly generated system prompt.
    pub fn attach_session(&mut self, session: Session, replayed: Vec<Msg>) {
        self.history.extend(replayed);
        self.session = Some(session);
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.id.as_str())
    }

    fn record(&mut self, msg: &Msg) {
        if let Some(session) = &mut self.session {
            session.message(msg);
        }
    }

    /// Startup diagnostics (MCP servers, config errors); show them once.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Drop the conversation, keeping the system prompt.
    pub fn clear(&mut self) {
        self.history.truncate(1);
        self.usage = Totals::default();
        self.last_prompt = 0;
        if let Some(session) = &mut self.session {
            session.append(&json!({"type": "clear"}));
        }
    }

    pub fn set_model(&mut self, name: &str) -> String {
        let name = name.trim();
        if !name.is_empty() {
            if name.eq_ignore_ascii_case("default") {
                self.model = self.default_model.clone();
            } else {
                self.model = name.to_string();
            }
            // A manual switch restarts the fallback chain from the top.
            self.fallbacks = self
                .cfg
                .fallback_models
                .iter()
                .filter(|fallback| *fallback != &self.model)
                .cloned()
                .collect();
        }
        self.model.clone()
    }

    /// Switch to the next untried fallback model. Returns false when the
    /// chain is exhausted. The switch is sticky for the rest of the session.
    fn switch_to_fallback(&mut self, ui: &mut dyn Ui, reason: &str) -> bool {
        while let Some(next) = self.fallbacks.first().cloned() {
            self.fallbacks.remove(0);
            if next == self.model {
                continue;
            }
            ui.info(&format!(
                "model {} failed ({reason}); switching to fallback {next}",
                self.model
            ));
            self.model = next;
            ui.model(&self.model.clone());
            return true;
        }
        false
    }

    fn transient_backoff(&self, ui: &mut dyn Ui, attempt: usize, reason: &str) {
        // 800ms doubling to a 4s cap, like pi-bansos' overload triage.
        let delay = Duration::from_millis((800u64 << (attempt - 1)).min(4_000));
        ui.info(&format!(
            "transient overload on {} ({reason}); retry {attempt}/{} in {}ms",
            self.model,
            self.cfg.transient_retries,
            delay.as_millis()
        ));
        std::thread::sleep(delay);
    }

    /// Fetch the provider's model catalog (`GET /models`).
    pub fn fetch_models(&self) -> anyhow::Result<Vec<String>> {
        let url = format!("{}/models", self.cfg.base_url.trim_end_matches('/'));
        let mut request = self.client.get(&url);
        if !self.cfg.api_key.is_empty() {
            request = request.bearer_auth(&self.cfg.api_key);
        }
        let response = request.send()?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            anyhow::bail!("provider {status}: {}", text.trim());
        }
        let value: Value = response.json()?;
        let mut models: Vec<String> = value
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        models.sort();
        models.dedup();
        Ok(models)
    }

    /// `/models` picker: no argument lists the catalog numbered with the
    /// active model marked; a number or exact name switches to it.
    pub fn models_command(&mut self, arg: &str, ui: &mut dyn Ui) -> String {
        let models = match self.fetch_models() {
            Ok(models) if !models.is_empty() => models,
            Ok(_) => return "provider returned no models".to_string(),
            Err(error) => return format!("could not list models: {error}"),
        };
        let arg = arg.trim();
        if !arg.is_empty() {
            let picked = arg
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| models.get(index))
                .cloned()
                .or_else(|| models.iter().find(|name| name.as_str() == arg).cloned());
            return match picked {
                Some(name) => {
                    let active = self.set_model(&name);
                    ui.model(&active);
                    format!("model: {active}")
                }
                None => format!("no model matches '{arg}' (try /models)"),
            };
        }
        let mut out = format!("models ({}), active marked *:", models.len());
        for (index, name) in models.iter().enumerate() {
            let mark = if name == &self.model { "*" } else { " " };
            out.push_str(&format!("\n{mark} {:>3}. {name}", index + 1));
        }
        out.push_str("\nswitch with /models <number|name>");
        out
    }

    pub fn set_auto_approve(&mut self, on: bool) {
        self.auto_approve = on;
    }

    pub fn auto_approve(&self) -> bool {
        self.auto_approve
    }

    /// /provider command shared by TUI and JSON mode. Switching applies
    /// live (base_url, api key, model) and persists as the active provider.
    pub fn provider_command(&mut self, arg: &str) -> String {
        let mut parts = arg.split_whitespace();
        let mut store = crate::providers::Store::load();
        match parts.next().unwrap_or("list") {
            "list" | "" => store.list_text(),
            "add" => {
                let (name, url) = match (parts.next(), parts.next()) {
                    (Some(n), Some(u)) => (n.to_string(), u.to_string()),
                    _ => return "usage: /provider add <name> <base-url> [model]".into(),
                };
                let model = parts.next().map(str::to_string);
                let replaced = store.add(crate::providers::Provider {
                    name: name.clone(), base_url: url, model, api_key_env: None,
                });
                match store.save() {
                    Ok(()) => format!("{} provider '{name}' — /provider use {name} to switch",
                                      if replaced { "updated" } else { "added" }),
                    Err(e) => format!("could not save providers: {e}"),
                }
            }
            "use" => {
                let name = match parts.next() {
                    Some(n) => n.to_string(),
                    None => return "usage: /provider use <name>".into(),
                };
                let Some(p) = store.get(&name).cloned() else {
                    return format!("no provider named '{name}'");
                };
                self.cfg.base_url = p.base_url.clone();
                self.cfg.api_key = p.api_key();
                if let Some(m) = &p.model {
                    self.set_model(m);
                }
                store.active = Some(name.clone());
                let _ = store.save();
                format!("provider: {name} ({}) model: {}", p.base_url, self.model)
            }
            "remove" | "delete" => {
                let name = match parts.next() {
                    Some(n) => n.to_string(),
                    None => return "usage: /provider remove <name>".into(),
                };
                if store.remove(&name) {
                    let _ = store.save();
                    format!("deleted '{name}'")
                } else {
                    format!("no provider named '{name}'")
                }
            }
            other => format!("unknown /provider subcommand '{other}' (list|add|use|remove)"),
        }
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    pub fn mcp_summary(&self) -> String {
        if self.mcp.is_empty() {
            return "mcp: no servers".to_string();
        }
        let mut out = String::from("mcp:");
        for (index, server) in self.mcp.iter().enumerate() {
            let tools = self
                .mcp_tools
                .iter()
                .filter(|tool| tool.server == index)
                .count();
            out.push_str(&format!("\n  {}: {} tool(s)", server.name, tools));
        }
        if !self.notes.is_empty() {
            out.push_str("\nnotes:");
            for note in &self.notes {
                out.push_str(&format!("\n  {note}"));
            }
        }
        out
    }

    pub fn skills_summary(&self) -> String {
        skills::list_text(&self.skills)
    }

    pub fn status(&self) -> String {
        let mut out = format!(
            "model: {}\ndefault: {}\nfallbacks: {}\nendpoint: {}\nworkspace: {}\nauto-approve: {}\nmessages: {}\ntokens: {} in / {} out · requests: {}\nmcp: {} server(s), {} tool(s)\ninstructions: {}\nskills: {}",
            self.model,
            self.default_model,
            if self.fallbacks.is_empty() {
                "none".to_string()
            } else {
                self.fallbacks.join(", ")
            },
            self.cfg.base_url,
            self.root.display(),
            if self.auto_approve { "on" } else { "off" },
            self.history.len(),
            self.usage.prompt,
            self.usage.completion,
            self.usage.requests,
            self.mcp.len(),
            self.mcp_tools.len(),
            if self.instructions.is_empty() {
                "none".to_string()
            } else {
                self.instructions.join(", ")
            },
            if self.skills.is_empty() {
                "none".to_string()
            } else {
                self.skills
                    .iter()
                    .map(|skill| skill.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        );
        if !self.notes.is_empty() {
            out.push_str("\nmcp notes:");
            for note in &self.notes {
                out.push_str(&format!("\n  {note}"));
            }
        }
        out
    }

    /// Compacts once the last prompt reached 75% of the context window.
    /// A failure is reported and skipped; the session continues uncompacted.
    fn auto_compact(&mut self, ui: &mut dyn Ui) {
        let limit = self.cfg.context_tokens;
        if limit == 0 || self.last_prompt.saturating_mul(4) < limit.saturating_mul(3) {
            return;
        }
        let before = self.last_prompt;
        // Reset first so a failing compact is not retried on every turn.
        self.last_prompt = 0;
        match self.compact("", ui) {
            Ok(()) => ui.info(&format!(
                "auto-compact: prompt was {before} of {limit} tokens"
            )),
            Err(e) => ui.info(&format!("auto-compact skipped: {e}")),
        }
    }

    pub fn compact(&mut self, focus: &str, ui: &mut dyn Ui) -> anyhow::Result<()> {
        let before = self.history.len();
        if before <= 3 {
            anyhow::bail!("nothing to compact");
        }
        let transcript = self.transcript_for_summary();
        if transcript.trim().is_empty() {
            anyhow::bail!("nothing to compact");
        }
        let system = "You summarize a coding session for another turn. Keep the user's goal, decisions, files touched, commands run, open bugs, constraints, and next steps. Do not call tools. Reply with the summary only, under 800 words.";
        let mut prompt = format!(
            "Conversation so far:\n\n{transcript}\n\nWrite a compact summary that lets another turn continue this work."
        );
        let focus = focus.trim();
        if !focus.is_empty() {
            prompt.push_str(&format!("\nFocus on: {focus}"));
        }
        let messages = vec![
            json!({"role": "system", "content": system}),
            json!({"role": "user", "content": prompt}),
        ];
        let (summary, _) = self.complete(messages, ui)?;
        let summary = summary.trim();
        if summary.is_empty() {
            anyhow::bail!("model returned an empty summary");
        }
        self.history.truncate(1);
        self.history.push(Msg::User(format!(
            "Summary of the conversation so far:\n\n{summary}"
        )));
        if let Some(session) = &mut self.session {
            session.append(&json!({"type": "compact", "summary": summary}));
        }
        self.last_prompt = 0;
        ui.info(&format!("compacted {before} messages into a summary"));
        Ok(())
    }

    fn complete(
        &mut self,
        messages: Vec<Value>,
        ui: &mut dyn Ui,
    ) -> anyhow::Result<(String, Option<sse::Usage>)> {
        let mut transient = 0;
        loop {
            match self.complete_once(messages.clone(), ui) {
                Ok(done) => return Ok(done),
                Err(ProviderError::Transient(reason))
                    if transient < self.cfg.transient_retries =>
                {
                    transient += 1;
                    self.transient_backoff(ui, transient, &reason);
                }
                Err(ProviderError::Transient(reason) | ProviderError::Retryable(reason))
                    if self.switch_to_fallback(ui, &reason) =>
                {
                    transient = 0;
                }
                Err(error) => return Err(error.into_anyhow()),
            }
        }
    }

    fn complete_once(
        &mut self,
        messages: Vec<Value>,
        ui: &mut dyn Ui,
    ) -> Result<(String, Option<sse::Usage>), ProviderError> {
        let body = json!({
            "model": self.model.clone(),
            "messages": messages,
            "stream": false
        });
        let url = format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
        let mut request = self.client.post(&url).json(&body);
        if !self.cfg.api_key.is_empty() {
            request = request.bearer_auth(&self.cfg.api_key);
        }
        let response = request.send().map_err(anyhow::Error::from)?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            let message = format!("provider {status}: {}", text.trim());
            return Err(if transient_status(status.as_u16(), &text) {
                ProviderError::Transient(message)
            } else if retryable_status(status.as_u16(), &text) {
                ProviderError::Retryable(message)
            } else {
                ProviderError::Fatal(anyhow::anyhow!(message))
            });
        }
        let value: Value = response.json().map_err(anyhow::Error::from)?;
        let content = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = value.get("usage").map(|usage| sse::Usage {
            prompt: usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            completion: usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        });
        self.usage.requests += 1;
        if let Some(usage) = usage {
            self.usage.prompt += usage.prompt;
            self.usage.completion += usage.completion;
            ui.usage(usage.prompt, usage.completion);
        }
        Ok((content, usage))
    }

    fn transcript_for_summary(&self) -> String {
        const MAX: usize = 60_000;
        let mut out = String::new();
        for message in self.history.iter().skip(1) {
            let text = match message {
                Msg::User(text) => format!("user: {text}"),
                Msg::Assistant { content, calls } => {
                    let mut text = format!("assistant: {content}");
                    if !calls.is_empty() {
                        text.push_str("\n  tool calls:");
                        for call in calls {
                            text.push_str(&format!(
                                " {}({})",
                                call.name,
                                clip_chars(&call.arguments, 300)
                            ));
                        }
                    }
                    text
                }
                Msg::Tool { content, .. } => format!("tool: {}", clip_chars(content, 4_000)),
            };
            if out.len() + text.len() > MAX {
                out.push_str("\n[... older context truncated]");
                break;
            }
            out.push_str(&text);
            out.push_str("\n\n");
        }
        out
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
            return tools::exec(name, args, &self.root, ui, &mut self.auto_approve);
        };
        let spec = self.mcp_tools[index].clone();
        ui.tool_start(name, &args.to_string());
        if !self.auto_approve {
            match ui.ask(&format!("allow MCP tool {name}?")) {
                Decision::Deny => {
                    let denied = format!("tool '{name}' denied by user");
                    ui.tool_done(name, &denied);
                    return denied;
                }
                Decision::AlwaysAllow => {
                    self.auto_approve = true;
                    ui.auto_approve(true);
                }
                Decision::Allow => {}
            }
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
        // Between user turns only: compacting mid tool loop would drop pending tool results.
        self.auto_compact(ui);
        let user = Msg::User(input.to_string());
        self.record(&user);
        self.history.push(user);
        for _ in 0..self.cfg.max_turns {
            let (content, calls, usage) = self.turn(ui)?;
            self.usage.requests += 1;
            if let Some(usage) = usage {
                self.usage.prompt += usage.prompt;
                self.usage.completion += usage.completion;
                self.last_prompt = usage.prompt;
                ui.usage(usage.prompt, usage.completion);
            }
            let assistant = Msg::Assistant {
                content: content.clone(),
                calls: calls.clone(),
            };
            self.record(&assistant);
            self.history.push(assistant);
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
                let tool = Msg::Tool {
                    id: call.id.clone(),
                    content: result,
                };
                self.record(&tool);
                self.history.push(tool);
            }
        }
        anyhow::bail!("stopped after {} turns without a final answer", self.cfg.max_turns)
    }

    fn turn(
        &mut self,
        ui: &mut dyn Ui,
    ) -> anyhow::Result<(String, Vec<Call>, Option<sse::Usage>)> {
        let mut transient = 0;
        loop {
            match self.turn_once(ui) {
                Ok(done) => return Ok(done),
                Err(ProviderError::Transient(reason))
                    if transient < self.cfg.transient_retries =>
                {
                    transient += 1;
                    self.transient_backoff(ui, transient, &reason);
                }
                Err(ProviderError::Transient(reason) | ProviderError::Retryable(reason))
                    if self.switch_to_fallback(ui, &reason) =>
                {
                    transient = 0;
                }
                Err(error) => return Err(error.into_anyhow()),
            }
        }
    }

    fn turn_once(
        &mut self,
        ui: &mut dyn Ui,
    ) -> Result<(String, Vec<Call>, Option<sse::Usage>), ProviderError> {
        let messages: Vec<Value> = self.history.iter().map(Msg::json).collect();
        let body = json!({
            "model": self.model.clone(),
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
        let resp = req.send().map_err(anyhow::Error::from)?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            let message = format!("provider {status}: {}", text.trim());
            return Err(if transient_status(status.as_u16(), &text) {
                ProviderError::Transient(message)
            } else if retryable_status(status.as_u16(), &text) {
                ProviderError::Retryable(message)
            } else {
                ProviderError::Fatal(anyhow::anyhow!(message))
            });
        }

        let mut acc = StreamAcc::default();
        let mut emitted = false;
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
                emitted = true;
                ui.token(text);
            }
            sse::ingest(&mut acc, &chunk);
            true
        })
        .map_err(anyhow::Error::from)?;
        if let Some(err) = stream_error {
            let message = format!("stream error: {err}");
            // Retrying after partial output would duplicate what the user
            // already saw, so only fall back on a clean slate.
            return Err(if !emitted && acc.calls.is_empty() && transient_message(&err) {
                ProviderError::Transient(message)
            } else if !emitted && acc.calls.is_empty() && retryable_message(&err) {
                ProviderError::Retryable(message)
            } else {
                ProviderError::Fatal(anyhow::anyhow!(message))
            });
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

fn load_instructions(root: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let mut texts = Vec::new();
    let mut names = Vec::new();
    for name in ["AGENTS.md", "RCODE.md"] {
        let path = root.join(name);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let text: String = text.chars().take(16_000).collect();
        if text.trim().is_empty() {
            continue;
        }
        texts.push((name.to_string(), text));
        names.push(name.to_string());
    }
    (texts, names)
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_list_parsing_trims_and_dedupes() {
        assert_eq!(
            parse_fallback_models(" model-a, model-b,,model-a , "),
            vec!["model-a".to_string(), "model-b".to_string()]
        );
        assert!(parse_fallback_models("").is_empty());
    }

    #[test]
    fn retryable_failures_cover_limits_and_5xx() {
        assert!(retryable_status(429, "too many requests"));
        assert!(retryable_status(402, "payment required"));
        assert!(retryable_status(503, "overloaded"));
        assert!(retryable_status(
            400,
            "This model's maximum context length is 128000 tokens"
        ));
        assert!(!retryable_status(400, "invalid tool schema"));
        assert!(!retryable_status(401, "bad api key"));
        assert!(retryable_status(404, "model not found"));
        assert!(retryable_status(400, "unknown model: kimi-k2.7-code"));
    }

    #[test]
    fn transient_overload_is_not_a_quota_wall() {
        assert!(transient_status(
            429,
            "The inference service is overloaded, try again later"
        ));
        assert!(transient_status(503, "service unavailable"));
        assert!(!transient_status(429, "FreeUsageLimitError: quota exceeded"));
        assert!(!transient_status(400, "overloaded"));
    }
}
