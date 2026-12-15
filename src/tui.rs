//! TUI: transcript + input, agent runs on a worker thread and asks for approval.

use crate::agent::{Chat, Config, Decision, Ui};
use crate::commands;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(crate) const INIT_PROMPT: &str = "Yo! Check this repo out and whip up (or update) AGENTS.md with the essentials a coding agent needs: build, test, lint, style, architecture, and pitfalls. Keep it under 80 lines. Use the write/edit tools - they'll ask for approval. After you're done, remind me to restart rcode so AGENTS.md gets loaded!";

pub(crate) const REVIEW_PROMPT: &str = "Sup! Review the uncommitted changes in this repo. Run `git diff` (and `git status`) with the bash tool - it'll ask for approval. Report any bugs, missing tests, or risks. Don't change files unless I say. Keep it short and casual.";

pub enum Ev {
    Token(String),
    ToolStart(String, String),
    ToolDone(String, String),
    Ask(String, Sender<Decision>),
    Notice(String),
    Usage(u64, u64),
    Info(String),
    Model(String),
    AutoApprove(bool),
    Done(Result<(), String>),
}

pub enum In {
    Submit(String),
    Clear,
    SetModel(String),
    Models(String),
    Provider(String),
    SetAutoApprove(bool),
    Compact(String),
    Status,
    Mcp,
    Skills,
    Sessions,
    TodoAdd(String),
    TodoList,
    TodoClear,
}

struct TuiUi {
    tx: Sender<Ev>,
}

impl Ui for TuiUi {
    fn token(&mut self, text: &str) {
        let _ = self.tx.send(Ev::Token(text.to_string()));
    }
    fn tool_start(&mut self, name: &str, args: &str) {
        let _ = self.tx.send(Ev::ToolStart(name.to_string(), args.to_string()));
    }
    fn tool_done(&mut self, name: &str, output: &str) {
        let _ = self.tx.send(Ev::ToolDone(name.to_string(), output.to_string()));
    }
    fn ask(&mut self, question: &str) -> Decision {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(Ev::Ask(question.to_string(), reply_tx)).is_err() {
            return Decision::Deny;
        }
        reply_rx.recv().unwrap_or(Decision::Deny)
    }
    fn usage(&mut self, prompt: u64, completion: u64) {
        let _ = self.tx.send(Ev::Usage(prompt, completion));
    }
    fn info(&mut self, text: &str) {
        let _ = self.tx.send(Ev::Info(text.to_string()));
    }
    fn model(&mut self, name: &str) {
        let _ = self.tx.send(Ev::Model(name.to_string()));
    }
    fn auto_approve(&mut self, on: bool) {
        let _ = self.tx.send(Ev::AutoApprove(on));
    }
}

struct App {
    transcript: Vec<Line<'static>>,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_index: usize,
    draft: Vec<char>,
    busy: bool,
    started: Option<Instant>,
    confirm: Option<(String, Sender<Decision>)>,
    follow: bool,
    scroll: u16,
    total_lines: usize,
    view_height: usize,
    model: String,
    base_url: String,
    root: PathBuf,
    auto_approve: bool,
    tokens_in: u64,
    tokens_out: u64,
    requests: u64,
}

impl App {
    fn new(cfg: &Config) -> Self {
        let mut app = Self {
            transcript: Vec::new(),
            input: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            hist_index: 0,
            draft: Vec::new(),
            busy: false,
            started: None,
            confirm: None,
            follow: true,
            scroll: 0,
            total_lines: 0,
            view_height: 10,
            model: cfg.model.clone(),
            base_url: cfg.base_url.clone(),
            root: std::env::current_dir().unwrap_or_default(),
            auto_approve: false,
            tokens_in: 0,
            tokens_out: 0,
            requests: 0,
        };
        app.welcome();
        app
    }

    fn welcome(&mut self) {
        self.transcript.push(Line::from(Span::styled(
            "rcode — terminal coding agent",
            Style::default().add_modifier(Modifier::BOLD),
        )));
        self.transcript.push(Line::from(Span::styled(
            "Type a task, Enter to send. /help for commands.",
            Style::default().fg(Color::DarkGray),
        )));
    }

    fn line(&mut self, line: Line<'static>) {
        self.transcript.push(line);
    }

    fn blank(&mut self) {
        let needs_blank = match self.transcript.last() {
            Some(line) => !line.spans.is_empty(),
            None => true,
        };
        if needs_blank {
            self.transcript.push(Line::from(""));
        }
    }

    /// Appends streamed text, keeping newlines as real transcript lines.
    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.transcript.push(Line::from(""));
            }
            let part = part.strip_suffix('\r').unwrap_or(part);
            if self.transcript.is_empty() {
                self.transcript.push(Line::from(part.to_string()));
            } else if let Some(line) = self.transcript.last_mut() {
                line.spans.push(Span::raw(part.to_string()));
            }
        }
    }

    fn notice(&mut self, text: &str) {
        self.line(Line::from(Span::styled(
            format!("[mcp] {text}"),
            Style::default().fg(Color::Magenta),
        )));
    }

    fn error(&mut self, text: &str) {
        self.line(Line::from(Span::styled(
            format!("[error] {text}"),
            Style::default().fg(Color::Red),
        )));
    }

    fn warn(&mut self, text: &str) {
        self.line(Line::from(Span::styled(
            text.to_string(),
            Style::default().fg(Color::Yellow),
        )));
    }

    fn info(&mut self, text: &str) {
        self.blank();
        let text = if text.trim().is_empty() {
            "[no output]"
        } else {
            text
        };
        for line in text.lines() {
            self.line(Line::from(Span::styled(
                line.to_string(),
                Style::default().fg(Color::DarkGray),
            )));
        }
        self.blank();
    }

    fn user(&mut self, text: &str) {
        for part in text.lines() {
            self.line(Line::from(Span::styled(
                format!("› {part}"),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )));
        }
    }

    fn max_scroll(&self) -> u16 {
        self.total_lines
            .saturating_sub(self.view_height)
            .min(u16::MAX as usize) as u16
    }

    fn page(&self) -> u16 {
        self.view_height.max(1).min(u16::MAX as usize) as u16
    }

    fn scroll_up(&mut self, lines: u16) {
        if self.max_scroll() == 0 {
            self.follow = true;
            self.scroll = 0;
            return;
        }
        self.follow = false;
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll());
        if self.scroll >= self.max_scroll() {
            self.follow = true;
        }
    }

    fn bottom(&mut self) {
        self.follow = true;
        self.scroll = self.max_scroll();
    }

    fn top(&mut self) {
        self.follow = false;
        self.scroll = 0;
    }

    fn insert(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.input.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.input.len() {
            self.input.remove(self.cursor);
        }
    }

    fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        if self.hist_index == self.history.len() {
            self.draft = self.input.clone();
        }
        if self.hist_index > 0 {
            self.hist_index -= 1;
        }
        self.input = self.history[self.hist_index].chars().collect();
        self.cursor = self.input.len();
    }

    fn history_next(&mut self) {
        if self.hist_index >= self.history.len() {
            return;
        }
        self.hist_index += 1;
        self.input = if self.hist_index == self.history.len() {
            self.draft.clone()
        } else {
            self.history[self.hist_index].chars().collect()
        };
        self.cursor = self.input.len();
    }

    /// Returns false when the UI should quit.
    fn send_prompt(&mut self, display: &str, prompt: String, in_tx: &Sender<In>) -> bool {
        if self.busy {
            self.blank();
            self.warn("wait for the current turn");
            return true;
        }
        self.blank();
        self.user(display);
        self.blank();
        self.busy = true;
        self.started = Some(Instant::now());
        if in_tx.send(In::Submit(prompt)).is_err() {
            self.busy = false;
            self.started = None;
            return false;
        }
        true
    }

    /// Returns false when the UI should quit.
    fn submit(&mut self, in_tx: &Sender<In>) -> bool {
        let text: String = self.input.iter().copied().collect();
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            self.clear_input();
            return true;
        }
        self.clear_input();
        self.hist_index = self.history.len();
        self.draft.clear();
        if self
            .history
            .last()
            .map_or(true, |last| last.as_str() != trimmed.as_str())
        {
            self.history.push(trimmed.clone());
        }
        self.hist_index = self.history.len();
        if let Some(command) = trimmed.strip_prefix('/') {
            return self.command(command, in_tx);
        }
        let prompt = trimmed.clone();
        self.send_prompt(&trimmed, prompt, in_tx)
    }

    fn command(&mut self, input: &str, in_tx: &Sender<In>) -> bool {
        let Some(invocation) = commands::parse_body(input) else {
            return true;
        };
        let name = invocation.name.to_ascii_lowercase();
        let args = invocation.args;
        let Some(spec) = commands::find(&name) else {
            self.blank();
            self.warn(&format!("unknown command '/{name}' (try /help)"));
            return true;
        };
        match spec.name {
            "help" => {
                self.commands_help();
                true
            }
            "clear" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /clear");
                } else {
                    self.transcript.clear();
                    self.welcome();
                    self.history.clear();
                    self.hist_index = 0;
                    self.draft.clear();
                    self.tokens_in = 0;
                    self.tokens_out = 0;
                    self.requests = 0;
                    self.follow = true;
                    self.scroll = 0;
                    let _ = in_tx.send(In::Clear);
                }
                true
            }
            "quit" => false,
            "diff" => {
                let text = commands::git_diff(&self.root);
                self.info(&text);
                true
            }
            "cost" => {
                self.info(&format!(
                    "tokens: {} in / {} out · requests: {}",
                    tokens(self.tokens_in),
                    tokens(self.tokens_out),
                    self.requests
                ));
                true
            }
            "model" => {
                if args.is_empty() {
                    self.info(&format!("model: {}", self.model));
                } else if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /model");
                } else {
                    let _ = in_tx.send(In::SetModel(args.to_string()));
                }
                true
            }
            "models" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /models");
                } else {
                    let _ = in_tx.send(In::Models(args.to_string()));
                }
                true
            }
            "provider" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /provider");
                } else {
                    let _ = in_tx.send(In::Provider(args.to_string()));
                }
                true
            }
            "compact" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /compact");
                } else {
                    let display = if args.is_empty() {
                        "/compact".to_string()
                    } else {
                        format!("/compact {args}")
                    };
                    self.blank();
                    self.user(&display);
                    self.blank();
                    self.busy = true;
                    self.started = Some(Instant::now());
                    if in_tx.send(In::Compact(args.to_string())).is_err() {
                        self.busy = false;
                        self.started = None;
                        return false;
                    }
                }
                true
            }
            "permissions" => {
                let arg = args.to_ascii_lowercase();
                if arg.is_empty() {
                    self.info(&format!(
                        "auto-approve: {}",
                        if self.auto_approve { "on" } else { "off" }
                    ));
                } else if matches!(arg.as_str(), "auto" | "on" | "yes" | "ask" | "off" | "no") {
                    if self.busy {
                        self.blank();
                        self.warn("wait for the current turn before /permissions");
                    } else {
                        let on = matches!(arg.as_str(), "auto" | "on" | "yes");
                        let _ = in_tx.send(In::SetAutoApprove(on));
                    }
                } else {
                    self.blank();
                    self.warn("usage: /permissions [auto|ask]");
                }
                true
            }
            "todo" => {
                let (sub, rest) = match args.split_once(char::is_whitespace) {
                    Some((sub, rest)) => (sub.to_ascii_lowercase(), rest.trim()),
                    None => (args.to_ascii_lowercase(), ""),
                };
                match sub.as_str() {
                    "add" => {
                        let task = rest.trim_matches(|c| c == '"' || c == '\'');
                        if task.is_empty() {
                            self.blank();
                            self.warn("usage: /todo add <description>");
                        } else {
                            let _ = in_tx.send(In::TodoAdd(task.to_string()));
                        }
                    }
                    "" | "list" => {
                        let _ = in_tx.send(In::TodoList);
                    }
                    "clear" => {
                        if self.busy {
                            self.blank();
                            self.warn("wait for the current turn before /todo clear");
                        } else {
                            let _ = in_tx.send(In::TodoClear);
                        }
                    }
                    _ => {
                        self.blank();
                        self.warn("usage: /todo [add <description>|list|clear]");
                    }
                }
                true
            }
            "mcp" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /mcp");
                } else {
                    let _ = in_tx.send(In::Mcp);
                }
                true
            }
            "skills" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /skills");
                } else {
                    let _ = in_tx.send(In::Skills);
                }
                true
            }
            "sessions" => {
                let _ = in_tx.send(In::Sessions);
                true
            }
            "status" => {
                if self.busy {
                    self.blank();
                    self.warn("wait for the current turn before /status");
                } else {
                    let _ = in_tx.send(In::Status);
                }
                true
            }
            "init" => self.send_prompt("/init", INIT_PROMPT.to_string(), in_tx),
            "review" => self.send_prompt("/review", REVIEW_PROMPT.to_string(), in_tx),
            _ => true,
        }
    }

    fn commands_help(&mut self) {
        self.info(&commands::help_text());
        self.info(
            "keys: Enter send · Up/Down history · PgUp/PgDn or wheel scroll · Ctrl-End follow · Esc clear",
        );
    }

    fn command_prefix(&self) -> Option<String> {
        if self.input.first() != Some(&'/') {
            return None;
        }
        if self.input.iter().any(|c| c.is_whitespace()) {
            return None;
        }
        Some(self.input.iter().skip(1).copied().collect())
    }

    fn complete_command(&mut self) {
        let Some(prefix) = self.command_prefix() else {
            return;
        };
        let matches = commands::match_names(&prefix);
        if matches.len() == 1 {
            self.input = format!("/{} ", matches[0]).chars().collect();
            self.cursor = self.input.len();
        } else if matches.len() > 1 {
            let common = common_prefix(&matches);
            if common.len() > prefix.len() {
                self.input = format!("/{common}").chars().collect();
                self.cursor = self.input.len();
            }
        }
    }

    fn command_footer(&self) -> Option<String> {
        if self.busy || self.confirm.is_some() {
            return None;
        }
        let prefix = self.command_prefix()?;
        let matches = commands::match_names(&prefix);
        if matches.is_empty() {
            return None;
        }
        let shown: Vec<String> = matches
            .iter()
            .take(5)
            .map(|name| format!("/{name}"))
            .collect();
        let more = if matches.len() > shown.len() { " …" } else { "" };
        Some(format!(" {}  ·  Tab complete{more}", shown.join("  ")))
    }

    /// Returns false when the UI should quit.
    fn handle_key(&mut self, key: KeyEvent, in_tx: &Sender<In>) -> bool {
        match key.code {
            KeyCode::Enter if !self.busy && !self.input.is_empty() => self.submit(in_tx),
            KeyCode::Enter => true,
            KeyCode::Tab => {
                self.complete_command();
                true
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                true
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.input.len());
                true
            }
            KeyCode::Home if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.top();
                true
            }
            KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.bottom();
                true
            }
            KeyCode::Home => {
                self.cursor = 0;
                true
            }
            KeyCode::End => {
                self.cursor = self.input.len();
                true
            }
            KeyCode::Up => {
                self.history_prev();
                true
            }
            KeyCode::Down => {
                self.history_next();
                true
            }
            KeyCode::PageUp => {
                let page = self.page();
                self.scroll_up(page);
                true
            }
            KeyCode::PageDown => {
                let page = self.page();
                self.scroll_down(page);
                true
            }
            KeyCode::Esc => {
                self.clear_input();
                true
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.insert(c);
                true
            }
            _ => true,
        }
    }

    fn drain(&mut self, rx: &Receiver<Ev>) -> bool {
        let mut changed = false;
        for event in rx.try_iter() {
            changed = true;
            match event {
                Ev::Token(text) => self.text(&text),
                Ev::ToolStart(name, args) => {
                    self.blank();
                    self.line(Line::from(vec![
                        Span::styled("▸ ", Style::default().fg(Color::Yellow)),
                        Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(" "),
                        Span::styled(clip(&args, 160), Style::default().fg(Color::DarkGray)),
                    ]));
                }
                Ev::ToolDone(name, output) => {
                    let first = output.lines().next().unwrap_or("");
                    let extra = output.lines().count().saturating_sub(1);
                    let more = if extra > 0 {
                        format!(" (+{extra} lines)")
                    } else {
                        String::new()
                    };
                    self.line(Line::from(vec![
                        Span::raw("  ↳ "),
                        Span::styled(name, Style::default().fg(Color::Green)),
                        Span::raw(": "),
                        Span::raw(clip(first, 200)),
                        Span::styled(more, Style::default().fg(Color::DarkGray)),
                    ]));
                    self.blank();
                }
                Ev::Ask(question, reply) => {
                    self.blank();
                    self.line(Line::from(Span::styled(
                        format!("? {question}"),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )));
                    self.confirm = Some((question, reply));
                }
                Ev::Notice(text) => self.notice(&text),
                Ev::Usage(prompt, completion) => {
                    self.tokens_in += prompt;
                    self.tokens_out += completion;
                    self.requests += 1;
                }
                Ev::Info(text) => self.info(&text),
                Ev::Model(name) => self.model = name,
                Ev::AutoApprove(on) => self.auto_approve = on,
                Ev::Done(result) => {
                    self.busy = false;
                    self.started = None;
                    match result {
                        Ok(()) => self.blank(),
                        Err(error) => {
                            self.blank();
                            self.error(&error);
                        }
                    }
                }
            }
        }
        changed
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    }
}

fn tokens(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 1_000_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        format!("{:.1}m", count as f64 / 1_000_000.0)
    }
}

fn common_prefix(names: &[String]) -> String {
    let Some(first) = names.first() else {
        return String::new();
    };
    let mut end = first.len();
    for name in &names[1..] {
        let mut index = 0;
        let first_bytes = first.as_bytes();
        let name_bytes = name.as_bytes();
        while index < end && index < name_bytes.len() && first_bytes[index] == name_bytes[index] {
            index += 1;
        }
        end = index;
    }
    first[..end].to_string()
}

pub fn run(
    cfg: Config,
    session: Option<(crate::session::Session, Vec<crate::agent::Msg>)>,
) -> anyhow::Result<()> {
    let (ev_tx, ev_rx) = mpsc::channel::<Ev>();
    let (in_tx, in_rx) = mpsc::channel::<In>();
    let (cfg_worker, tx_worker) = (cfg.clone(), ev_tx.clone());
    std::thread::spawn(move || {
        let mut chat = Chat::new(cfg_worker, std::env::current_dir().unwrap_or_default());
        if let Some((session, replayed)) = session {
            let resumed = replayed.len();
            chat.attach_session(session, replayed);
            if resumed > 0 {
                let _ = tx_worker.send(Ev::Notice(format!(
                    "resumed session {} ({resumed} messages)",
                    chat.session_id().unwrap_or("?")
                )));
            }
        }
        let mut todos: Vec<String> = Vec::new();
        let mut ui = TuiUi { tx: tx_worker };
        for note in chat.notes() {
            let _ = ui.tx.send(Ev::Notice(note.clone()));
        }
        while let Ok(message) = in_rx.recv() {
            match message {
                In::Submit(text) => {
                    let result = chat.send(&text, &mut ui).map_err(|e| e.to_string());
                    let _ = ui.tx.send(Ev::Done(result));
                }
                In::Clear => chat.clear(),
                In::SetModel(name) => {
                    let active = chat.set_model(&name);
                    ui.info(&format!("model: {active}"));
                    ui.model(&active);
                }
                In::SetAutoApprove(on) => {
                    chat.set_auto_approve(on);
                    ui.info(&format!(
                        "auto-approve: {}",
                        if on { "on" } else { "off" }
                    ));
                    ui.auto_approve(on);
                }
                In::Compact(focus) => {
                    let result = chat.compact(&focus, &mut ui).map_err(|e| e.to_string());
                    let _ = ui.tx.send(Ev::Done(result));
                }
                In::Models(arg) => {
                    let text = chat.models_command(&arg, &mut ui);
                    ui.info(&text);
                }
                In::Provider(arg) => {
                    let text = chat.provider_command(&arg);
                    ui.info(&text);
                    ui.model(chat.model_name());
                }
                In::Status => ui.info(&chat.status()),
                In::Mcp => ui.info(&chat.mcp_summary()),
                In::Skills => ui.info(&chat.skills_summary()),
                In::Sessions => ui.info(&crate::session::summary(10)),
                In::TodoAdd(task) => {
                    todos.push(task);
                    ui.info(&commands::todo_list_text(&todos));
                }
                In::TodoList => ui.info(&commands::todo_list_text(&todos)),
                In::TodoClear => {
                    let count = todos.len();
                    todos.clear();
                    ui.info(&format!("todos cleared ({count})"));
                }
            }
        }
    });

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let mut app = App::new(&cfg);
    let result = event_loop(&mut terminal, &mut app, &ev_rx, &in_tx);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    result
}

fn confirm_key(code: KeyCode) -> Option<Decision> {
    match code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => Some(Decision::Allow),
        KeyCode::Char('a' | 'A') => Some(Decision::AlwaysAllow),
        KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(Decision::Deny),
        _ => None,
    }
}

fn answer_confirm(app: &mut App, decision: Decision) {
    if let Some((_, reply)) = app.confirm.take() {
        let _ = reply.send(decision);
        app.busy = true;
        if decision == Decision::AlwaysAllow {
            app.auto_approve = true;
        }
    }
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ev_rx: &Receiver<Ev>,
    in_tx: &Sender<In>,
) -> anyhow::Result<()> {
    let mut dirty = true;
    let mut tick = Instant::now();
    loop {
        if app.drain(ev_rx) {
            dirty = true;
        }
        if app.busy && tick.elapsed() >= Duration::from_millis(100) {
            tick = Instant::now();
            dirty = true;
        }
        if dirty {
            terminal.draw(|frame| draw(frame, app))?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                dirty = true;
                if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    return Ok(());
                }
                if app.confirm.is_some() {
                    if let Some(decision) = confirm_key(key.code) {
                        answer_confirm(app, decision);
                    }
                    continue;
                }
                if !app.handle_key(key, in_tx) {
                    return Ok(());
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    dirty = true;
                    let lines = (app.page() / 2).max(1);
                    app.scroll_up(lines);
                }
                MouseEventKind::ScrollDown => {
                    dirty = true;
                    let lines = (app.page() / 2).max(1);
                    app.scroll_down(lines);
                }
                _ => {}
            },
            Event::Resize(_, _) => dirty = true,
            _ => {}
        }
    }
}

fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    let [header, chat_area, input_area, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let mut header_text = format!(" rcode  ·  {}  ·  {}", app.model, app.base_url);
    if app.auto_approve {
        header_text.push_str("  ·  auto-approve");
    }
    if app.tokens_in + app.tokens_out > 0 {
        header_text.push_str(&format!(
            "  ·  ↑{} ↓{}",
            tokens(app.tokens_in),
            tokens(app.tokens_out)
        ));
    }
    frame.render_widget(
        Paragraph::new(header_text).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        header,
    );

    let para = Paragraph::new(app.transcript.clone()).wrap(Wrap { trim: false });
    app.total_lines = para.line_count(chat_area.width) as usize;
    app.view_height = chat_area.height as usize;
    if app.follow {
        app.scroll = app.max_scroll();
    }
    app.scroll = app.scroll.min(app.max_scroll());
    frame.render_widget(para.scroll((app.scroll, 0)), chat_area);

    let prompt = "› ";
    let prompt_width = prompt.chars().count() as u16;
    let available = input_area
        .width
        .saturating_sub(prompt_width)
        .max(1) as usize;
    let start = app
        .cursor
        .saturating_sub(available.saturating_sub(1))
        .min(app.input.len().saturating_sub(available));
    let visible: String = app
        .input
        .iter()
        .skip(start)
        .take(available)
        .copied()
        .collect();
    let input_line = Line::from(vec![
        Span::styled(prompt, Style::default().fg(Color::Cyan)),
        Span::raw(visible),
    ]);
    frame.render_widget(Paragraph::new(input_line), input_area);

    if app.confirm.is_none() {
        let offset = app.cursor.saturating_sub(start) as u16;
        let x = input_area
            .x
            .saturating_add(prompt_width)
            .saturating_add(offset)
            .min(input_area.right().saturating_sub(1));
        frame.set_cursor_position((x, input_area.y));
    }

    let (footer_text, footer_style) = if let Some((question, _)) = &app.confirm {
        (
            format!(" {question}  [y] allow  [a] always allow  [n] deny"),
            Style::default().fg(Color::Yellow),
        )
    } else if app.busy {
        let elapsed = app.started.map_or(0, |start| start.elapsed().as_secs());
        let spin = app
            .started
            .map_or(0, |start| start.elapsed().as_millis() / 100) as usize
            % SPINNER.len();
        let hint = if app.follow {
            "PgUp/PgDn or wheel scroll"
        } else {
            "Ctrl-End to follow"
        };
        (
            format!(
                " {} working… {elapsed}s  ·  {hint}  ·  Ctrl-C quit",
                SPINNER[spin]
            ),
            Style::default().fg(Color::Yellow),
        )
    } else if let Some(text) = app.command_footer() {
        (text, Style::default().fg(Color::DarkGray))
    } else if !app.follow {
        (
            " PgDn or Ctrl-End to follow  ·  /help  ·  Ctrl-C quit".to_string(),
            Style::default().fg(Color::DarkGray),
        )
    } else {
        (
            " Enter send  ·  /help  ·  PgUp/PgDn or wheel scroll  ·  Ctrl-C quit".to_string(),
            Style::default().fg(Color::DarkGray),
        )
    };
    frame.render_widget(Paragraph::new(footer_text).style(footer_style), footer);
}


#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(&Config {
            model: "mock".into(),
            fallback_models: Vec::new(),
            base_url: "http://127.0.0.1/v1".into(),
            api_key: String::new(),
            max_turns: 4,
            context_tokens: 0,
            transient_retries: 0,
        })
    }

    fn typed(app: &mut App, text: &str) {
        app.input = text.chars().collect();
        app.cursor = app.input.len();
    }

    #[test]
    fn always_allow_answer_turns_auto_approve_on() {
        let mut app = app();
        let (tx, rx) = mpsc::channel();
        app.confirm = Some(("allow write?".into(), tx));
        assert_eq!(confirm_key(KeyCode::Char('y')), Some(Decision::Allow));
        assert_eq!(confirm_key(KeyCode::Char('a')), Some(Decision::AlwaysAllow));
        assert_eq!(confirm_key(KeyCode::Esc), Some(Decision::Deny));
        answer_confirm(&mut app, Decision::AlwaysAllow);
        assert!(app.auto_approve);
        assert!(app.busy);
        assert_eq!(rx.try_recv().unwrap(), Decision::AlwaysAllow);
    }

    #[test]
    fn scrolling_stops_and_resumes_follow() {
        let mut app = app();
        app.total_lines = 100;
        app.view_height = 10;
        app.scroll = app.max_scroll();
        assert!(app.follow);
        app.scroll_up(5);
        assert!(!app.follow);
        assert_eq!(app.scroll, 85);
        app.scroll_down(100);
        assert!(app.follow);
        assert_eq!(app.scroll, 90);
    }

    #[test]
    fn recalls_previous_inputs() {
        let mut app = app();
        let (tx, _rx) = mpsc::channel();
        for text in ["one", "two"] {
            typed(&mut app, text);
            assert!(app.submit(&tx));
        }
        app.history_prev();
        assert_eq!(app.input.iter().copied().collect::<String>(), "two");
        app.history_prev();
        assert_eq!(app.input.iter().copied().collect::<String>(), "one");
        app.history_next();
        assert_eq!(app.input.iter().copied().collect::<String>(), "two");
        app.history_next();
        assert!(app.input.is_empty());
    }

    #[test]
    fn help_is_local_and_clear_reaches_the_agent() {
        let mut app = app();
        let (tx, rx) = mpsc::channel();
        typed(&mut app, "/help");
        assert!(app.submit(&tx));
        assert!(rx.try_recv().is_err());
        assert!(app
            .transcript
            .iter()
            .any(|line| line
                .spans
                .iter()
                .any(|span| span.content.contains("commands:"))));

        typed(&mut app, "/clear");
        assert!(app.submit(&tx));
        assert!(matches!(rx.try_recv(), Ok(In::Clear)));
        assert!(app.history.is_empty());
        assert_eq!(app.tokens_in, 0);
    }

    #[test]
    fn editing_moves_the_cursor() {
        let mut app = app();
        typed(&mut app, "abc");
        app.backspace();
        assert_eq!(app.input.iter().copied().collect::<String>(), "ab");
        app.cursor = 0;
        app.insert('x');
        assert_eq!(app.input.iter().copied().collect::<String>(), "xab");
        app.delete();
        assert_eq!(app.input.iter().copied().collect::<String>(), "xb");
    }

    #[test]
    fn model_permissions_and_compact_reach_the_agent() {
        let mut app = app();
        let (tx, rx) = mpsc::channel();
        typed(&mut app, "/model gpt-4o");
        assert!(app.submit(&tx));
        assert!(matches!(rx.try_recv(), Ok(In::SetModel(name)) if name == "gpt-4o"));
        typed(&mut app, "/permissions auto");
        assert!(app.submit(&tx));
        assert!(matches!(rx.try_recv(), Ok(In::SetAutoApprove(true))));
        typed(&mut app, "/compact");
        assert!(app.submit(&tx));
        assert!(app.busy);
        assert!(matches!(rx.try_recv(), Ok(In::Compact(focus)) if focus.is_empty()));
    }

    #[test]
    fn tab_completes_a_command() {
        let mut app = app();
        typed(&mut app, "/he");
        app.complete_command();
        assert_eq!(app.input.iter().copied().collect::<String>(), "/help ");
    }

    #[test]
    fn unknown_command_is_reported() {
        let mut app = app();
        let (tx, rx) = mpsc::channel();
        typed(&mut app, "/nope");
        assert!(app.submit(&tx));
        assert!(rx.try_recv().is_err());
        assert!(app.transcript.iter().any(|line| line
            .spans
            .iter()
            .any(|span| span.content.contains("unknown command"))));
    }
}
