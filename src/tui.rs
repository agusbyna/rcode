//! TUI: transcript + input, agent runs on a worker thread and asks for approval.

use crate::agent::{Chat, Config, Ui};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

pub enum Ev {
    Token(String),
    ToolStart(String, String),
    ToolDone(String, String),
    Ask(String, Sender<bool>),
    Notice(String),
    Done(Result<(), String>),
}

pub enum In {
    Submit(String),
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
    fn ask(&mut self, question: &str) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(Ev::Ask(question.to_string(), reply_tx)).is_err() {
            return false;
        }
        reply_rx.recv().unwrap_or(false)
    }
}

struct App {
    transcript: String,
    input: String,
    busy: bool,
    confirm: Option<(String, Sender<bool>)>,
    follow: bool,
    scroll: u16,
    total_lines: usize,
    view_height: usize,
    model: String,
    base_url: String,
}

impl App {
    fn push(&mut self, text: &str) {
        self.transcript.push_str(text);
        self.follow = true;
    }

    fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.view_height).min(u16::MAX as usize) as u16
    }

    fn drain(&mut self, rx: &Receiver<Ev>) -> bool {
        let mut changed = false;
        for ev in rx.try_iter() {
            changed = true;
            match ev {
                Ev::Token(t) => self.push(&t),
                Ev::ToolStart(name, args) => {
                    self.push(&format!("\n\n▸ {name} {}", clip(&args, 160)));
                }
                Ev::ToolDone(name, out) => {
                    let first = out.lines().next().unwrap_or("");
                    let lines = out.lines().count();
                    let more = if lines > 1 {
                        format!(" (+{} lines)", lines - 1)
                    } else {
                        String::new()
                    };
                    self.push(&format!("\n  ↳ {name}: {}{more}\n", clip(first, 200)));
                }
                Ev::Ask(question, reply) => {
                    self.push(&format!("\n\n? {question}\n"));
                    self.confirm = Some((question, reply));
                }
                Ev::Notice(text) => {
                    self.push(&format!("\n[mcp] {text}\n"));
                }
                Ev::Done(result) => {
                    self.busy = false;
                    match result {
                        Ok(()) => self.push("\n"),
                        Err(e) => self.push(&format!("\n[error] {e}\n")),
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

pub fn run(cfg: Config) -> anyhow::Result<()> {
    let (ev_tx, ev_rx) = mpsc::channel::<Ev>();
    let (in_tx, in_rx) = mpsc::channel::<In>();
    let (cfg_worker, tx_worker) = (cfg.clone(), ev_tx.clone());
    std::thread::spawn(move || {
        let mut chat = Chat::new(cfg_worker, std::env::current_dir().unwrap_or_default());
        let mut ui = TuiUi { tx: tx_worker };
        for note in chat.notes() {
            let _ = ui.tx.send(Ev::Notice(note.clone()));
        }
        while let Ok(In::Submit(text)) = in_rx.recv() {
            let result = chat.send(&text, &mut ui).map_err(|e| e.to_string());
            let _ = ui.tx.send(Ev::Done(result));
        }
    });

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let mut app = App {
        transcript: format!(
            "Type a task, Enter to send. Ctrl-C quits.\n"
        ),
        input: String::new(),
        busy: false,
        confirm: None,
        follow: true,
        scroll: 0,
        total_lines: 0,
        view_height: 10,
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
    };

    let result = event_loop(&mut terminal, &mut app, &ev_rx, &in_tx);
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ev_rx: &Receiver<Ev>,
    in_tx: &Sender<In>,
) -> anyhow::Result<()> {
    let mut dirty = true;
    loop {
        if app.drain(ev_rx) {
            dirty = true;
        }
        if dirty {
            terminal.draw(|f| draw(f, app))?;
            dirty = false;
        }
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                dirty = true;
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Ok(());
                }
                if let Some((_, reply)) = app.confirm.take() {
                    let allow = matches!(key.code, KeyCode::Char('y' | 'Y'));
                    let _ = reply.send(allow);
                    app.busy = true;
                    continue;
                }
                match key.code {
                    KeyCode::Enter if !app.busy && !app.input.trim().is_empty() => {
                        let text = std::mem::take(&mut app.input);
                        app.push(&format!("\n\n› {}\n", text.trim()));
                        app.busy = true;
                        if in_tx.send(In::Submit(text)).is_err() {
                            app.busy = false;
                        }
                    }
                    KeyCode::Backspace => {
                        app.input.pop();
                    }
                    KeyCode::Char(c) => app.input.push(c),
                    KeyCode::PageUp => {
                        app.follow = false;
                        app.scroll = app.scroll.saturating_sub(app.view_height as u16);
                    }
                    KeyCode::PageDown => {
                        app.scroll = app.scroll.saturating_add(app.view_height as u16);
                        if app.scroll >= app.max_scroll() {
                            app.follow = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let [header, chat_area, input_area, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area());

    let header_text = Line::from(format!(
        " rcode  ·  {}  ·  {}",
        app.model, app.base_url
    ))
    .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
    f.render_widget(Paragraph::new(header_text), header);

    let para = Paragraph::new(app.transcript.as_str())
        .wrap(Wrap { trim: false })
        .scroll((app.scroll, 0));
    app.total_lines = para.line_count(chat_area.width) as usize;
    app.view_height = chat_area.height as usize;
    if app.follow {
        app.scroll = app.max_scroll();
    }
    f.render_widget(Paragraph::new(app.transcript.as_str()).wrap(Wrap { trim: false }).scroll((app.scroll, 0)), chat_area);

    let input = Paragraph::new(format!("› {}", app.input)).style(Style::default().fg(Color::White));
    f.render_widget(input, input_area);
    if !app.busy && app.confirm.is_none() {
        let x = input_area.x + 2 + app.input.chars().count().min(u16::MAX as usize) as u16;
        f.set_cursor_position((x.min(input_area.right().saturating_sub(1)), input_area.y));
    }

    let footer_text = if let Some((question, _)) = &app.confirm {
        format!(" {question}  [y] allow  [n] deny")
    } else if app.busy {
        " working… (Ctrl-C quits)".to_string()
    } else {
        " Enter send  ·  PgUp/PgDn scroll  ·  Ctrl-C quit".to_string()
    };
    let style = if app.confirm.is_some() {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(Paragraph::new(footer_text).style(style), footer);
}
