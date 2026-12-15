//! Headless JSON mode (`--json`): NDJSON commands on stdin, NDJSON events
//! on stdout. One long-lived process is one session; the conversation
//! history stays in memory between prompts, so a host program (a chat
//! bridge, an editor, a test harness) pays no respawn or context-rebuild
//! cost per turn.
//!
//! Input, one object per line:
//!   {"type":"prompt","text":"..."}   run a turn; text starting with '/'
//!                                     dispatches a command, as in the TUI
//!   {"type":"approval","approved":true}
//!                                     answer a pending approval_request
//!   {"type":"ping"}                   answered with {"type":"pong"}
//!   {"type":"quit"}                   exit (EOF on stdin also exits)
//!
//! Output events: ready, token, tool_start, tool_done, approval_request,
//! usage, info, model, auto_approve, pong, error, and exactly one terminal
//! event per prompt: done or error.

use crate::agent::{Chat, Config, Decision, Ui};
use crate::commands;
use crate::tui::{INIT_PROMPT, REVIEW_PROMPT};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Stdin, Write};
use std::path::PathBuf;
use std::rc::Rc;

type Lines = Rc<RefCell<BufReader<Stdin>>>;

fn emit(event: Value) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = writeln!(lock, "{event}");
    let _ = lock.flush();
}

enum Input {
    Prompt(String),
    Approval(bool),
    Ping,
    Quit,
}

fn parse_input(line: &str) -> Result<Input, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| format!("invalid JSON: {e}"))?;
    match value.get("type").and_then(Value::as_str) {
        Some("prompt") => value
            .get("text")
            .and_then(Value::as_str)
            .map(|text| Input::Prompt(text.to_string()))
            .ok_or_else(|| "prompt needs a string \"text\" field".to_string()),
        Some("approval") => value
            .get("approved")
            .and_then(Value::as_bool)
            .map(Input::Approval)
            .ok_or_else(|| "approval needs a boolean \"approved\" field".to_string()),
        Some("ping") => Ok(Input::Ping),
        Some("quit") => Ok(Input::Quit),
        Some(other) => Err(format!("unknown command type '{other}'")),
        None => Err("command needs a string \"type\" field".to_string()),
    }
}

struct JsonUi {
    lines: Lines,
    /// Stdin closed while an approval was pending; the session ends
    /// after the current turn.
    eof: bool,
    tokens_in: u64,
    tokens_out: u64,
    requests: u64,
}

impl JsonUi {
    fn next_line(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.lines.borrow_mut().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }
}

impl Ui for JsonUi {
    fn token(&mut self, text: &str) {
        emit(json!({"type": "token", "text": text}));
    }

    fn tool_start(&mut self, name: &str, args: &str) {
        let args = serde_json::from_str::<Value>(args)
            .unwrap_or_else(|_| Value::String(args.to_string()));
        emit(json!({"type": "tool_start", "name": name, "args": args}));
    }

    fn tool_done(&mut self, name: &str, output: &str) {
        emit(json!({"type": "tool_done", "name": name, "output": output}));
    }

    fn ask(&mut self, question: &str) -> Decision {
        emit(json!({"type": "approval_request", "question": question}));
        loop {
            let Some(line) = self.next_line() else {
                self.eof = true;
                return Decision::Deny;
            };
            if line.trim().is_empty() {
                continue;
            }
            match parse_input(&line) {
                Ok(Input::Approval(true)) => return Decision::Allow,
                Ok(Input::Approval(false)) => return Decision::Deny,
                Ok(_) => emit(json!({
                    "type": "error",
                    "message": "expected an approval response",
                })),
                Err(message) => emit(json!({"type": "error", "message": message})),
            }
        }
    }

    fn usage(&mut self, prompt: u64, completion: u64) {
        self.tokens_in += prompt;
        self.tokens_out += completion;
        self.requests += 1;
        emit(json!({"type": "usage", "prompt": prompt, "completion": completion}));
    }

    fn info(&mut self, text: &str) {
        emit(json!({"type": "info", "text": text}));
    }

    fn model(&mut self, name: &str) {
        emit(json!({"type": "model", "name": name}));
    }

    fn auto_approve(&mut self, on: bool) {
        emit(json!({"type": "auto_approve", "on": on}));
    }
}

pub fn run(
    cfg: Config,
    root: PathBuf,
    yes: bool,
    session: Option<(crate::session::Session, Vec<crate::agent::Msg>)>,
) -> anyhow::Result<()> {
    let mut chat = Chat::new(cfg, root.clone());
    if let Some((session, replayed)) = session {
        chat.attach_session(session, replayed);
    }
    chat.set_auto_approve(yes);
    let lines: Lines = Rc::new(RefCell::new(BufReader::new(std::io::stdin())));
    let mut ui = JsonUi {
        lines: lines.clone(),
        eof: false,
        tokens_in: 0,
        tokens_out: 0,
        requests: 0,
    };
    emit(json!({
        "type": "ready",
        "version": env!("CARGO_PKG_VERSION"),
        "model": chat.model_name(),
        "root": root.display().to_string(),
        "auto_approve": yes,
        "session": chat.session_id(),
    }));
    for note in chat.notes() {
        emit(json!({"type": "info", "text": format!("[mcp] {note}")}));
    }

    let mut todos: Vec<String> = Vec::new();
    loop {
        let mut line = String::new();
        match lines.borrow_mut().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        match parse_input(&line) {
            Ok(Input::Prompt(text)) => {
                if !dispatch(&text, &mut chat, &mut ui, &root, &mut todos) {
                    break;
                }
            }
            Ok(Input::Ping) => emit(json!({"type": "pong"})),
            Ok(Input::Quit) => break,
            Ok(Input::Approval(_)) => emit(json!({
                "type": "error",
                "message": "no approval is pending",
            })),
            Err(message) => emit(json!({"type": "error", "message": message})),
        }
        if ui.eof {
            break;
        }
    }
    Ok(())
}

/// Run one prompt or command; every path ends in exactly one terminal
/// event (done or error). Returns false when the session should end.
fn dispatch(
    text: &str,
    chat: &mut Chat,
    ui: &mut JsonUi,
    root: &PathBuf,
    todos: &mut Vec<String>,
) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        emit(json!({"type": "error", "message": "empty prompt"}));
        return true;
    }
    if let Some(command) = trimmed.strip_prefix('/') {
        return command_dispatch(command, chat, ui, root, todos);
    }
    turn(trimmed, chat, ui);
    true
}

fn turn(prompt: &str, chat: &mut Chat, ui: &mut JsonUi) {
    match chat.send(prompt, ui) {
        Ok(()) => emit(json!({
            "type": "done",
            "usage": {
                "prompt": ui.tokens_in,
                "completion": ui.tokens_out,
                "requests": ui.requests,
            },
        })),
        Err(e) => emit(json!({"type": "error", "message": e.to_string()})),
    }
}

fn done(ui: &JsonUi) {
    emit(json!({
        "type": "done",
        "usage": {
            "prompt": ui.tokens_in,
            "completion": ui.tokens_out,
            "requests": ui.requests,
        },
    }));
}

fn command_dispatch(
    input: &str,
    chat: &mut Chat,
    ui: &mut JsonUi,
    root: &PathBuf,
    todos: &mut Vec<String>,
) -> bool {
    let Some(invocation) = commands::parse_body(input) else {
        emit(json!({"type": "error", "message": "empty command"}));
        return true;
    };
    let name = invocation.name.to_ascii_lowercase();
    let args = invocation.args;
    let Some(spec) = commands::find(&name) else {
        emit(json!({
            "type": "error",
            "message": format!("unknown command '/{name}' (try /help)"),
        }));
        return true;
    };
    match spec.name {
        "help" => ui.info(&commands::help_text()),
        "clear" => {
            chat.clear();
            ui.tokens_in = 0;
            ui.tokens_out = 0;
            ui.requests = 0;
            ui.info("history cleared");
        }
        "quit" => {
            done(ui);
            return false;
        }
        "diff" => ui.info(&commands::git_diff(root)),
        "cost" => ui.info(&format!(
            "tokens: {} in / {} out · requests: {}",
            ui.tokens_in, ui.tokens_out, ui.requests
        )),
        "model" => {
            if args.is_empty() {
                ui.info(&format!("model: {}", chat.model_name()));
            } else {
                let model = chat.set_model(args);
                ui.model(&model);
            }
        }
        "models" => {
            let text = chat.models_command(args, ui);
            ui.info(&text);
        }
        "provider" => {
            let text = chat.provider_command(args);
            ui.info(&text);
            ui.model(chat.model_name());
        }
        "compact" => {
            if let Err(e) = chat.compact(args, ui) {
                emit(json!({"type": "error", "message": e.to_string()}));
                return true;
            }
        }
        "permissions" => {
            let arg = args.to_ascii_lowercase();
            if arg.is_empty() {
                ui.info(&format!(
                    "auto-approve: {}",
                    if chat.auto_approve() { "on" } else { "off" }
                ));
            } else if matches!(arg.as_str(), "auto" | "on" | "yes" | "ask" | "off" | "no") {
                let on = matches!(arg.as_str(), "auto" | "on" | "yes");
                chat.set_auto_approve(on);
                ui.auto_approve(on);
            } else {
                emit(json!({
                    "type": "error",
                    "message": "usage: /permissions [auto|ask]",
                }));
                return true;
            }
        }
        "mcp" => ui.info(&chat.mcp_summary()),
        "skills" => ui.info(&chat.skills_summary()),
        "sessions" => ui.info(&crate::session::summary(10)),
        "todo" => {
            let (sub, rest) = match args.split_once(char::is_whitespace) {
                Some((sub, rest)) => (sub.to_ascii_lowercase(), rest.trim()),
                None => (args.to_ascii_lowercase(), ""),
            };
            match sub.as_str() {
                "add" => {
                    let task = rest.trim_matches(|c| c == '"' || c == '\'');
                    if task.is_empty() {
                        emit(json!({
                            "type": "error",
                            "message": "usage: /todo add <description>",
                        }));
                        return true;
                    }
                    todos.push(task.to_string());
                    ui.info(&commands::todo_list_text(todos));
                }
                "" | "list" => ui.info(&commands::todo_list_text(todos)),
                "clear" => {
                    let count = todos.len();
                    todos.clear();
                    ui.info(&format!("todos cleared ({count})"));
                }
                _ => {
                    emit(json!({
                        "type": "error",
                        "message": "usage: /todo [add <description>|list|clear]",
                    }));
                    return true;
                }
            }
        }
        "status" => ui.info(&chat.status()),
        "init" => {
            turn(INIT_PROMPT, chat, ui);
            return true;
        }
        "review" => {
            turn(REVIEW_PROMPT, chat, ui);
            return true;
        }
        _ => {}
    }
    done(ui);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert!(matches!(
            parse_input(r#"{"type":"prompt","text":"halo"}"#),
            Ok(Input::Prompt(text)) if text == "halo"
        ));
        assert!(matches!(
            parse_input(r#"{"type":"approval","approved":true}"#),
            Ok(Input::Approval(true))
        ));
        assert!(matches!(parse_input(r#"{"type":"ping"}"#), Ok(Input::Ping)));
        assert!(matches!(parse_input(r#"{"type":"quit"}"#), Ok(Input::Quit)));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_input("bukan json").is_err());
        assert!(parse_input(r#"{"type":"prompt"}"#).is_err());
        assert!(parse_input(r#"{"type":"approval","approved":"ya"}"#).is_err());
        assert!(parse_input(r#"{"type":"teleport"}"#).is_err());
        assert!(parse_input(r#"{"text":"halo"}"#).is_err());
    }
}
