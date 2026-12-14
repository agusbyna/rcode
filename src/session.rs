//! Append-only JSONL session persistence.
//!
//! One file per session under `$RCODE_SESSION_DIR` or `~/.rcode/sessions/`:
//! a header line, then one line per message / clear / compact event.
//! Replay rebuilds the conversation (the system prompt is regenerated
//! fresh, so instructions and skills are always current).

use crate::agent::{Call, Msg};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Session {
    pub id: String,
    pub path: PathBuf,
    file: File,
}

pub fn dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RCODE_SESSION_DIR") {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".rcode/sessions"))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `YYYYMMDD-HHMMSS-<pid>` in UTC, no chrono dependency.
fn new_id() -> String {
    let secs = now_secs();
    let (days, rem) = (secs / 86400, secs % 86400);
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}-{}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        std::process::id()
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl Session {
    /// Create a fresh session file with its header.
    pub fn create(cwd: &Path, model: &str) -> anyhow::Result<Self> {
        let dir = dir().ok_or_else(|| anyhow::anyhow!("no HOME for session dir"))?;
        fs::create_dir_all(&dir)?;
        let id = new_id();
        let path = dir.join(format!("{id}.jsonl"));
        let mut session = Self {
            id,
            path: path.clone(),
            file: OpenOptions::new().create(true).append(true).open(&path)?,
        };
        session.append(&json!({
            "v": 1, "type": "session", "id": session.id,
            "cwd": cwd.display().to_string(), "model": model,
            "created": now_secs(),
        }));
        Ok(session)
    }

    /// Open an existing session file for appending (resume).
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self {
            id,
            path: path.to_path_buf(),
            file: OpenOptions::new().append(true).open(path)?,
        })
    }

    pub fn append(&mut self, value: &Value) {
        // Persistence must never break the turn; failures are silent.
        let _ = writeln!(self.file, "{value}");
        let _ = self.file.flush();
    }

    pub fn message(&mut self, msg: &Msg) {
        self.append(&json!({"type": "message", "message": msg.to_value()}));
    }
}

/// Resolve `--resume <id|path>`: a path if it contains `/`, else an id
/// (with or without `.jsonl`) inside the session dir.
pub fn resolve(spec: &str) -> anyhow::Result<PathBuf> {
    if spec.contains('/') {
        let path = PathBuf::from(spec);
        if path.is_file() {
            return Ok(path);
        }
        anyhow::bail!("session file not found: {spec}");
    }
    let dir = dir().ok_or_else(|| anyhow::anyhow!("no HOME for session dir"))?;
    let name = if spec.ends_with(".jsonl") {
        spec.to_string()
    } else {
        format!("{spec}.jsonl")
    };
    let path = dir.join(name);
    if path.is_file() {
        Ok(path)
    } else {
        anyhow::bail!("session not found: {spec} (in {})", dir.display());
    }
}

/// Newest session whose header cwd matches, for `--continue`.
pub fn latest_for(cwd: &Path) -> Option<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    for path in list_paths() {
        if let Some(header) = read_header(&path)
            && header.get("cwd").and_then(Value::as_str) == Some(&cwd.display().to_string())
        {
            let created = header.get("created").and_then(Value::as_u64).unwrap_or(0);
            if best.as_ref().is_none_or(|(at, _)| created >= *at) {
                best = Some((created, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn list_paths() -> Vec<PathBuf> {
    let Some(dir) = dir() else { return Vec::new() };
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths
}

fn read_header(path: &Path) -> Option<Value> {
    let file = File::open(path).ok()?;
    let mut lines = BufReader::new(file).lines();
    serde_json::from_str(&lines.next()?.ok()?).ok()
}

/// Replay a session file into messages (system prompt excluded).
pub fn replay(path: &Path) -> anyhow::Result<Vec<Msg>> {
    let file = File::open(path)?;
    let mut history: Vec<Msg> = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue; // tolerate a torn last line
        };
        match value.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(msg) = value.get("message").and_then(Msg::from_value) {
                    history.push(msg);
                }
            }
            Some("clear") => history.clear(),
            Some("compact") => {
                if let Some(summary) = value.get("summary").and_then(Value::as_str) {
                    history.clear();
                    history.push(Msg::User(format!(
                        "Summary of the conversation so far:\n\n{summary}"
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(history)
}

/// One line per recent session, newest first.
pub fn summary(limit: usize) -> String {
    let mut rows: Vec<(u64, String)> = Vec::new();
    for path in list_paths() {
        let Some(header) = read_header(&path) else {
            continue;
        };
        let created = header.get("created").and_then(Value::as_u64).unwrap_or(0);
        let id = header
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cwd = header.get("cwd").and_then(Value::as_str).unwrap_or("?");
        let messages = replay(&path).map(|h| h.len()).unwrap_or(0);
        rows.push((created, format!("  {id}  {messages} msgs  {cwd}")));
    }
    if rows.is_empty() {
        return "sessions: none".to_string();
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = String::from("sessions (newest first):");
    for (_, row) in rows.into_iter().take(limit) {
        out.push('\n');
        out.push_str(&row);
    }
    out.push_str("\nresume with: rcode --resume <id>   (or --continue for this directory)");
    out
}

impl Msg {
    pub fn to_value(&self) -> Value {
        match self {
            Msg::User(text) => json!({"role": "user", "content": text}),
            Msg::Assistant { content, calls } => {
                let calls: Vec<Value> = calls
                    .iter()
                    .map(|c| json!({"id": c.id, "name": c.name, "arguments": c.arguments}))
                    .collect();
                json!({"role": "assistant", "content": content, "calls": calls})
            }
            Msg::Tool { id, content } => {
                json!({"role": "tool", "tool_call_id": id, "content": content})
            }
        }
    }

    pub fn from_value(value: &Value) -> Option<Msg> {
        let content = value
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match value.get("role").and_then(Value::as_str)? {
            "user" => Some(Msg::User(content)),
            "assistant" => {
                let calls = value
                    .get("calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .filter_map(|c| {
                                Some(Call {
                                    id: c.get("id")?.as_str()?.to_string(),
                                    name: c.get("name")?.as_str()?.to_string(),
                                    arguments: c
                                        .get("arguments")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(Msg::Assistant { content, calls })
            }
            "tool" => Some(Msg::Tool {
                id: value.get("tool_call_id")?.as_str()?.to_string(),
                content,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_round_trip() {
        let msgs = vec![
            Msg::User("halo".into()),
            Msg::Assistant {
                content: "ok".into(),
                calls: vec![Call {
                    id: "1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
            },
            Msg::Tool {
                id: "1".into(),
                content: "isi".into(),
            },
        ];
        for msg in &msgs {
            let back = Msg::from_value(&msg.to_value()).expect("round trip");
            assert_eq!(back.to_value(), msg.to_value());
        }
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20799), (2026, 12, 12));
    }
}
