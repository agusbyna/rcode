//! Saved providers: named OpenAI-compatible endpoints in
//! ~/.rcode/providers.json, managed from `rcode provider` (interactive
//! menu) or `/provider` in a session. The active provider supplies
//! base_url/model/api-key-env when flags and env vars do not. API keys
//! themselves are never stored; only the env var name that holds one.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub providers: Vec<Provider>,
}

pub fn store_path() -> PathBuf {
    if let Ok(p) = std::env::var("RCODE_PROVIDER_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".rcode").join("providers.json")
}

impl Store {
    pub fn load() -> Store {
        std::fs::read_to_string(store_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = store_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)? + "\n")?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    pub fn active_provider(&self) -> Option<&Provider> {
        self.active.as_deref().and_then(|n| self.get(n))
    }

    /// Insert or replace by name. Returns true if it replaced one.
    pub fn add(&mut self, provider: Provider) -> bool {
        if let Some(slot) = self.providers.iter_mut().find(|p| p.name == provider.name) {
            *slot = provider;
            true
        } else {
            self.providers.push(provider);
            false
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.providers.len();
        self.providers.retain(|p| p.name != name);
        if self.active.as_deref() == Some(name) {
            self.active = None;
        }
        self.providers.len() != before
    }

    pub fn list_text(&self) -> String {
        if self.providers.is_empty() {
            return "no saved providers — add one with `rcode provider` \
                    or /provider add <name> <base-url> [model]"
                .into();
        }
        let mut out = String::from("providers:\n");
        for (i, p) in self.providers.iter().enumerate() {
            let mark = if self.active.as_deref() == Some(p.name.as_str()) {
                "*"
            } else {
                " "
            };
            out.push_str(&format!(
                " {mark} {}. {}  {}{}\n",
                i + 1,
                p.name,
                p.base_url,
                p.model.as_deref().map(|m| format!("  model={m}")).unwrap_or_default(),
            ));
        }
        out.push_str("(* = active; /provider use <name> to switch)");
        out
    }
}

impl Provider {
    pub fn api_key(&self) -> String {
        self.api_key_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .unwrap_or_default()
    }
}

fn prompt(label: &str) -> String {
    print!("{label}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

fn opt(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// Interactive menu: `rcode provider`.
pub fn menu() -> anyhow::Result<()> {
    let mut store = Store::load();
    loop {
        println!("\n{}", store.list_text());
        println!("\n[a] add  [u <n>] use  [d <n>] delete  [q] quit");
        let choice = prompt("> ");
        let mut parts = choice.split_whitespace();
        match (parts.next().unwrap_or(""), parts.next()) {
            ("q" | "quit" | "", _) => return Ok(()),
            ("a" | "add", _) => {
                let name = prompt("name: ");
                if name.is_empty() {
                    println!("name required");
                    continue;
                }
                let base_url = prompt("base URL (e.g. https://api.openai.com/v1): ");
                if base_url.is_empty() {
                    println!("base URL required");
                    continue;
                }
                let model = opt(prompt("default model (blank = keep current): "));
                let api_key_env = opt(prompt(
                    "API key env var name (blank = none, e.g. OPENAI_API_KEY): ",
                ));
                let replaced = store.add(Provider { name: name.clone(), base_url, model, api_key_env });
                if store.active.is_none() {
                    store.active = Some(name.clone());
                }
                store.save()?;
                println!("{} provider '{name}'", if replaced { "updated" } else { "added" });
            }
            ("u" | "use", Some(n)) => match n.parse::<usize>().ok().and_then(|i| store.providers.get(i - 1)) {
                Some(p) => {
                    store.active = Some(p.name.clone());
                    store.save()?;
                    println!("active provider: {}", store.active.as_deref().unwrap_or(""));
                }
                None => println!("no provider #{n}"),
            },
            ("d" | "delete" | "remove", Some(n)) => {
                match n.parse::<usize>().ok().and_then(|i| store.providers.get(i - 1)).map(|p| p.name.clone()) {
                    Some(name) => {
                        store.remove(&name);
                        store.save()?;
                        println!("deleted '{name}'");
                    }
                    None => println!("no provider #{n}"),
                }
            }
            _ => println!("unknown choice"),
        }
    }
}

/// Non-interactive subcommands: `rcode provider list|add|use|remove ...`.
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let mut store = Store::load();
    match args.first().map(String::as_str) {
        None => menu(),
        Some("list") => {
            println!("{}", store.list_text());
            Ok(())
        }
        Some("add") => {
            let (name, base_url) = match (args.get(1), args.get(2)) {
                (Some(n), Some(u)) => (n.clone(), u.clone()),
                _ => anyhow::bail!("usage: rcode provider add <name> <base-url> [model] [api-key-env]"),
            };
            let replaced = store.add(Provider {
                name: name.clone(),
                base_url,
                model: args.get(3).cloned(),
                api_key_env: args.get(4).cloned(),
            });
            if store.active.is_none() {
                store.active = Some(name.clone());
            }
            store.save()?;
            println!("{} provider '{name}'", if replaced { "updated" } else { "added" });
            Ok(())
        }
        Some("use") => {
            let name = args.get(1).ok_or_else(|| anyhow::anyhow!("usage: rcode provider use <name>"))?;
            if store.get(name).is_none() {
                anyhow::bail!("no provider named '{name}'");
            }
            store.active = Some(name.clone());
            store.save()?;
            println!("active provider: {name}");
            Ok(())
        }
        Some("remove" | "delete") => {
            let name = args.get(1).ok_or_else(|| anyhow::anyhow!("usage: rcode provider remove <name>"))?;
            if !store.remove(name) {
                anyhow::bail!("no provider named '{name}'");
            }
            store.save()?;
            println!("deleted '{name}'");
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown provider subcommand '{other}' (list|add|use|remove)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_replace_remove_active() {
        let mut s = Store::default();
        assert!(!s.add(Provider { name: "local".into(), base_url: "http://x/v1".into(), model: None, api_key_env: None }));
        s.active = Some("local".into());
        assert!(s.add(Provider { name: "local".into(), base_url: "http://y/v1".into(), model: Some("m".into()), api_key_env: None }));
        assert_eq!(s.active_provider().unwrap().base_url, "http://y/v1");
        assert!(s.remove("local"));
        assert!(s.active.is_none());
        assert!(!s.remove("local"));
    }
}
