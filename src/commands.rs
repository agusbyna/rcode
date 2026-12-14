//! Slash command registry and shared helpers.
//!
//! Commands are recognized only at the start of an input line. The first word
//! after `/` is the name; the rest is the argument string.

use crate::tools;
use std::path::Path;
use std::process::Command;

pub struct Spec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub args: &'static str,
    pub summary: &'static str,
}

pub const BUILTINS: &[Spec] = &[
    Spec {
        name: "help",
        aliases: &["?"],
        args: "",
        summary: "show this help",
    },
    Spec {
        name: "clear",
        aliases: &["new", "reset"],
        args: "",
        summary: "forget the conversation",
    },
    Spec {
        name: "quit",
        aliases: &["exit"],
        args: "",
        summary: "exit rcode",
    },
    Spec {
        name: "diff",
        aliases: &[],
        args: "",
        summary: "show git status and diff",
    },
    Spec {
        name: "cost",
        aliases: &["tokens"],
        args: "",
        summary: "show token usage",
    },
    Spec {
        name: "model",
        aliases: &[],
        args: "[name|default]",
        summary: "show or switch the model",
    },
    Spec {
        name: "models",
        aliases: &[],
        args: "[number|name]",
        summary: "list provider models or switch by number",
    },
    Spec {
        name: "provider",
        aliases: &["providers"],
        args: "[list|add <name> <url> [model]|use <name>|remove <name>]",
        summary: "saved providers menu (add/switch endpoints)",
    },
    Spec {
        name: "compact",
        aliases: &[],
        args: "[focus]",
        summary: "summarize the conversation",
    },
    Spec {
        name: "permissions",
        aliases: &[],
        args: "[auto|ask]",
        summary: "show or set approval mode",
    },
    Spec {
        name: "mcp",
        aliases: &[],
        args: "",
        summary: "list MCP servers and tools",
    },
    Spec {
        name: "skills",
        aliases: &["skill"],
        args: "",
        summary: "list skills (skills/<name>/SKILL.md)",
    },
    Spec {
        name: "sessions",
        aliases: &[],
        args: "",
        summary: "list persisted sessions",
    },
    Spec {
        name: "status",
        aliases: &[],
        args: "",
        summary: "show session status",
    },
    Spec {
        name: "init",
        aliases: &[],
        args: "",
        summary: "create AGENTS.md",
    },
    Spec {
        name: "review",
        aliases: &[],
        args: "",
        summary: "review the current diff",
    },
    Spec {
        name: "todo",
        aliases: &["task"],
        args: "[add <description>|list|clear]",
        summary: "session todo list",
    },
];

pub struct Invocation<'a> {
    pub name: &'a str,
    pub args: &'a str,
}

pub fn parse_body(rest: &str) -> Option<Invocation<'_>> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim()),
        None => (rest, ""),
    };
    Some(Invocation { name, args })
}

pub fn parse(input: &str) -> Option<Invocation<'_>> {
    parse_body(input.strip_prefix('/')?)
}

pub fn find(name: &str) -> Option<&'static Spec> {
    let name = name.to_ascii_lowercase();
    BUILTINS.iter().find(|spec| {
        spec.name == name.as_str()
            || spec
                .aliases
                .iter()
                .any(|alias| *alias == name.as_str())
    })
}

pub fn match_names(prefix: &str) -> Vec<String> {
    let prefix = prefix.to_ascii_lowercase();
    let mut names: Vec<String> = BUILTINS
        .iter()
        .map(|spec| spec.name.to_string())
        .collect();
    names.retain(|name| name.to_ascii_lowercase().starts_with(prefix.as_str()));
    names.sort();
    names.dedup();
    names
}

pub fn help_text() -> String {
    let mut out = String::from("commands:\n");
    for spec in BUILTINS {
        let head = if spec.args.is_empty() {
            format!("/{}", spec.name)
        } else {
            format!("/{} {}", spec.name, spec.args)
        };
        out.push_str(&format!("  {head:<30} {}\n", spec.summary));
        if !spec.aliases.is_empty() {
            let aliases = spec
                .aliases
                .iter()
                .map(|alias| format!("/{alias}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("  {:<30} alias: {}\n", "", aliases));
        }
    }
    out.push_str("\nmodel: /model [name|default] · context: /compact [focus]\n");
    out
}

pub fn todo_list_text(todos: &[String]) -> String {
    if todos.is_empty() {
        return "todos: none".to_string();
    }
    let mut out = String::from("todos:");
    for (index, task) in todos.iter().enumerate() {
        out.push_str(&format!("\n  {}. {task}", index + 1));
    }
    out
}

/// Read-only `git status --short`, `git diff --stat`, and `git diff`.
/// Runs git directly, without the bash tool, so it needs no approval.
pub fn git_diff(root: &Path) -> String {
    let status = match git(root, &["--no-pager", "status", "--short"]) {
        Ok(text) => text,
        Err(error) => return format!("error: {error}"),
    };
    let stat = match git(root, &["--no-pager", "diff", "--stat"]) {
        Ok(text) => text,
        Err(error) => return format!("error: {error}"),
    };
    let diff = match git(root, &["--no-pager", "diff", "--no-color"]) {
        Ok(text) => text,
        Err(error) => return format!("error: {error}"),
    };
    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str("status:\n");
        out.push_str(status.trim_end());
        out.push('\n');
    }
    if !stat.trim().is_empty() {
        out.push_str("stat:\n");
        out.push_str(stat.trim_end());
        out.push('\n');
    }
    if !diff.trim().is_empty() {
        out.push_str("diff:\n");
        out.push_str(diff.trim_end());
        out.push('\n');
    }
    if out.is_empty() {
        "no changes".to_string()
    } else {
        tools::clip(out)
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args.iter().copied())
        .current_dir(root)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if error.is_empty() {
            format!("git exited with {}", output.status)
        } else {
            error
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_name_and_args() {
        let invocation = parse("/model gpt-4o-mini").unwrap();
        assert_eq!(invocation.name, "model");
        assert_eq!(invocation.args, "gpt-4o-mini");
        assert_eq!(parse("/help").unwrap().args, "");
        assert!(parse("hello").is_none());
        assert!(parse("/").is_none());
    }

    #[test]
    fn resolves_aliases() {
        assert_eq!(find("exit").unwrap().name, "quit");
        assert_eq!(find("new").unwrap().name, "clear");
        assert_eq!(find("tokens").unwrap().name, "cost");
        assert!(find("nope").is_none());
    }

    #[test]
    fn help_lists_builtins() {
        let text = help_text();
        assert!(text.starts_with("commands:"));
        assert!(text.contains("/model"));
        assert!(text.contains("/compact"));
        assert!(text.contains("/permissions"));
    }

    #[test]
    fn matches_prefixes() {
        assert_eq!(
            match_names("mo"),
            vec!["model".to_string(), "models".to_string()]
        );
        assert!(match_names("").contains(&"help".to_string()));
        assert!(match_names("zz").is_empty());
    }
}
