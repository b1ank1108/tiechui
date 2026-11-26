//! Local skill discovery for Antigravity (`agy`), used to cross-classify ACP
//! `availableCommands` entries that carry no wire kind metadata.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_SKILL_FRONTMATTER_BYTES: u64 = 64 * 1024;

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
        if !is_regular_non_symlink(&skill_md) {
            continue;
        }
        let fallback = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = skill_name(&skill_md, &fallback) {
            out.insert(name);
        }
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file())
        .unwrap_or(false)
}

#[cfg(unix)]
fn open_regular_nonblocking(path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().ok()?.file_type().is_file().then_some(file)
}

#[cfg(not(unix))]
fn open_regular_nonblocking(path: &Path) -> Option<File> {
    if !is_regular_non_symlink(path) {
        return None;
    }
    let file = File::open(path).ok()?;
    file.metadata().ok()?.file_type().is_file().then_some(file)
}

fn read_bounded_frontmatter(path: &Path) -> Option<String> {
    let file = open_regular_nonblocking(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_SKILL_FRONTMATTER_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn skill_name(skill_md: &Path, fallback: &str) -> Option<String> {
    let frontmatter =
        read_bounded_frontmatter(skill_md).and_then(|text| parse_frontmatter_name(&text));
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

    #[test]
    fn skips_symlinks_and_fifos_and_caps_large_skill_files() {
        let dir = tempfile::tempdir().unwrap();
        let skills_dir = dir.path().join(".agents/skills");
        std::fs::create_dir_all(skills_dir.join("huge-skill")).unwrap();
        let mut huge = String::from("---\nname: capped-skill\n---\n");
        huge.push_str(&"x".repeat(256 * 1024));
        std::fs::write(skills_dir.join("huge-skill/SKILL.md"), huge).unwrap();

        let target = dir.path().join("external.md");
        std::fs::write(&target, "---\nname: symlinked\n---\n").unwrap();
        std::fs::create_dir_all(skills_dir.join("link-skill")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, skills_dir.join("link-skill/SKILL.md")).unwrap();
            std::fs::create_dir_all(skills_dir.join("fifo-skill")).unwrap();
            let fifo_c = std::ffi::CString::new(
                skills_dir
                    .join("fifo-skill/SKILL.md")
                    .to_str()
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        }

        let mut names = HashSet::new();
        scan_skill_root(&skills_dir, &mut names);
        assert!(names.contains("capped-skill"), "{names:?}");
        #[cfg(unix)]
        {
            assert!(!names.contains("symlinked"), "{names:?}");
            assert!(!names.contains("link-skill"), "{names:?}");
            assert!(!names.contains("fifo-skill"), "{names:?}");
        }
    }
}
