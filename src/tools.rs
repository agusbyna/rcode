//! Tool schemas and execution. Every tool returns text for the model, errors included.

use crate::agent::{Decision, Ui};
use globset::{Glob, GlobSetBuilder};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tool output longer than this is cut from the middle: the start and the end
/// stay, since errors and exit status usually come last.
const MAX_OUTPUT: usize = 12_000;
const HEAD_CHARS: usize = 8_000;
const TAIL_CHARS: usize = 4_000;
/// A grep hit keeps at most this many characters of its line.
const MAX_MATCH_CHARS: usize = 200;

pub fn specs() -> Value {
    json!([
        {"type":"function","function":{"name":"bash","description":"Run a shell command in the workspace. Returns stdout+stderr.","parameters":{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer","description":"seconds before the command is killed, default 120, max 600"}},"required":["command"]}}},
        {"type":"function","function":{"name":"read","description":"Read a text file with line numbers.","parameters":{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","description":"1-based first line"},"limit":{"type":"integer","description":"max lines, default 200"}},"required":["path"]}}},
        {"type":"function","function":{"name":"write","description":"Create or overwrite a file.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}},
        {"type":"function","function":{"name":"edit","description":"Replace an exact string in a file. Fails if the old string is absent, or matches more than once unless replace_all is true.","parameters":{"type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"}},"required":["path","old_string","new_string"]}}},
        {"type":"function","function":{"name":"glob","description":"Find files by glob pattern, e.g. 'src/**/*.rs'. Searches the workspace unless 'path' names another directory (absolute, or relative to the workspace).","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","description":"directory to search in; default: workspace root"}},"required":["pattern"]}}},
        {"type":"function","function":{"name":"grep","description":"Search file contents with a regex. Searches the workspace unless 'path' names another directory or a single file (absolute, or relative to the workspace).","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","description":"directory or file to search; default: workspace root"},"glob":{"type":"string"},"case_insensitive":{"type":"boolean"}},"required":["pattern"]}}},
        {"type":"function","function":{"name":"tree","description":"Show directory tree structure. Parameters: path (directory to start from), depth (max depth, optional, default 3).","parameters":{"type":"object","properties":{"path":{"type":"string"},"depth":{"type":"integer"}},"required":["path"]}}}
    ])
}

fn is_mutating(name: &str) -> bool {
    matches!(name, "bash" | "write" | "edit")
}

pub fn clip(text: String) -> String {
    let total = text.chars().count();
    if total <= MAX_OUTPUT {
        return text;
    }
    let head: String = text.chars().take(HEAD_CHARS).collect();
    let tail: String = text.chars().skip(total - TAIL_CHARS).collect();
    let omitted = total - HEAD_CHARS - TAIL_CHARS;
    format!("{head}\n[... {omitted} chars omitted ...]\n{tail}")
}

fn clip_line(line: &str) -> String {
    if line.chars().count() <= MAX_MATCH_CHARS {
        return line.to_string();
    }
    let cut: String = line.chars().take(MAX_MATCH_CHARS).collect();
    format!("{cut}…")
}

fn arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

fn resolve(root: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

pub fn exec(
    name: &str,
    args: &Value,
    root: &Path,
    ui: &mut dyn Ui,
    auto_approve: &mut bool,
) -> String {
    let preview = args.to_string();
    ui.tool_start(name, &preview);
    if is_mutating(name) && !*auto_approve {
        match ui.ask(&format!("allow {name}? {preview}")) {
            Decision::Deny => {
                let denied = format!("tool '{name}' denied by user");
                ui.tool_done(name, &denied);
                return denied;
            }
            Decision::AlwaysAllow => {
                *auto_approve = true;
                ui.auto_approve(true);
            }
            Decision::Allow => {}
        }
    }
    let result = clip(run(name, args, root));
    ui.tool_done(name, &result);
    result
}

fn run(name: &str, args: &Value, root: &Path) -> String {
    match name {
        "bash" => bash(arg(args, "command"), args, root),
        "read" => read(arg(args, "path"), args, root),
        "write" => write(arg(args, "path"), arg(args, "content"), root),
        "edit" => edit(arg(args, "path"), args, root),
        "glob" => glob(args, root),
        "grep" => grep(args, root),
        "tree" => tree(args, root),
        other => format!("unknown tool '{other}'"),
    }
}

fn bash(command: &str, args: &Value, root: &Path) -> String {
    if command.trim().is_empty() {
        return "error: empty command".into();
    }
    let secs = args
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(120)
        .clamp(1, 600);
    let mut child = match Command::new("bash")
        .arg("-lc")
        .arg(command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_buf = Arc::new(Mutex::new(String::new()));
    let err_buf = Arc::new(Mutex::new(String::new()));
    let (out_tx, out_rx) = mpsc::channel::<String>();
    let (err_tx, err_rx) = mpsc::channel::<String>();
    {
        let buf = Arc::clone(&out_buf);
        std::thread::spawn(move || {
            let text = read_capped(stdout);
            if let Ok(mut slot) = buf.lock() {
                *slot = text.clone();
            }
            let _ = out_tx.send(text);
        });
    }
    {
        let buf = Arc::clone(&err_buf);
        std::thread::spawn(move || {
            let text = read_capped(stderr);
            if let Ok(mut slot) = buf.lock() {
                *slot = text.clone();
            }
            let _ = err_tx.send(text);
        });
    }

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => return format!("error: {e}"),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // A killed shell can leave grandchildren holding the pipes open. Never block
    // on the readers: take whatever they buffered by the deadline instead.
    let mut text = String::new();
    let out = reader_output(out_rx, &out_buf);
    let err = reader_output(err_rx, &err_buf);
    if !out.is_empty() {
        text.push_str(&out);
    }
    if !err.is_empty() {
        text.push_str(&format!("\n[stderr]\n{err}"));
    }
    if timed_out {
        text.push_str(&format!("\n[timed out after {secs}s]"));
    } else if let Some(status) = status {
        if !status.success() {
            text.push_str(&format!("\n[exit {}]", status.code().unwrap_or(-1)));
        }
    }
    if text.trim().is_empty() {
        text = "[no output]".into();
    }
    text
}

fn read_capped(mut reader: impl Read) -> String {
    const CAP: usize = 64 * 1024;
    let mut stored = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stored.len() < CAP {
                    let take = (CAP - stored.len()).min(n);
                    stored.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&stored).into_owned()
}

fn reader_output(rx: mpsc::Receiver<String>, buf: &Arc<Mutex<String>>) -> String {
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(text) => text,
        Err(_) => buf.lock().map(|guard| (*guard).clone()).unwrap_or_default(),
    }
}

fn read(path: &str, args: &Value, root: &Path) -> String {
    let p = resolve(root, path);
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
    // File::open succeeds on a directory under Linux, but every read then
    // fails with EISDIR -- and Lines keeps yielding that error forever, so
    // skipping errors here spun the CPU in an infinite loop.
    match fs::metadata(&p) {
        Ok(m) if m.is_dir() => {
            return format!("error: {} is a directory, not a file", p.display());
        }
        Ok(_) => {}
        Err(e) => return format!("error: {e}"),
    }
    let file = match fs::File::open(&p) {
        Ok(f) => f,
        Err(e) => return format!("error: {e}"),
    };
    let mut out = String::new();
    let mut total = 0usize;
    for (idx, line) in BufReader::new(file).lines().enumerate() {
        let idx = idx + 1;
        let Ok(line) = line else { break };
        total = idx;
        if idx < offset {
            continue;
        }
        if idx >= offset + limit {
            out.push_str(&format!("[... line {idx} onward not shown]\n"));
            break;
        }
        out.push_str(&format!("{idx:>6}\t{line}\n"));
    }
    if total == 0 {
        return "[empty file]".into();
    }
    out
}

fn write(path: &str, content: &str, root: &Path) -> String {
    let p = resolve(root, path);
    if let Some(parent) = p.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return format!("error: {e}");
        }
    }
    match fs::write(&p, content) {
        Ok(()) => format!("wrote {} bytes to {}", content.len(), p.display()),
        Err(e) => format!("error: {e}"),
    }
}

fn edit(path: &str, args: &Value, root: &Path) -> String {
    let p = resolve(root, path);
    let old = arg(args, "old_string");
    let new = arg(args, "new_string");
    let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
    if old.is_empty() {
        return "error: old_string is empty".into();
    }
    let text = match fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) => return format!("error: {e}"),
    };
    let count = text.matches(old).count();
    if count == 0 {
        return "error: old_string not found".into();
    }
    if count > 1 && !replace_all {
        return format!("error: old_string matches {count} times; add context or set replace_all");
    }
    let updated = if replace_all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    match fs::write(&p, updated) {
        Ok(()) => format!("replaced {count} occurrence(s) in {}", p.display()),
        Err(e) => format!("error: {e}"),
    }
}

/// Cap on files walked per glob/grep, so pointing either at a huge tree
/// (home, node_modules) returns a truncated answer instead of hanging.
const MAX_SCANNED_FILES: usize = 20_000;

/// The directory (or single file) a glob/grep should search: the optional
/// `path` argument resolved against the workspace, else the workspace.
/// A missing path is an error, never a silent "no matches" -- models used
/// to pass `path` before it existed and were misled by empty results.
fn search_root(args: &Value, root: &Path) -> Result<PathBuf, String> {
    let p = arg(args, "path");
    if p.is_empty() {
        return Ok(root.to_path_buf());
    }
    let resolved = resolve(root, p);
    if resolved.exists() {
        Ok(resolved)
    } else {
        Err(format!("error: path does not exist: {}", resolved.display()))
    }
}

/// Path relative to `base`; when `path` IS `base` (single-file search),
/// fall back to the file name so matching/output are never empty.
fn rel_to(path: &Path, base: &Path) -> PathBuf {
    match path.strip_prefix(base) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_path_buf(),
        _ => path
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf()),
    }
}

/// Workspace-relative when inside it, absolute otherwise -- a hit outside
/// the workspace must not look like a workspace file.
fn display_path(path: &Path, workspace: &Path) -> String {
    match path.strip_prefix(workspace) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.display().to_string(),
        _ => path.display().to_string(),
    }
}

fn glob(args: &Value, root: &Path) -> String {
    let pattern = arg(args, "pattern");
    let glob = match Glob::new(pattern) {
        Ok(g) => g.compile_matcher(),
        Err(e) => return format!("error: invalid glob: {e}"),
    };
    let search = match search_root(args, root) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut found = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for entry in WalkBuilder::new(&search).hidden(false).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        scanned += 1;
        if scanned > MAX_SCANNED_FILES {
            truncated = true;
            break;
        }
        if glob.is_match(rel_to(entry.path(), &search)) {
            found.push(display_path(entry.path(), root));
            if found.len() >= 200 {
                truncated = true;
                break;
            }
        }
    }
    found.sort();
    if truncated {
        found.push("[... truncated]".into());
    }
    if found.is_empty() {
        "no files matched".into()
    } else {
        found.join("\n")
    }
}

fn grep(args: &Value, root: &Path) -> String {
    let pattern = arg(args, "pattern");
    let glob = arg(args, "glob");
    let insensitive = args.get("case_insensitive").and_then(Value::as_bool).unwrap_or(false);
    let re = match RegexBuilder::new(pattern).case_insensitive(insensitive).build() {
        Ok(r) => r,
        Err(e) => return format!("error: invalid regex: {e}"),
    };
    // No glob argument means no filter. An empty GlobSet matches nothing,
    // so building one unconditionally made every unfiltered grep return
    // "no matches".
    let filter = if glob.is_empty() {
        None
    } else {
        let mut builder = GlobSetBuilder::new();
        match Glob::new(glob) {
            Ok(g) => {
                builder.add(g);
            }
            Err(e) => return format!("error: invalid glob: {e}"),
        }
        match builder.build() {
            Ok(f) => Some(f),
            Err(e) => return format!("error: invalid glob: {e}"),
        }
    };
    let search = match search_root(args, root) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let mut out = String::new();
    let mut hits = 0usize;
    let mut scanned = 0usize;
    for entry in WalkBuilder::new(&search).hidden(false).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        scanned += 1;
        if scanned > MAX_SCANNED_FILES {
            out.push_str("[... truncated: too many files]\n");
            break;
        }
        let path = entry.path();
        if let Some(f) = &filter {
            if !f.is_match(rel_to(path, &search)) {
                continue;
            }
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.len() > 2_000_000 || bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            if re.is_match(line) {
                out.push_str(&format!(
                    "{}:{}: {}\n",
                    display_path(path, root),
                    idx + 1,
                    clip_line(line.trim_end())
                ));
                hits += 1;
                if hits >= 200 {
                    out.push_str("[... truncated at 200 matches]\n");
                    return out;
                }
            }
        }
    }
    if out.is_empty() {
        "no matches".into()
    } else {
        out
    }
}


/// Directory tree, directories first, hidden entries skipped, capped so a
/// huge workspace cannot flood the model. `depth` defaults to 3, max 10.
fn tree(args: &Value, root: &Path) -> String {
    let path = arg(args, "path");
    let depth = args
        .get("depth")
        .and_then(Value::as_i64)
        .unwrap_or(3)
        .clamp(1, 10) as usize;
    let start = resolve(root, if path.is_empty() { "." } else { path });
    if !start.exists() {
        return format!("error: path '{path}' does not exist");
    }
    if !start.is_dir() {
        return format!("error: path '{path}' is not a directory");
    }
    let label = if path.is_empty() || path == "." { ".".to_string() } else { display_path(&start, root) };
    let mut out = format!("{label}/\n");
    let mut shown = 0usize;
    fn walk(dir: &Path, depth: usize, max: usize, prefix: &str, out: &mut String, shown: &mut usize) {
        if depth > max || *shown >= 500 {
            return;
        }
        let mut entries: Vec<_> = match fs::read_dir(dir) {
            Ok(rd) => rd.flatten().filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                !n.starts_with('.') && n != "target"
            }).collect(),
            Err(_) => return,
        };
        entries.sort_by(|a, b| {
            let ad = a.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let bd = b.file_type().map(|t| t.is_dir()).unwrap_or(false);
            bd.cmp(&ad).then_with(|| a.file_name().cmp(&b.file_name()))
        });
        let last = entries.len().saturating_sub(1);
        for (i, e) in entries.iter().enumerate() {
            if *shown >= 500 {
                out.push_str("[... truncated at 500 entries]\n");
                return;
            }
            *shown += 1;
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let branch = if i == last { "└── " } else { "├── " };
            out.push_str(&format!("{prefix}{branch}{}{}\n",
                e.file_name().to_string_lossy(), if is_dir { "/" } else { "" }));
            if is_dir {
                let next = format!("{prefix}{}", if i == last { "    " } else { "│   " });
                walk(&e.path(), depth + 1, max, &next, out, shown);
            }
        }
    }
    walk(&start, 1, depth, "", &mut out, &mut shown);
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rcode-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn edit_requires_unique_match() {
        let dir = tempdir();
        let file = dir.join("a.txt");
        fs::write(&file, "x x").unwrap();
        let dup = edit("a.txt", &json!({"old_string":"x","new_string":"y"}), &dir);
        assert!(dup.contains("matches 2 times"), "{dup}");
        let all = edit(
            "a.txt",
            &json!({"old_string":"x","new_string":"y","replace_all":true}),
            &dir,
        );
        assert!(all.contains("2 occurrence"), "{all}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "y y");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_directory_errors_instead_of_looping() {
        let dir = tempdir();
        fs::create_dir_all(dir.join("sub")).unwrap();
        let out = read("sub", &json!({}), &dir);
        assert!(out.contains("is a directory"), "{out}");
        let missing = read("nope.txt", &json!({}), &dir);
        assert!(missing.starts_with("error:"), "{missing}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_and_grep_find_files() {
        let dir = tempdir();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "fn hello() {}\n").unwrap();
        let g = glob(&json!({"pattern":"src/**/*.rs"}), &dir);
        assert!(g.contains("src/lib.rs"), "glob returned: {g:?}");
        let hit = grep(&json!({"pattern":"hello","glob":"*.rs"}), &dir);
        assert!(hit.contains("src/lib.rs:1"), "{hit}");
        // No glob filter must still match (empty GlobSet matches nothing).
        let hit = grep(&json!({"pattern":"hello"}), &dir);
        assert!(hit.contains("src/lib.rs:1"), "{hit}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_and_grep_honor_path() {
        let dir = tempdir();
        let outside = tempdir();
        fs::write(dir.join("a.txt"), "needle in workspace\n").unwrap();
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("sub/b.txt"), "needle outside\n").unwrap();
        let outside_s = outside.display().to_string();

        // Absolute path outside the workspace: found, shown absolute.
        let hit = grep(&json!({"pattern":"needle","path":outside_s}), &dir);
        assert!(hit.contains("b.txt:1"), "{hit}");
        assert!(hit.contains(&outside_s), "hit should be absolute: {hit}");
        assert!(!hit.contains("a.txt"), "{hit}");
        let g = glob(&json!({"pattern":"**/*.txt","path":outside_s}), &dir);
        assert!(g.contains("sub/b.txt"), "{g}");
        assert!(!g.contains("a.txt"), "{g}");

        // Relative path resolves against the workspace.
        fs::create_dir_all(dir.join("inner")).unwrap();
        fs::write(dir.join("inner/c.txt"), "needle inner\n").unwrap();
        let hit = grep(&json!({"pattern":"needle","path":"inner"}), &dir);
        assert!(hit.contains("inner/c.txt:1"), "{hit}");
        assert!(!hit.contains("a.txt"), "{hit}");

        // A single file as path searches just that file.
        let file_s = outside.join("sub/b.txt").display().to_string();
        let hit = grep(&json!({"pattern":"needle","path":file_s}), &dir);
        assert!(hit.contains("b.txt:1"), "{hit}");

        // Missing path errors loudly instead of "no matches".
        let hit = grep(&json!({"pattern":"x","path":"/no/such/dir"}), &dir);
        assert!(hit.starts_with("error: path does not exist"), "{hit}");
        let g = glob(&json!({"pattern":"*.txt","path":"nope"}), &dir);
        assert!(g.starts_with("error: path does not exist"), "{g}");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn bash_timeout_returns_without_waiting_for_children() {
        let dir = tempdir();
        let start = Instant::now();
        let out = bash(
            "sleep 5; echo done",
            &json!({"timeout": 1}),
            &dir,
        );
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
        assert!(out.contains("timed out after 1s"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let text: String = (0..30_000).map(|i| if i % 1000 == 0 { '\n' } else { 'x' }).collect();
        let out = clip(text.clone());
        assert!(out.chars().count() < text.chars().count());
        assert!(out.contains("chars omitted"), "{}", &out[..200.min(out.len())]);
        assert!(out.starts_with(&text[..HEAD_CHARS]));
        assert!(out.ends_with(&text[text.len() - TAIL_CHARS..]));
        assert_eq!(clip("short".into()), "short");
    }

    #[test]
    fn clip_line_cuts_long_matches() {
        let long = "a".repeat(500);
        assert_eq!(clip_line(&long).chars().count(), MAX_MATCH_CHARS + 1);
        assert_eq!(clip_line("short"), "short");
    }

    #[test]
    fn specs_are_valid_json_schema_objects() {
        for spec in specs().as_array().unwrap() {
            assert_eq!(spec["type"], "function");
            assert!(spec["function"]["name"].is_string());
            assert_eq!(spec["function"]["parameters"]["type"], "object");
        }
    }

    #[test]
    fn tree_lists_dirs_first_and_respects_depth() {
        let dir = tempdir();
        fs::create_dir_all(dir.join("src/nested")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.join("src/nested/deep.rs"), "").unwrap();
        fs::write(dir.join("README.md"), "hi").unwrap();
        let out = tree(&json!({"path": ".", "depth": 2}), &dir);
        assert!(out.contains("src/"), "{out}");
        assert!(out.contains("main.rs"), "{out}");
        assert!(!out.contains("deep.rs"), "depth 2 must hide level 3 contents: {out}");
        assert!(out.find("src/").unwrap() < out.find("README.md").unwrap(), "{out}");
        assert!(tree(&json!({"path": "nope"}), &dir).starts_with("error:"));
        let _ = fs::remove_dir_all(&dir);
    }
}
