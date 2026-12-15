use std::path::{Component, Path, PathBuf};

use tiechui_plugin_api::PermissionAction as Action;
use unicode_normalization::UnicodeNormalization;

use crate::path::Access;
use crate::policy::Rule;

const DIRECTORIES: [&str; 8] = [
    ".git", ".agents", ".claude", ".codex", ".tiechui", ".husky", ".vscode", ".idea",
];
const FILES: [&str; 13] = [
    ".gitconfig",
    ".gitmodules",
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".zlogin",
    ".profile",
    ".mcp.json",
    ".ripgreprc",
    ".env",
];
const INTERPRETERS: [&str; 21] = [
    "python", "python3", "node", "deno", "tsx", "ruby", "perl", "php", "lua", "npx", "bunx",
    "bash", "sh", "zsh", "fish", "ssh", "eval", "exec", "env", "xargs", "sudo",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NormalizedPath {
    prefix: Option<String>,
    has_root: bool,
    parts: Vec<String>,
}

impl NormalizedPath {
    pub(crate) fn from_path(path: &Path) -> Self {
        let mut prefix = None;
        let mut has_root = false;
        let mut parts = Vec::new();
        for part in path.components() {
            match part {
                Component::Prefix(p) => {
                    prefix = Some(nfc_lower(&p.as_os_str().to_string_lossy()));
                }
                Component::RootDir => has_root = true,
                Component::Normal(p) => parts.push(nfc_lower(&p.to_string_lossy())),
                Component::CurDir | Component::ParentDir => {}
            }
        }
        Self {
            prefix,
            has_root,
            parts,
        }
    }

    fn strip_prefix<'a>(&'a self, base: &Self) -> Option<&'a [String]> {
        if self.has_root != base.has_root
            || self.prefix != base.prefix
            || self.parts.len() < base.parts.len()
        {
            return None;
        }
        (self.parts[..base.parts.len()] == base.parts[..])
            .then_some(&self.parts[base.parts.len()..])
    }
}

pub(crate) fn tiechui_homes(home: Option<&Path>, cwd: &Path) -> Vec<NormalizedPath> {
    let Some(home) = home else {
        return Vec::new();
    };
    let joined = cwd.join(home);
    let lexical = crate::path::normalize(&joined);
    let mut roots = vec![NormalizedPath::from_path(&lexical)];
    if let Ok(canonical) = crate::path::canonical(&joined) {
        let normalized = NormalizedPath::from_path(&canonical);
        if !roots.contains(&normalized) {
            roots.push(normalized);
        }
    }
    roots
}

pub(crate) fn protected(
    access: &Access,
    root: &Path,
    cwd: &Path,
    tiechui_homes: &[NormalizedPath],
) -> bool {
    if access.direction == "read" {
        return false;
    }
    let inside_root = crate::path::starts_with_verified(&access.canonical, root)
        && access
            .alt_canonical
            .as_deref()
            .is_none_or(|alt| crate::path::starts_with_verified(alt, root));
    [
        Some(access.lexical.as_path()),
        Some(access.canonical.as_path()),
        access.alt_canonical.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|candidate| matches_candidate(candidate, inside_root, root, cwd, tiechui_homes))
}

enum Scoped {
    Relative { base: NormalizedPath, rel: PathBuf },
    Unscoped,
}

fn matches_candidate(
    candidate: &Path,
    inside_root: bool,
    root: &Path,
    cwd: &Path,
    tiechui_homes: &[NormalizedPath],
) -> bool {
    let scoped = scoped(candidate, inside_root, root, cwd, tiechui_homes);
    let check_path = match &scoped {
        Scoped::Relative { rel, .. } => rel.as_path(),
        Scoped::Unscoped => candidate,
    };
    if matches(check_path) {
        return true;
    }
    if tiechui_homes.is_empty() {
        return false;
    }
    let normalized = NormalizedPath::from_path(candidate);
    tiechui_homes.iter().any(|home| {
        let isolated = matches!(
            &scoped,
            Scoped::Relative { base, .. } if is_strict_ancestor(home, base)
        );
        !isolated && matches_tiechui_home(&normalized, home)
    })
}

fn scoped(
    path: &Path,
    inside_root: bool,
    root: &Path,
    cwd: &Path,
    tiechui_homes: &[NormalizedPath],
) -> Scoped {
    if !isolatable(root, tiechui_homes) {
        return Scoped::Unscoped;
    }
    if let Some(rel) = crate::path::strip_prefix_verified(path, root) {
        return Scoped::Relative {
            base: NormalizedPath::from_path(root),
            rel,
        };
    }
    if inside_root && let Some((base, rel)) = symlinked_relative(path, root, cwd, tiechui_homes) {
        return Scoped::Relative {
            base: NormalizedPath::from_path(&base),
            rel,
        };
    }
    Scoped::Unscoped
}

fn symlinked_relative(
    path: &Path,
    root: &Path,
    cwd: &Path,
    tiechui_homes: &[NormalizedPath],
) -> Option<(PathBuf, PathBuf)> {
    let real = crate::path::canonical(cwd).ok()?;
    let cwd = crate::path::normalize(cwd);
    let cwd_rel = crate::path::strip_prefix_verified(&real, root)?;
    let lexical_root = strip_suffix(&cwd, &cwd_rel)?;
    if !crate::path::canonical(&lexical_root)
        .ok()
        .is_some_and(|resolved| {
            resolved == root || crate::path::same_path_identity(&resolved, root)
        })
        || !isolatable(&lexical_root, tiechui_homes)
    {
        return None;
    }
    let rel = crate::path::strip_prefix_verified(path, &lexical_root)?;
    Some((lexical_root, rel))
}

fn strip_suffix(path: &Path, suffix: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    for tail in suffix.components().rev() {
        if !parts
            .next_back()
            .is_some_and(|part| crate::path::component_eq_nfc(part, tail))
        {
            return None;
        }
    }
    Some(parts.as_path().to_owned())
}

fn nfc_lower(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn is_strict_ancestor(ancestor: &NormalizedPath, path: &NormalizedPath) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| !rest.is_empty())
}

fn is_tiechui_exempt(child: Option<&str>) -> bool {
    matches!(child, Some("worktrees" | "plans"))
}

fn matches_tiechui_home(candidate: &NormalizedPath, home: &NormalizedPath) -> bool {
    candidate
        .strip_prefix(home)
        .is_some_and(|rest| !is_tiechui_exempt(rest.first().map(String::as_str)))
}

fn config_git_dir(parts: &[String]) -> bool {
    parts
        .windows(2)
        .any(|pair| pair[0] == ".config" && pair[1] == "git")
}

fn tiechui_state_dir(parts: &[String]) -> bool {
    parts
        .windows(2)
        .any(|pair| pair[0] == ".tiechui" && pair[1] == "state")
}

fn isolatable(root: &Path, tiechui_homes: &[NormalizedPath]) -> bool {
    let normalized = NormalizedPath::from_path(root);
    let parts = &normalized.parts;
    !parts
        .iter()
        .any(|part| matches!(part.as_str(), ".git" | ".husky" | ".vscode" | ".idea"))
        && !config_git_dir(parts)
        && !tiechui_state_dir(parts)
        && !parts
            .last()
            .is_some_and(|last| DIRECTORIES.contains(&last.as_str()))
        && !tiechui_homes.iter().any(|home| {
            normalized
                .strip_prefix(home)
                .is_some_and(|rest| rest.is_empty() || rest[0] == "state")
        })
}

fn exempted(parent: &str, child: Option<&String>) -> bool {
    match parent {
        ".tiechui" => is_tiechui_exempt(child.map(String::as_str)),
        ".claude" | ".agents" => {
            child.is_some_and(|next| matches!(next.as_str(), "worktrees" | "plans" | "state"))
        }
        _ => false,
    }
}

fn sensitive_file(name: &str) -> bool {
    FILES.contains(&name)
        || name.starts_with(".env.")
            && !matches!(name, ".env.example" | ".env.sample" | ".env.template")
}

fn matches(path: &Path) -> bool {
    let parts = NormalizedPath::from_path(path).parts;
    let directory = parts.iter().enumerate().any(|(at, part)| {
        DIRECTORIES.contains(&part.as_str()) && !exempted(part, parts.get(at + 1))
    });
    directory || config_git_dir(&parts) || parts.last().is_some_and(|name| sensitive_file(name))
}

/// An allow rule that would let auto mode run arbitrary code without review.
pub(crate) fn broad_bash_allow(rule: &Rule) -> bool {
    if rule.action != Action::Allow {
        return false;
    }
    if rule.surface == "*" || rule.pattern == "*" {
        return true;
    }
    let mut words = rule.pattern.trim_end_matches('*').split_whitespace();
    let head = words.next().unwrap_or("");
    INTERPRETERS.contains(&head)
        || matches!(head, "npm" | "yarn" | "pnpm" | "bun") && words.next() == Some("run")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_paths_match_components_and_names() {
        for path in [
            "/w/.git/hooks/pre-commit",
            "/w/.GIT/config",
            "/w/.husky/pre-commit",
            "/w/.claude/settings.json",
            "/w/.codex/hooks.json",
            "/w/.codex/config.toml",
            "/home/u/.bashrc",
            "/home/u/.bash_login",
            "/home/u/.zshenv",
            "/home/u/.zlogin",
            "/home/u/.config/git/config",
            "/home/u/.config/git/ignore",
            "/w/.env",
            "/w/.env.local",
            "/w/.vscode",
            "/w/.tiechui/state/rewind/snapshot.json",
            "/w/.tiechui/state/test.txt",
        ] {
            assert!(matches(Path::new(path)), "{path}");
        }
        for path in [
            "/w/src/main.rs",
            "/home/u/.config/nvim/init.lua",
            "/w/.claude/worktrees/feature/src/lib.rs",
            "/w/.claude/plans/plan.md",
            "/w/.claude/state/cache.json",
            "/w/.agents/worktrees/feature/src/lib.rs",
            "/w/.agents/plans/plan.md",
            "/w/.agents/state/cache.json",
            "/w/.tiechui/worktrees/feature/src/lib.rs",
            "/w/.tiechui/plans/plan.md",
            "/w/.env.example",
            "/w/.github/workflows/ci.yml",
            "/w/env",
        ] {
            assert!(!matches(Path::new(path)), "{path}");
        }
        assert!(matches(Path::new("/w/.claude/worktrees/feature/.env")));
    }

    #[test]
    fn workspace_ancestor_isolation_spares_interior_files_only_when_root_is_safe() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let skill = home.join(".claude/skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        let check = |raw: &str, root: &Path, direction: &'static str| {
            let access = Access::new(raw, root, &home, Some("write"), direction).unwrap();
            protected(&access, root, root, &[])
        };
        assert!(!check("SKILL.md", &skill, "write"));
        assert!(!check(".env", &skill, "read"));
        assert!(check(".env", &skill, "write"));
        assert!(check(".git/hooks/pre-commit", &skill, "write"));
        assert!(check("../../settings.json", &skill, "write"));

        let claude_root = home.join(".claude");
        assert!(check("settings.json", &claude_root, "write"));

        let tiechui_state = home.join(".tiechui/state/rewind");
        std::fs::create_dir_all(&tiechui_state).unwrap();
        assert!(check("snap.json", &tiechui_state, "write"));

        let git_sub = home.join("repo/.git/modules/sub");
        std::fs::create_dir_all(&git_sub).unwrap();
        assert!(check("config", &git_sub, "write"));

        for ide_sub in [
            home.join("repo/.vscode/extensions"),
            home.join("repo/.idea/runConfigurations"),
        ] {
            std::fs::create_dir_all(&ide_sub).unwrap();
            assert!(check("settings.json", &ide_sub, "write"));
        }

        #[cfg(unix)]
        {
            let dotfiles = home.join("dotfiles");
            let target = dotfiles.join("claude");
            std::fs::create_dir_all(&target).unwrap();
            let linked_claude = home.join("alt-home/.claude");
            std::fs::create_dir_all(linked_claude.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &linked_claude).unwrap();
            let access = Access::new(
                "settings.json",
                &linked_claude,
                &home,
                Some("write"),
                "write",
            )
            .unwrap();
            assert!(protected(&access, &dotfiles, &linked_claude, &[]));

            let direct_claude = home.join("direct-home/.claude");
            std::fs::create_dir_all(direct_claude.parent().unwrap()).unwrap();
            std::fs::create_dir_all(dotfiles.join("sub")).unwrap();
            std::os::unix::fs::symlink(&dotfiles, &direct_claude).unwrap();
            let sub_cwd = direct_claude.join("sub");
            let access = Access::new("note.json", &sub_cwd, &home, Some("write"), "write").unwrap();
            assert!(protected(&access, &dotfiles, &sub_cwd, &[]));
        }
    }

    #[test]
    fn dynamic_tiechui_home_matches_symlinks_nfc_and_ignores_matching_relative_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let custom = root.join("custom-home");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&custom).unwrap();
        let homes = tiechui_homes(Some(&custom), &work);

        let check = |raw: &str, cwd: &Path, root: &Path| {
            let access = Access::new(raw, cwd, root, Some("write"), "write").unwrap();
            protected(&access, root, cwd, &homes)
        };
        assert!(check(
            custom.join("config.toml").to_str().unwrap(),
            &work,
            &work
        ));
        assert!(check(
            custom.join("state/test.txt").to_str().unwrap(),
            &work,
            &work
        ));
        assert!(check(custom.to_str().unwrap(), &work, &work));
        assert!(!check(
            custom.join("plans/p.md").to_str().unwrap(),
            &work,
            &work
        ));
        assert!(!check(
            custom.join("worktrees/proj/lib.rs").to_str().unwrap(),
            &work,
            &work
        ));
        let relative_custom: PathBuf = custom
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(part) => Some(part),
                _ => None,
            })
            .collect();
        let suffix_like = work.join(relative_custom).join("f.txt");
        assert!(!check(suffix_like.to_str().unwrap(), &work, &work));

        #[cfg(unix)]
        {
            let linked_home = root.join("linked-home");
            std::os::unix::fs::symlink(&custom, &linked_home).unwrap();
            let linked_homes = tiechui_homes(Some(&linked_home), &work);
            let via_real = Access::new(
                custom.join("config.toml").to_str().unwrap(),
                &work,
                &root,
                Some("write"),
                "write",
            )
            .unwrap();
            assert!(protected(&via_real, &work, &work, &linked_homes));

            let escape = work.join("escape");
            std::os::unix::fs::symlink(&custom, &escape).unwrap();
            let via_escape =
                Access::new("escape/state/pwn.txt", &work, &root, Some("write"), "write").unwrap();
            assert!(protected(&via_escape, &work, &work, &homes));
        }

        let nfc_home = root.join("Caf\u{00e9}-home");
        let nfd_home = root.join("Cafe\u{0301}-home");
        let nfc_scratch = nfc_home.join("scratch/default");
        std::fs::create_dir_all(&nfc_scratch).unwrap();
        let nfc_homes = tiechui_homes(Some(&nfc_home), &nfc_scratch);
        let nfd_interior = Access::new(
            nfd_home.join("scratch/default/note.txt").to_str().unwrap(),
            &nfc_scratch,
            &root,
            Some("write"),
            "write",
        )
        .unwrap();
        if crate::path::same_path_identity(&nfd_home, &nfc_home) {
            assert!(!nfd_interior.outside(&nfc_scratch, &nfc_scratch));
            assert!(!protected(
                &nfd_interior,
                &nfc_scratch,
                &nfc_scratch,
                &nfc_homes
            ));
        } else {
            assert!(nfd_interior.outside(&nfc_scratch, &nfc_scratch));
            std::fs::create_dir_all(nfd_home.join("scratch/default")).unwrap();
            let distinct_interior = Access::new(
                nfd_home.join("scratch/default/note.txt").to_str().unwrap(),
                &nfc_scratch,
                &root,
                Some("write"),
                "write",
            )
            .unwrap();
            assert!(distinct_interior.outside(&nfc_scratch, &nfc_scratch));
            assert!(protected(
                &distinct_interior,
                &nfc_scratch,
                &nfc_scratch,
                &nfc_homes
            ));
        }
        let nfd_state = Access::new(
            nfd_home.join("state/pwn.txt").to_str().unwrap(),
            &nfc_scratch,
            &root,
            Some("write"),
            "write",
        )
        .unwrap();
        assert!(protected(
            &nfd_state,
            &nfc_scratch,
            &nfc_scratch,
            &nfc_homes
        ));
    }

    #[test]
    fn broad_bash_allows_cover_interpreters_and_wildcards() {
        let rule =
            |surface: &str, pattern: &str| Rule::new(surface, pattern, Action::Allow, "user");
        for (surface, pattern) in [
            ("*", "*"),
            ("bash", "*"),
            ("bash", "python3 *"),
            ("bash", "python*"),
            ("bash", "npm run *"),
            ("bash", "sudo"),
        ] {
            assert!(broad_bash_allow(&rule(surface, pattern)), "{pattern}");
        }
        for pattern in ["cargo test *", "npm test", "git status"] {
            assert!(!broad_bash_allow(&rule("bash", pattern)), "{pattern}");
        }
        assert!(!broad_bash_allow(&Rule::new(
            "bash",
            "*",
            Action::Ask,
            "user"
        )));
    }
}
