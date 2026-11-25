//! Local skill discovery for Antigravity (`agy`), used to cross-classify ACP
//! `availableCommands` entries that carry no wire kind metadata.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const WORKSPACE_SKILL_DIRS: &[&str] = &[
    ".agents/skills",
    ".agent/skills",
    "_agents/skills",
    "_agent/skills",
];

const GLOBAL_SKILL_DIRS: &[&str] = &[
    ".agents/skills",
    ".gemini/config/skills",
    ".gemini/antigravity-cli/builtin/skills",
];

pub fn discover_skill_names(cwd: &Path) -> HashSet<String> {
    let mut names = HashSet::new();
    for root in skill_roots(cwd) {
        scan_skill_root(&root, &mut names);
    }
    names
}

fn skill_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        for rel in GLOBAL_SKILL_DIRS {
            roots.push(home.join(rel));
        }
    }
    let repo_depth = cwd.ancestors().position(|dir| dir.join(".git").exists());
    for ancestor in cwd.ancestors().take(repo_depth.map_or(1, |idx| idx + 1)) {
        for rel in WORKSPACE_SKILL_DIRS {
            roots.push(ancestor.join(rel));
        }
    }
    roots
}

fn home_dir() -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn scan_skill_root(root: &Path, out: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let skill_md = dir.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let fallback = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = skill_name(&skill_md, &fallback) {
            out.insert(name);
        }
    }
}

fn skill_name(skill_md: &Path, fallback: &str) -> Option<String> {
    let frontmatter = std::fs::read_to_string(skill_md)
        .ok()
        .and_then(|text| parse_frontmatter_name(&text));
    let raw = frontmatter.as_deref().unwrap_or(fallback);
    let cleaned = raw.trim().trim_start_matches(['/', '$']);
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

fn parse_frontmatter_name(content: &str) -> Option<String> {
    let mut lines = content.lines();
    let first = lines.next()?.trim_start_matches('\u{feff}').trim();
    if first != "---" {
        return None;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            break;
        }
        if let Some(rest) = line.strip_prefix("name:") {
            let value = unquote(rest.trim());
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_name_and_falls_back_to_directory_name() {
        assert_eq!(
            parse_frontmatter_name("---\nname: antigravity-guide\ndescription: x\n---\nbody"),
            Some("antigravity-guide".into())
        );
        assert_eq!(
            parse_frontmatter_name("\u{feff}---\nname: \"quoted-skill\"\n---\n"),
            Some("quoted-skill".into())
        );
        assert_eq!(parse_frontmatter_name("# no frontmatter\n"), None);
    }

    #[test]
    fn discovers_workspace_ancestors_up_to_git_root_and_frontmatter_override() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(repo.join(".agents/skills/root-skill")).unwrap();
        std::fs::write(
            repo.join(".agents/skills/root-skill/SKILL.md"),
            "---\nname: root-skill\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(nested.join(".agent/skills/renamed_dir")).unwrap();
        std::fs::write(
            nested.join(".agent/skills/renamed_dir/SKILL.md"),
            "---\nname: custom-name\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/outside-repo")).unwrap();
        std::fs::write(
            dir.path().join(".agents/skills/outside-repo/SKILL.md"),
            "# plain\n",
        )
        .unwrap();

        let mut names = HashSet::new();
        let repo_depth = nested.ancestors().position(|d| d.join(".git").exists());
        for ancestor in nested.ancestors().take(repo_depth.map_or(1, |i| i + 1)) {
            for rel in WORKSPACE_SKILL_DIRS {
                scan_skill_root(&ancestor.join(rel), &mut names);
            }
        }
        assert!(names.contains("root-skill"), "{names:?}");
        assert!(names.contains("custom-name"), "{names:?}");
        assert!(!names.contains("outside-repo"), "{names:?}");
    }
}
