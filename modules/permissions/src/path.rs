use std::path::{Component, Path, PathBuf};

use tiechui_module_api::ToolError;
use unicode_normalization::UnicodeNormalization;

use crate::policy::expand_home;

#[derive(Clone)]
pub(crate) struct Access {
    pub values: Vec<String>,
    pub conservative_values: Vec<String>,
    pub lexical: PathBuf,
    pub canonical: PathBuf,
    pub alt_canonical: Option<PathBuf>,
    pub direction: &'static str,
}

fn push_normalized<'a>(
    mut base: PathBuf,
    parts: impl IntoIterator<Item = Component<'a>>,
) -> PathBuf {
    for part in parts {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                base.pop();
            }
            _ => base.push(part),
        }
    }
    base
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    push_normalized(PathBuf::new(), path.components())
}

const MAX_SYMLINK_HOPS: usize = 16;

/// Windows reports names it cannot represent (`*`, `?`, `<`) as `InvalidFilename`, so nothing can
/// exist there. On Unix that kind is `ENAMETOOLONG`, which stays an error.
fn is_missing_path(error: &std::io::Error) -> bool {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => true,
        std::io::ErrorKind::InvalidFilename => cfg!(windows),
        _ => false,
    }
}

fn is_not_symlink(error: &std::io::Error) -> bool {
    is_missing_path(error) || error.kind() == std::io::ErrorKind::InvalidInput
}

fn expand_symlink_target(base: &Path, target: PathBuf, rest: &[Component<'_>]) -> PathBuf {
    let mut next = if target.is_absolute() {
        target
    } else {
        base.join(target)
    };
    next.extend(rest);
    next
}

fn follow_dangling_head(
    base: &Path,
    tail: &[Component<'_>],
    hops: usize,
) -> Result<Option<PathBuf>, ToolError> {
    let Some(Component::Normal(head)) = tail.first() else {
        return Ok(None);
    };
    match std::fs::read_link(base.join(head)) {
        Ok(target) if !target.as_os_str().is_empty() => {
            if hops >= MAX_SYMLINK_HOPS {
                return Err(ToolError("Too many levels of symbolic links".into()));
            }
            let next = expand_symlink_target(base, target, &tail[1..]);
            Ok(Some(canonical_inner(&next, true, hops + 1)?))
        }
        Ok(_) => Ok(None),
        Err(error) if is_not_symlink(&error) => Ok(None),
        Err(error) => Err(ToolError(error.to_string())),
    }
}

fn resolve_missing_tail(
    path: &Path,
    initial: std::io::Error,
    follow_dangling: bool,
    hops: usize,
) -> Result<PathBuf, ToolError> {
    let parts: Vec<Component<'_>> = path.components().collect();
    for split in (1..parts.len()).rev() {
        let prefix: PathBuf = parts[..split].iter().collect();
        match prefix.canonicalize() {
            Ok(base) => {
                if follow_dangling
                    && let Some(resolved) = follow_dangling_head(&base, &parts[split..], hops)?
                {
                    return Ok(resolved);
                }
                return Ok(push_normalized(base, parts[split..].iter().copied()));
            }
            Err(error) if is_missing_path(&error) => {}
            Err(error) => return Err(ToolError(error.to_string())),
        }
    }
    Err(ToolError(initial.to_string()))
}

fn canonical_inner(path: &Path, follow_dangling: bool, hops: usize) -> Result<PathBuf, ToolError> {
    match path.canonicalize() {
        Ok(resolved) => Ok(resolved),
        Err(error) if is_missing_path(&error) => {
            resolve_missing_tail(path, error, follow_dangling, hops)
        }
        Err(error) => Err(ToolError(error.to_string())),
    }
}

pub(crate) fn canonical(path: &Path) -> Result<PathBuf, ToolError> {
    canonical_inner(path, false, 0)
}

fn canonical_for_access(path: &Path, direction: &str) -> Result<PathBuf, ToolError> {
    canonical_inner(path, direction != "read", 0)
}

fn resolve_canonical_pair(
    joined: &Path,
    lexical: &Path,
    tool_primary_lexical: bool,
    direction: &str,
) -> Result<(PathBuf, Option<PathBuf>), ToolError> {
    let (first, second) = if tool_primary_lexical {
        (lexical, joined)
    } else {
        (joined, lexical)
    };
    let primary = canonical_for_access(first, direction)?;
    let alt = if joined != lexical {
        let resolved = canonical_for_access(second, direction)?;
        (resolved != primary).then_some(resolved)
    } else {
        None
    };
    Ok((primary, alt))
}

fn normalize_whitespace(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            _ => c,
        })
        .collect()
}

fn push_unique(values: &mut Vec<String>, candidate: String) {
    if !values.contains(&candidate) {
        values.push(candidate);
    }
}

pub(crate) fn component_eq_nfc(left: Component<'_>, right: Component<'_>) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Component::Normal(a), Component::Normal(b)) => a
            .to_str()
            .zip(b.to_str())
            .is_some_and(|(a, b)| a.nfc().eq(b.nfc())),
        (Component::Prefix(a), Component::Prefix(b)) => a
            .as_os_str()
            .to_str()
            .zip(b.as_os_str().to_str())
            .is_some_and(|(a, b)| a.nfc().eq(b.nfc())),
        _ => false,
    }
}

fn split_prefix_nfc(path: &Path, base: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut prefix = PathBuf::new();
    let mut path_parts = path.components();
    for base_part in base.components() {
        let part = path_parts.next()?;
        if !component_eq_nfc(part, base_part) {
            return None;
        }
        prefix.push(part);
    }
    Some((prefix, path_parts.as_path().to_owned()))
}

#[cfg(unix)]
pub(crate) fn same_path_identity(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !left.is_absolute() || !right.is_absolute() {
        return false;
    }
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn same_path_identity(left: &Path, right: &Path) -> bool {
    if !left.is_absolute() || !right.is_absolute() {
        return false;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub(crate) fn strip_prefix_verified(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix(base) {
        return Some(rest.to_owned());
    }
    let (matched_prefix, rest) = split_prefix_nfc(path, base)?;
    same_path_identity(&matched_prefix, base).then_some(rest)
}

pub(crate) fn starts_with_verified(path: &Path, base: &Path) -> bool {
    strip_prefix_verified(path, base).is_some()
}

fn push_relative(values: &mut Vec<String>, path: &Path, base: &Path) {
    if let Some(relative) = strip_prefix_verified(path, base) {
        push_unique(values, relative.to_string_lossy().into_owned());
    }
}

fn push_path_forms(values: &mut Vec<String>, path: &Path, cwd: &Path, real_cwd: Option<&Path>) {
    push_unique(values, path.to_string_lossy().into_owned());
    push_relative(values, path, cwd);
    if let Some(real) = real_cwd {
        push_relative(values, path, real);
    }
}

fn collect_values(
    lexical: &Path,
    canonical: &Path,
    alt_canonical: Option<&Path>,
    spelling: &str,
    cwd: &Path,
) -> (Vec<String>, Vec<String>) {
    let real_cwd = self::canonical(cwd).ok();
    let mut values = Vec::new();
    push_path_forms(&mut values, lexical, cwd, real_cwd.as_deref());
    push_path_forms(&mut values, canonical, cwd, real_cwd.as_deref());
    if !Path::new(spelling).is_absolute() {
        push_unique(&mut values, spelling.to_owned());
    }
    let mut conservative = Vec::new();
    if let Some(alt) = alt_canonical {
        let mut alt_values = Vec::new();
        push_path_forms(&mut alt_values, alt, cwd, real_cwd.as_deref());
        for value in alt_values {
            if !values.contains(&value) {
                push_unique(&mut conservative, value);
            }
        }
    }
    let sources: Vec<String> = values.iter().chain(&conservative).cloned().collect();
    for value in sources {
        let folded = normalize_whitespace(&value);
        if folded != value && !values.contains(&folded) {
            push_unique(&mut conservative, folded);
        }
    }
    (values, conservative)
}

fn resolve_read_variant(lexical: &Path) -> Option<PathBuf> {
    if lexical.exists() {
        return None;
    }
    let text = lexical.to_string_lossy();
    let variants = [
        text.replace(" AM.", "\u{202f}AM.")
            .replace(" PM.", "\u{202f}PM."),
        text.nfd().collect(),
        text.replace('\'', "’"),
        text.nfd().collect::<String>().replace('\'', "’"),
    ];
    variants.into_iter().map(PathBuf::from).find(|p| p.exists())
}

impl Access {
    pub fn new(
        raw: &str,
        cwd: &Path,
        home: &Path,
        tool: Option<&str>,
        direction: &'static str,
    ) -> Result<Self, ToolError> {
        let mut spelling = raw.to_owned();
        if tool.is_some() {
            spelling = normalize_whitespace(&spelling);
            spelling = spelling.strip_prefix('@').unwrap_or(&spelling).into();
        }
        if spelling.starts_with("file://") {
            spelling = url::Url::parse(&spelling)
                .map_err(|e| ToolError(e.to_string()))?
                .to_file_path()
                .map_err(|_| ToolError("Invalid file URL path".into()))?
                .to_string_lossy()
                .into_owned();
        } else if tool.is_none() || spelling == "~" || spelling.starts_with("~/") {
            spelling = expand_home(&spelling, home);
        }
        let joined = cwd.join(&spelling);
        let mut lexical = normalize(&joined);
        if tool == Some("read")
            && let Some(path) = resolve_read_variant(&lexical)
        {
            lexical = path;
        }
        let (canonical, alt_canonical) =
            resolve_canonical_pair(&joined, &lexical, tool.is_some(), direction)?;
        let (values, conservative_values) = collect_values(
            &lexical,
            &canonical,
            alt_canonical.as_deref(),
            &spelling,
            cwd,
        );
        Ok(Self {
            values,
            conservative_values,
            lexical,
            canonical,
            alt_canonical,
            direction,
        })
    }

    /// Whether the access leaves the canonical `root` or the call's `cwd`,
    /// whose spelling may run through a symlink.
    pub fn outside(&self, root: &Path, cwd: &Path) -> bool {
        let real = canonical(cwd).unwrap_or_else(|_| cwd.to_owned());
        let real_outside =
            |path: &Path| !starts_with_verified(path, &real) || !starts_with_verified(path, root);
        !(starts_with_verified(&self.lexical, cwd) || starts_with_verified(&self.lexical, &real))
            || real_outside(&self.canonical)
            || self.alt_canonical.as_deref().is_some_and(real_outside)
    }

    pub fn session_pattern(&self) -> String {
        self.lexical
            .parent()
            .unwrap_or(&self.lexical)
            .join("*")
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_does_not_trust_string_nfc_without_real_directory_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ghost_nfc = root.join("ghost-Caf\u{00e9}");
        let ghost_nfd = root.join("ghost-Cafe\u{0301}");
        assert!(strip_prefix_verified(&ghost_nfd.join("note.txt"), &ghost_nfc).is_none());
        let access = Access::new(
            ghost_nfd.join("note.txt").to_str().unwrap(),
            &root,
            &root,
            Some("write"),
            "write",
        )
        .unwrap();
        assert!(access.outside(&ghost_nfc, &ghost_nfc));

        let dir_a = root.join("dir-a");
        let dir_b = root.join("dir-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        assert!(!same_path_identity(&dir_a, &dir_b));
        assert_eq!(
            strip_prefix_verified(&dir_a.join("f.txt"), &dir_a),
            Some(PathBuf::from("f.txt"))
        );
        assert!(strip_prefix_verified(&dir_b.join("f.txt"), &dir_a).is_none());
        #[cfg(unix)]
        {
            let alias = root.join("dir-a-alias");
            std::os::unix::fs::symlink(&dir_a, &alias).unwrap();
            assert!(same_path_identity(&alias, &dir_a));
        }

        let nfc_dir = root.join("real-Caf\u{00e9}");
        let nfd_dir = root.join("real-Cafe\u{0301}");
        std::fs::create_dir_all(&nfc_dir).unwrap();
        if same_path_identity(&nfd_dir, &nfc_dir) {
            assert_eq!(
                strip_prefix_verified(&nfd_dir.join("new/note.txt"), &nfc_dir),
                Some(PathBuf::from("new/note.txt"))
            );
        } else {
            assert!(strip_prefix_verified(&nfd_dir.join("new/note.txt"), &nfc_dir).is_none());
            std::fs::create_dir_all(&nfd_dir).unwrap();
            assert!(!same_path_identity(&nfd_dir, &nfc_dir));
            assert!(strip_prefix_verified(&nfd_dir.join("new/note.txt"), &nfc_dir).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn overlong_names_stay_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let name = "a".repeat(300);
        for direction in ["read", "write"] {
            assert!(Access::new(&name, dir.path(), dir.path(), None, direction).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn canonical_resolves_symlink_before_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real_parent = root.join("real");
        let nested = real_parent.join("nested");
        let other = root.join("other");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&nested, other.join("link_dir")).unwrap();

        let access = Access::new("link_dir/../target.txt", &other, &root, None, "write").unwrap();
        assert_eq!(access.lexical, other.join("target.txt"));
        assert_eq!(access.canonical, real_parent.join("target.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn native_tool_access_checks_both_lexical_execution_target_and_joined_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let sub_nested = work.join("sub/nested");
        let outside = root.join("outside");
        let outside_nested = outside.join("nested");
        std::fs::create_dir_all(&sub_nested).unwrap();
        std::fs::create_dir_all(&outside_nested).unwrap();
        std::os::unix::fs::symlink(&outside, work.join("out_link")).unwrap();
        std::os::unix::fs::symlink(&sub_nested, outside.join("in_link")).unwrap();
        std::os::unix::fs::symlink(&outside_nested, work.join("out_nested_link")).unwrap();

        let lex_escape = Access::new(
            "out_link/in_link/../pwn.txt",
            &work,
            &root,
            Some("write"),
            "write",
        )
        .unwrap();
        assert_eq!(lex_escape.lexical, work.join("out_link/pwn.txt"));
        assert_eq!(lex_escape.canonical, outside.join("pwn.txt"));
        assert_eq!(
            lex_escape.alt_canonical.as_deref(),
            Some(work.join("sub/pwn.txt").as_path())
        );
        assert!(lex_escape.outside(&work, &work));
        assert!(!lex_escape.values.iter().any(|v| v.contains("sub/pwn.txt")));

        let joined_escape = Access::new(
            "out_nested_link/../pwn.txt",
            &work,
            &root,
            Some("write"),
            "write",
        )
        .unwrap();
        assert_eq!(joined_escape.canonical, work.join("pwn.txt"));
        assert_eq!(
            joined_escape.alt_canonical.as_deref(),
            Some(outside.join("pwn.txt").as_path())
        );
        assert!(joined_escape.outside(&work, &work));
    }
}
