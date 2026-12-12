//! Skills: capability as text, not code.
//!
//! A skill is a folder with a SKILL.md: frontmatter (`name`, `description`)
//! plus instructions. At startup only the catalog (name + description) is
//! appended to the system prompt; the model reads the full file with the
//! existing `read` tool when a task matches. No new tools, no plugins.
//!
//! Locations, workspace first: `<root>/skills/<name>/SKILL.md`, then
//! `~/.rcode/skills/<name>/SKILL.md`. On a name clash the workspace wins.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_SKILLS: usize = 50;
const MAX_DESCRIPTION: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn discover(root: &Path, home: Option<&Path>) -> Vec<Skill> {
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    // Global first so workspace entries overwrite them.
    if let Some(home) = home {
        scan(&home.join(".rcode").join("skills"), &mut by_name);
    }
    scan(&root.join("skills"), &mut by_name);
    by_name.into_values().take(MAX_SKILLS).collect()
}

fn scan(dir: &Path, by_name: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path().join("SKILL.md");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let fallback = entry.file_name().to_string_lossy().into_owned();
        let (name, description) = parse(&text, &fallback);
        if name.is_empty() {
            continue;
        }
        by_name.insert(
            name.clone(),
            Skill {
                name,
                description,
                path,
            },
        );
    }
}

/// Frontmatter `name`/`description`, falling back to the folder name and
/// the first meaningful body line. Hand-rolled: no YAML dependency for
/// two fields.
fn parse(text: &str, fallback_name: &str) -> (String, String) {
    let mut name = String::new();
    let mut description = String::new();
    let mut body = text;
    if let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) {
        if let Some(end) = rest.find("\n---") {
            for line in rest[..end].lines() {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.trim().trim_matches('"').trim_matches('\'');
                match key.trim() {
                    "name" => name = value.to_string(),
                    "description" => description = value.to_string(),
                    _ => {}
                }
            }
            body = &rest[end + 4..];
        }
    }
    if name.is_empty() {
        name = fallback_name.to_string();
    }
    if description.is_empty() {
        description = body
            .lines()
            .map(|line| line.trim().trim_start_matches('#').trim())
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .to_string();
    }
    let description: String = description.chars().take(MAX_DESCRIPTION).collect();
    (name, description)
}

/// Catalog block appended to the system prompt. Empty when no skills.
pub fn catalog(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n# Skills\n\
         These skills are available. When a task matches a skill's \
         description, read its SKILL.md with the read tool first and \
         follow it. Do not read skills that do not match.\n",
    );
    for skill in skills {
        out.push_str(&format!(
            "- {}: {} ({})\n",
            skill.name,
            skill.description,
            skill.path.display()
        ));
    }
    out
}

pub fn list_text(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return "skills: none (add skills/<name>/SKILL.md in the workspace \
                or ~/.rcode/skills/<name>/SKILL.md)"
            .to_string();
    }
    let mut out = String::from("skills:");
    for skill in skills {
        out.push_str(&format!(
            "\n  {}: {} ({})",
            skill.name,
            skill.description,
            skill.path.display()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter() {
        let (name, desc) = parse(
            "---\nname: commit-rapi\ndescription: Tulis commit yang rapi\n---\n# Isi\n",
            "folder",
        );
        assert_eq!(name, "commit-rapi");
        assert_eq!(desc, "Tulis commit yang rapi");
    }

    #[test]
    fn falls_back_without_frontmatter() {
        let (name, desc) = parse("# Judul Skill\n\nIsi.\n", "folder-saya");
        assert_eq!(name, "folder-saya");
        assert_eq!(desc, "Judul Skill");
    }

    #[test]
    fn workspace_wins_over_global() {
        let base = std::env::temp_dir().join(format!(
            "rcode-skills-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let ws = base.join("ws/skills/demo");
        let home = base.join("home");
        let global = home.join(".rcode/skills/demo");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::write(
            ws.join("SKILL.md"),
            "---\nname: demo\ndescription: versi workspace\n---\n",
        )
        .unwrap();
        fs::write(
            global.join("SKILL.md"),
            "---\nname: demo\ndescription: versi global\n---\n",
        )
        .unwrap();
        let skills = discover(&base.join("ws"), Some(&home));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "versi workspace");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_catalog_is_empty() {
        assert_eq!(catalog(&[]), "");
        assert!(list_text(&[]).starts_with("skills: none"));
    }
}
