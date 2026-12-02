use std::path::{Component, Path, PathBuf};

use tiechui_plugin_api::ToolError;
use unicode_normalization::UnicodeNormalization;

use crate::policy::expand_home;

#[derive(Clone)]
pub(crate) struct Access {
    pub values: Vec<String>,
    pub lexical: PathBuf,
    pub canonical: PathBuf,
    pub direction: &'static str,
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    result
}

pub(crate) fn canonical(path: &Path) -> Result<PathBuf, ToolError> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            let parent = path.parent().ok_or_else(|| ToolError(error.to_string()))?;
            let name = path
                .file_name()
                .ok_or_else(|| ToolError(error.to_string()))?;
            Ok(canonical(parent)?.join(name))
        }
        Err(error) => Err(ToolError(error.to_string())),
    }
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

pub(crate) fn strip_prefix_nfc(path: &Path, base: &Path) -> Option<PathBuf> {
    let mut path_parts = path.components();
    for base_part in base.components() {
        let part = path_parts.next()?;
        if !component_eq_nfc(part, base_part) {
            return None;
        }
    }
    Some(path_parts.as_path().to_owned())
}

pub(crate) fn starts_with_nfc(path: &Path, base: &Path) -> bool {
    strip_prefix_nfc(path, base).is_some()
}

pub(crate) fn path_eq_nfc(left: &Path, right: &Path) -> bool {
    strip_prefix_nfc(left, right).is_some_and(|rest| rest.components().next().is_none())
}

fn push_relative(values: &mut Vec<String>, path: &Path, base: &Path) {
    if let Some(relative) = strip_prefix_nfc(path, base) {
        push_unique(values, relative.to_string_lossy().into_owned());
    }
}

fn collect_values(lexical: &Path, canonical: &Path, spelling: &str, cwd: &Path) -> Vec<String> {
    let real_cwd = self::canonical(cwd).ok();
    let mut values = Vec::new();
    push_unique(&mut values, lexical.to_string_lossy().into_owned());
    push_unique(&mut values, canonical.to_string_lossy().into_owned());
    for path in [lexical, canonical] {
        push_relative(&mut values, path, cwd);
        if let Some(real) = &real_cwd {
            push_relative(&mut values, path, real);
        }
    }
    if !Path::new(spelling).is_absolute() {
        push_unique(&mut values, spelling.to_owned());
    }
    let normalized: Vec<String> = values.iter().map(|v| normalize_whitespace(v)).collect();
    for value in normalized {
        push_unique(&mut values, value);
    }
    values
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
        let mut lexical = normalize(&cwd.join(&spelling));
        if tool == Some("read") && !lexical.exists() {
            let text = lexical.to_string_lossy();
            let variants = [
                text.replace(" AM.", "\u{202f}AM.")
                    .replace(" PM.", "\u{202f}PM."),
                text.nfd().collect(),
                text.replace('\'', "’"),
                text.nfd().collect::<String>().replace('\'', "’"),
            ];
            if let Some(path) = variants.into_iter().map(PathBuf::from).find(|p| p.exists()) {
                lexical = path;
            }
        }
        let canonical = canonical(&lexical)?;
        let values = collect_values(&lexical, &canonical, &spelling, cwd);
        Ok(Self {
            values,
            lexical,
            canonical,
            direction,
        })
    }

    /// Whether the access leaves the canonical `root` or the call's `cwd`,
    /// whose spelling may run through a symlink.
    pub fn outside(&self, root: &Path, cwd: &Path) -> bool {
        let real = canonical(cwd).unwrap_or_else(|_| cwd.to_owned());
        !(starts_with_nfc(&self.lexical, cwd) || starts_with_nfc(&self.lexical, &real))
            || !starts_with_nfc(&self.canonical, &real)
            || !starts_with_nfc(&self.canonical, root)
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
