use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tiechui_module_api::{CancellationToken, ToolError};
use tree_sitter::{Node, ParseOptions, Parser};

use crate::path::Access;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadOnlyVerdict {
    Explicit(bool),
    DeferToPosix,
}

pub(crate) struct Unit {
    pub values: Vec<String>,
    pub wrapper: bool,
    /// Decoded words; absent when a word is dynamic or variables are assigned inline.
    pub argv: Option<Vec<String>>,
    pub read_only: ReadOnlyVerdict,
}

#[derive(Default)]
pub(crate) struct Program {
    pub units: Vec<Unit>,
    pub paths: Vec<Access>,
    pub unresolved: bool,
    pub unresolved_write: bool,
    pub unresolved_read: bool,
}

impl Program {
    pub(crate) fn has_write(&self) -> bool {
        self.unresolved_write || self.paths.iter().any(|access| access.direction == "write")
    }
}

/// Returns true only when a shell command is safe to remember under "allow for this session".
/// Rejects compound commands, pipes, substitutions, redirections, variable command heads,
/// subshells, and inline interpreter/eval payloads so broad or chained commands cannot silently
/// grant session-wide approvals.
pub fn is_safe_for_session_allow(command: &str) -> bool {
    let Some(tokens) = tokenize_simple_command(command) else {
        return false;
    };
    let Some(idx) = unwrap_session_allow_wrappers(&tokens) else {
        return false;
    };
    let Some(head) = tokens.get(idx) else {
        return false;
    };
    is_safe_session_allow_head(head, &tokens[idx + 1..])
}

fn is_shell_expansion_start(next: Option<char>) -> bool {
    next.is_some_and(|n| {
        matches!(
            n,
            '(' | '{' | '_' | '?' | '*' | '@' | '#' | '!' | '$' | '-' | '\'' | '"'
        ) || n.is_ascii_alphanumeric()
    })
}

fn consume_double_quote_char(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    c: char,
    current: &mut String,
) -> Option<bool> {
    if c == '"' {
        return Some(false);
    }
    if c == '\\' {
        let next = chars.next()?;
        if !matches!(next, '$' | '`' | '"' | '\\') {
            current.push('\\');
        }
        current.push(next);
        return Some(true);
    }
    if c == '`' || (c == '$' && is_shell_expansion_start(chars.peek().copied())) {
        return None;
    }
    current.push(c);
    Some(true)
}

#[derive(Default)]
struct SimpleTokenState {
    tokens: Vec<String>,
    current: String,
    in_token: bool,
    quote: Option<char>,
}

impl SimpleTokenState {
    fn flush(&mut self) {
        if self.in_token {
            self.tokens.push(std::mem::take(&mut self.current));
            self.in_token = false;
        }
    }

    fn push_char(&mut self, c: char) {
        self.current.push(c);
        self.in_token = true;
    }

    fn step_quoted(
        &mut self,
        q: char,
        c: char,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ) -> Option<()> {
        if q == '\'' {
            if c == '\'' {
                self.quote = None;
            } else {
                self.current.push(c);
            }
            return Some(());
        }
        if !consume_double_quote_char(chars, c, &mut self.current)? {
            self.quote = None;
        }
        Some(())
    }

    fn step_unquoted(
        &mut self,
        c: char,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ) -> Option<()> {
        if matches!(c, ' ' | '\t') {
            self.flush();
            return Some(());
        }
        if is_unsafe_unquoted_char(c, self.in_token, chars.peek().copied()) {
            return None;
        }
        if c == '\\' {
            self.push_char(chars.next()?);
        } else if matches!(c, '\'' | '"') {
            self.quote = Some(c);
            self.in_token = true;
        } else {
            self.push_char(c);
        }
        Some(())
    }
}

fn is_unsafe_unquoted_char(c: char, in_token: bool, next: Option<char>) -> bool {
    (c == '#' && !in_token)
        || matches!(c, '|' | ';' | '&' | '>' | '<' | '(' | ')' | '{' | '}' | '`')
        || (c == '$' && is_shell_expansion_start(next))
}

fn has_disallowed_control_byte(trimmed: &str) -> bool {
    trimmed
        .bytes()
        .any(|b| matches!(b, b'\n' | b'\r' | b'\0' | 0x0b | 0x0c))
}

fn tokenize_simple_command(command: &str) -> Option<Vec<String>> {
    let trimmed = command.trim();
    if trimmed.is_empty() || has_disallowed_control_byte(trimmed) {
        return None;
    }
    let mut chars = trimmed.chars().peekable();
    let mut state = SimpleTokenState::default();
    while let Some(c) = chars.next() {
        match state.quote {
            Some(q) => state.step_quoted(q, c, &mut chars)?,
            None => state.step_unquoted(c, &mut chars)?,
        }
    }
    if state.quote.is_some() {
        return None;
    }
    state.flush();
    (!state.tokens.is_empty()).then_some(state.tokens)
}

struct SessionWrapperSpec {
    short_val: &'static str,
    short_bool: &'static str,
    long_val: &'static [&'static str],
    long_bool: &'static [&'static str],
    allows_env_assign: bool,
    allows_bare_dash: bool,
    skip_positional: usize,
}

const ENV_SHORT_VALUE_FLAGS: &str = "uCSaP";
const SUDO_SHORT_VALUE_FLAGS: &str = "ughpCTRDrtacU";
const SUDO_LONG_VALUE_FLAGS: &[&str] = &[
    "user",
    "group",
    "host",
    "prompt",
    "close-from",
    "command-timeout",
    "chroot",
    "chdir",
    "role",
    "type",
    "auth-type",
    "login-class",
    "other-user",
];

const SESSION_WRAPPER_SPECS: &[(&str, SessionWrapperSpec)] = &[
    (
        "env",
        SessionWrapperSpec {
            short_val: "uCaP",
            short_bool: "i0v",
            long_val: &["unset", "chdir", "argv0"],
            long_bool: &["ignore-environment", "null", "debug"],
            allows_env_assign: true,
            allows_bare_dash: true,
            skip_positional: 0,
        },
    ),
    (
        "sudo",
        SessionWrapperSpec {
            short_val: SUDO_SHORT_VALUE_FLAGS,
            short_bool: "AbBEHkKnNPSvV",
            long_val: SUDO_LONG_VALUE_FLAGS,
            long_bool: &[
                "askpass",
                "background",
                "bell",
                "preserve-env",
                "set-home",
                "reset-timestamp",
                "remove-timestamp",
                "non-interactive",
                "no-update",
                "preserve-groups",
                "stdin",
                "validate",
                "version",
            ],
            allows_env_assign: true,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "doas",
        SessionWrapperSpec {
            short_val: "uC",
            short_bool: "Ln",
            long_val: &[],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "timeout",
        SessionWrapperSpec {
            short_val: "ks",
            short_bool: "fpv",
            long_val: &["kill-after", "signal"],
            long_bool: &["foreground", "preserve-status", "verbose"],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 1,
        },
    ),
    (
        "stdbuf",
        SessionWrapperSpec {
            short_val: "ioe",
            short_bool: "",
            long_val: &["input", "output", "error"],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "nice",
        SessionWrapperSpec {
            short_val: "n",
            short_bool: "",
            long_val: &["adjustment"],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "command",
        SessionWrapperSpec {
            short_val: "",
            short_bool: "p",
            long_val: &[],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "setsid",
        SessionWrapperSpec {
            short_val: "",
            short_bool: "cfw",
            long_val: &[],
            long_bool: &["ctty", "fork", "wait"],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "time",
        SessionWrapperSpec {
            short_val: "fo",
            short_bool: "pavq",
            long_val: &["format", "output"],
            long_bool: &["portability", "append", "verbose", "quiet"],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "nohup",
        SessionWrapperSpec {
            short_val: "",
            short_bool: "",
            long_val: &[],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
    (
        "builtin",
        SessionWrapperSpec {
            short_val: "",
            short_bool: "",
            long_val: &[],
            long_bool: &[],
            allows_env_assign: false,
            allows_bare_dash: false,
            skip_positional: 0,
        },
    ),
];

fn session_wrapper_spec(base: &str) -> Option<&'static SessionWrapperSpec> {
    SESSION_WRAPPER_SPECS
        .iter()
        .find_map(|(name, spec)| (*name == base).then_some(spec))
}

fn advance_long_wrapper_flag(spec: &SessionWrapperSpec, base: &str, rest: &str) -> Option<usize> {
    if let Some((name, _)) = rest.split_once('=') {
        let allowed = spec.long_val.contains(&name) || (base == "sudo" && name == "preserve-env");
        return allowed.then_some(1);
    }
    if spec.long_val.contains(&rest) {
        return Some(2);
    }
    spec.long_bool.contains(&rest).then_some(1)
}

fn advance_short_wrapper_flag(
    spec: &SessionWrapperSpec,
    base: &str,
    cluster: &str,
) -> Option<usize> {
    if base == "nice" && !cluster.is_empty() && cluster.bytes().all(|b| b.is_ascii_digit()) {
        return Some(1);
    }
    for (pos, ch) in cluster.char_indices() {
        if spec.short_val.contains(ch) {
            let at_end = pos + ch.len_utf8() == cluster.len();
            return Some(if at_end { 2 } else { 1 });
        }
        if !spec.short_bool.contains(ch) {
            return None;
        }
    }
    Some(1)
}

fn advance_session_wrapper_flag(
    spec: &SessionWrapperSpec,
    base: &str,
    token: &str,
) -> Option<usize> {
    if let Some(rest) = token.strip_prefix("--") {
        return advance_long_wrapper_flag(spec, base, rest);
    }
    let cluster = token.strip_prefix('-')?;
    advance_short_wrapper_flag(spec, base, cluster)
}

enum WrapperTokenStep {
    EndOptions,
    Advance(usize),
    Payload,
    Reject,
}

fn classify_wrapper_option(
    spec: &SessionWrapperSpec,
    base: &str,
    tok: &str,
) -> Option<WrapperTokenStep> {
    if tok == "--" {
        return Some(WrapperTokenStep::EndOptions);
    }
    if tok == "-" {
        return spec
            .allows_bare_dash
            .then_some(WrapperTokenStep::Advance(1));
    }
    tok.starts_with('-').then(|| {
        advance_session_wrapper_flag(spec, base, tok)
            .map_or(WrapperTokenStep::Reject, WrapperTokenStep::Advance)
    })
}

fn classify_wrapper_token(
    spec: &SessionWrapperSpec,
    base: &str,
    tok: &str,
    options_done: bool,
) -> WrapperTokenStep {
    if !options_done && let Some(step) = classify_wrapper_option(spec, base, tok) {
        return step;
    }
    if spec.allows_env_assign && is_env_assignment(tok) {
        return WrapperTokenStep::Advance(1);
    }
    WrapperTokenStep::Payload
}

fn skip_session_wrapper(base: &str, tokens: &[String], start: usize) -> Option<Option<usize>> {
    let spec = session_wrapper_spec(base)?;
    let mut idx = start + 1;
    let mut options_done = false;
    while let Some(tok) = tokens.get(idx) {
        match classify_wrapper_token(spec, base, tok, options_done) {
            WrapperTokenStep::EndOptions => {
                options_done = true;
                idx += 1;
            }
            WrapperTokenStep::Advance(step) => idx += step,
            WrapperTokenStep::Reject => return Some(None),
            WrapperTokenStep::Payload => {
                idx += spec.skip_positional;
                return Some((idx < tokens.len()).then_some(idx));
            }
        }
    }
    Some(None)
}

fn unwrap_session_allow_wrappers(tokens: &[String]) -> Option<usize> {
    let mut idx = 0;
    while let Some(tok) = tokens.get(idx) {
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let base = normalized_command_name(tok);
        if let Some(next) = skip_session_wrapper(&base, tokens, idx) {
            idx = next?;
            continue;
        }
        return Some(idx);
    }
    None
}

fn normalized_command_name(token: &str) -> String {
    let base = command_basename(token).to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_owned()
}

fn is_versioned_bin(base: &str, prefix: &str) -> bool {
    base == prefix
        || base
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

fn short_cluster_has_flag(token: &str, targets: &str, arg_flags: &str) -> bool {
    if token.starts_with("--") {
        return false;
    }
    let Some(cluster) = token.strip_prefix('-') else {
        return false;
    };
    for ch in cluster.chars() {
        if targets.contains(ch) {
            return true;
        }
        if arg_flags.contains(ch) {
            break;
        }
    }
    false
}

fn is_long_flag(token: &str, names: &[&str]) -> bool {
    let Some(rest) = token.strip_prefix("--") else {
        return false;
    };
    let name = rest.split_once('=').map_or(rest, |(n, _)| n);
    names.contains(&name)
}

fn has_inline_flag(
    rest: &[String],
    short_targets: &str,
    short_arg_flags: &str,
    long_names: &[&str],
) -> bool {
    rest.iter().take_while(|t| t.as_str() != "--").any(|t| {
        t == "-"
            || short_cluster_has_flag(t, short_targets, short_arg_flags)
            || is_long_flag(t, long_names)
    })
}

const POSIX_SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "ksh93", "mksh", "ash", "csh", "tcsh", "rbash", "fish",
];

struct InterpreterInlineSpec {
    exact: &'static [&'static str],
    versioned: &'static [&'static str],
    short_targets: &'static str,
    short_arg_flags: &'static str,
    long_names: &'static [&'static str],
}

const INTERPRETER_INLINE_SPECS: &[InterpreterInlineSpec] = &[
    InterpreterInlineSpec {
        exact: &["py"],
        versioned: &["python", "pypy"],
        short_targets: "c",
        short_arg_flags: "WXm",
        long_names: &[],
    },
    InterpreterInlineSpec {
        exact: &["nodejs", "bun"],
        versioned: &["node"],
        short_targets: "ep",
        short_arg_flags: "rC",
        long_names: &["eval", "print"],
    },
    InterpreterInlineSpec {
        exact: &[],
        versioned: &["ruby"],
        short_targets: "e",
        short_arg_flags: "ICr",
        long_names: &[],
    },
    InterpreterInlineSpec {
        exact: &[],
        versioned: &["perl"],
        short_targets: "eE",
        short_arg_flags: "IMm",
        long_names: &[],
    },
    InterpreterInlineSpec {
        exact: &[],
        versioned: &["php"],
        short_targets: "rRBEF",
        short_arg_flags: "cdzf",
        long_names: &["run"],
    },
    InterpreterInlineSpec {
        exact: &["luajit"],
        versioned: &["lua"],
        short_targets: "e",
        short_arg_flags: "l",
        long_names: &[],
    },
];

fn is_powershell_inline_flag(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower == "-"
        || lower.starts_with("-c")
        || lower.starts_with("-e")
        || lower.starts_with("/c")
        || lower.starts_with("/e")
}

fn check_shell_session_safety(base: &str, rest: &[String]) -> Option<bool> {
    if POSIX_SHELLS.contains(&base) {
        let short_targets = if base == "fish" { "cCs" } else { "cs" };
        let safe = !rest.is_empty()
            && !has_inline_flag(
                rest,
                short_targets,
                "oO",
                &["command", "init-command", "rcfile", "init-file"],
            );
        return Some(safe);
    }
    if matches!(base, "pwsh" | "powershell") {
        let safe = !rest.is_empty()
            && !rest
                .iter()
                .take_while(|t| t.as_str() != "--")
                .any(|t| is_powershell_inline_flag(t));
        return Some(safe);
    }
    if base == "cmd" {
        let safe = !rest.is_empty()
            && !rest
                .iter()
                .any(|t| matches!(t.to_ascii_lowercase().as_str(), "/c" | "/k" | "-c" | "-k"));
        return Some(safe);
    }
    None
}

fn matches_interpreter_spec(base: &str, spec: &InterpreterInlineSpec) -> bool {
    spec.exact.contains(&base)
        || spec
            .versioned
            .iter()
            .any(|prefix| is_versioned_bin(base, prefix))
}

fn is_safe_session_allow_head(head: &str, rest: &[String]) -> bool {
    let base = normalized_command_name(head);
    if matches!(
        base.as_str(),
        "" | "eval" | "exec" | "source" | "." | "xargs"
    ) {
        return false;
    }
    if let Some(safe) = check_shell_session_safety(&base, rest) {
        return safe;
    }
    if base == "deno" {
        return rest.first().map(String::as_str) != Some("eval")
            && !has_inline_flag(rest, "e", "", &["eval"]);
    }
    if let Some(spec) = INTERPRETER_INLINE_SPECS
        .iter()
        .find(|spec| matches_interpreter_spec(&base, spec))
    {
        return !has_inline_flag(
            rest,
            spec.short_targets,
            spec.short_arg_flags,
            spec.long_names,
        );
    }
    true
}

fn command_basename(token: &str) -> &str {
    Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
}

fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_env_assignment(token: &str) -> bool {
    token
        .split_once('=')
        .is_some_and(|(name, _)| is_plain_identifier(name))
}

pub(crate) fn inspect(
    command: &str,
    cwd: &Path,
    home: &Path,
    cancel: &CancellationToken,
) -> Result<Program, ToolError> {
    let mut inspector = Inspector {
        parser: Parser::new(),
        program: Program::default(),
        home,
        cancel,
        variables: BTreeMap::new(),
        expansions: 0,
    };
    inspector
        .parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .map_err(|e| ToolError(e.to_string()))?;
    inspector.parse(command, cwd, 0)?;
    Ok(inspector.program)
}

struct Inspector<'a> {
    parser: Parser,
    program: Program,
    home: &'a Path,
    cancel: &'a CancellationToken,
    variables: BTreeMap<String, String>,
    expansions: usize,
}

impl Inspector<'_> {
    fn check_limits(&mut self, source: &str, depth: usize) -> Result<(), ToolError> {
        super::check(self.cancel)?;
        self.expansions += 1;
        if depth >= 32 || self.expansions > 256 || source.len() > 256 * 1024 {
            return Err(ToolError(
                "Permission shell inspection limit reached".into(),
            ));
        }
        Ok(())
    }

    fn parse(&mut self, source: &str, cwd: &Path, depth: usize) -> Result<(), ToolError> {
        let mut cwd_state = BashCwd::new(cwd);
        self.parse_with_cwd(source, &mut cwd_state, depth)
    }

    fn parse_with_cwd(
        &mut self,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        self.check_limits(source, depth)?;
        self.inspect_posix(source, cwd, depth)
    }

    fn inspect_fallbacks(
        &mut self,
        fallbacks: Vec<crate::powershell::FallbackCommand>,
        depth: usize,
    ) -> Result<(), ToolError> {
        for fallback in fallbacks {
            let mut inner_cwd = BashCwd::from_optional(
                fallback.cwd,
                fallback.possible_dirs,
                fallback.base,
                fallback.path_tainted,
                fallback.has_prior_mutation,
            );
            self.parse_with_cwd(&fallback.payload, &mut inner_cwd, depth + 1)?;
        }
        Ok(())
    }

    fn inspect_posix(
        &mut self,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let mut progress = |_: &tree_sitter::ParseState| self.cancel.is_cancelled();
        let tree = self
            .parser
            .parse_with_options(
                &mut |offset, _| &source.as_bytes()[offset..],
                None,
                Some(ParseOptions::new().progress_callback(&mut progress)),
            )
            .ok_or_else(|| ToolError("Permission shell parser unavailable".into()))?;
        self.program.unresolved |= tree.root_node().has_error();
        self.walk(tree.root_node(), source, cwd, depth)?;
        Ok(())
    }

    fn walk(
        &mut self,
        node: Node<'_>,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        super::check(self.cancel)?;
        match node.kind() {
            "variable_assignment" => self.handle_variable_assignment(node, source, cwd),
            "declaration_command" | "unset_command" => {
                self.handle_declaration(node, source, cwd);
            }
            "command" => self.command(node, source, cwd, depth)?,
            "file_redirect" => self.file_redirect(node, source, cwd)?,
            "heredoc_redirect" => self.inspect_heredoc_backticks(node, source, cwd, depth)?,
            "subshell" | "command_substitution" => {
                let mut sub_cwd = cwd.clone();
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.walk(child, source, &mut sub_cwd, depth)?;
                }
                if sub_cwd.has_prior_mutation {
                    cwd.record_mutation();
                }
                return Ok(());
            }
            "list" => return self.walk_list(node, source, cwd, depth),
            "if_statement"
            | "while_statement"
            | "for_statement"
            | "c_style_for_statement"
            | "case_statement"
            | "function_definition"
            | "pipeline" => {
                let before = cwd.clone();
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.walk(child, source, cwd, depth)?;
                }
                if cwd.current != before.current || cwd.stack != before.stack {
                    cwd.mark_unknown();
                }
                return Ok(());
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk(child, source, cwd, depth)?;
        }
        Ok(())
    }

    fn walk_list(
        &mut self,
        node: Node<'_>,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let mut cursor = node.walk();
        let is_or = node
            .children(&mut cursor)
            .any(|child| !child.is_named() && node_text(child, source) == "||");
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        if children.len() != 2 {
            let before = cwd.clone();
            for child in children {
                self.walk(child, source, cwd, depth)?;
            }
            if cwd.current != before.current || cwd.stack != before.stack {
                cwd.mark_unknown();
            }
            return Ok(());
        }
        if is_or {
            let before = cwd.clone();
            self.walk(children[0], source, cwd, depth)?;
            let mut right_cwd = before.clone();
            right_cwd.path_tainted |= cwd.path_tainted;
            right_cwd.has_prior_mutation |= cwd.has_prior_mutation;
            if cwd.current != before.current || cwd.stack != before.stack {
                right_cwd.mark_unknown();
            }
            self.walk(children[1], source, &mut right_cwd, depth)?;
            cwd.path_tainted |= right_cwd.path_tainted;
            if right_cwd.has_prior_mutation {
                cwd.record_mutation();
            }
            if cwd.current != before.current
                || cwd.stack != before.stack
                || right_cwd.current != before.current
                || right_cwd.stack != before.stack
            {
                cwd.mark_unknown();
            }
        } else {
            self.walk(children[0], source, cwd, depth)?;
            let after_left = cwd.clone();
            self.walk(children[1], source, cwd, depth)?;
            if cwd.current != after_left.current || cwd.stack != after_left.stack {
                cwd.mark_unknown();
            }
        }
        Ok(())
    }

    fn file_redirect(
        &mut self,
        node: Node<'_>,
        source: &str,
        cwd: &mut BashCwd,
    ) -> Result<(), ToolError> {
        let op_node = redirect_operator(node, source);
        let op = op_node
            .map(|child| node_text(child, source))
            .unwrap_or_else(|| node_text(node, source));
        let mut cursor = node.walk();
        let destinations: Vec<_> = node
            .children_by_field_name("destination", &mut cursor)
            .collect();
        if matches!(op, ">&-" | "<&-") && destinations.is_empty() {
            return Ok(());
        }
        let write = redirect_is_write(node, op, source);
        let dest = match destinations.as_slice() {
            [only] => Some(*only),
            _ => None,
        };
        let adjacent_dash = matches!(op, ">&-" | "<&-")
            && op_node
                .zip(dest)
                .is_some_and(|(op_node, dest)| op_node.end_byte() == dest.start_byte());
        let decoded = dest
            .filter(|child| is_decodable_redirect_target(child.kind()))
            .and_then(|child| decode(node_text(child, source), &self.variables))
            .filter(|value| !value.is_empty())
            .map(|value| {
                if adjacent_dash {
                    format!("-{value}")
                } else {
                    value
                }
            });
        let Some(value) = decoded else {
            self.program.unresolved_write |= write;
            self.program.unresolved_read |= !write;
            if write {
                cwd.record_mutation();
            }
            return Ok(());
        };
        if is_safe_redirect_sink(op, &value, write) {
            return Ok(());
        }
        if write {
            cwd.record_mutation();
        }
        self.emit_redirect_path(dest, source, &value, cwd, write)
    }

    fn emit_redirect_path(
        &mut self,
        dest: Option<Node<'_>>,
        source: &str,
        value: &str,
        cwd: &BashCwd,
        write: bool,
    ) -> Result<(), ToolError> {
        let direction = if write { "write" } else { "read" };
        self.path(value, cwd, direction)?;
        if let Some(alias) = dest.and_then(|child| {
            crate::powershell::windows_path_alias(node_text(child, source), value)
        }) {
            self.path(&alias, cwd, direction)?;
        }
        Ok(())
    }

    fn path(
        &mut self,
        value: &str,
        cwd: &BashCwd,
        direction: &'static str,
    ) -> Result<(), ToolError> {
        let resolved_cwd = match &cwd.current {
            Some(dir) => dir.as_path(),
            None if is_absolute_or_home(value) => cwd.base.as_path(),
            None => {
                if direction == "write" {
                    self.program.unresolved_write = true;
                } else {
                    self.program.unresolved_read = true;
                }
                for candidate in &cwd.possible_dirs {
                    self.push_access_in(value, candidate, direction)?;
                }
                return Ok(());
            }
        };
        self.push_access_in(value, resolved_cwd, direction)
    }

    fn push_access_in(
        &mut self,
        value: &str,
        resolved_cwd: &Path,
        direction: &'static str,
    ) -> Result<(), ToolError> {
        if self.program.paths.len() >= 8192 {
            return Err(ToolError("Permission shell path limit reached".into()));
        }
        self.program.paths.push(Access::new(
            value,
            resolved_cwd,
            self.home,
            None,
            direction,
        )?);
        Ok(())
    }

    fn handle_variable_assignment(&mut self, node: Node<'_>, source: &str, cwd: &mut BashCwd) {
        let text = node_text(node, source);
        let Some((raw_name, value)) = text.split_once('=') else {
            return;
        };
        let name = raw_name.strip_suffix('+').unwrap_or(raw_name);
        if name.eq_ignore_ascii_case("PATH") {
            cwd.path_tainted = true;
        }
        let decoded = (!raw_name.ends_with('+'))
            .then(|| decode(value, &self.variables))
            .flatten();
        if name == "GIT_EXTERNAL_DIFF" && is_inline_command_value(decoded.as_deref()) {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
        if let Some(decoded) = decoded {
            self.variables.insert(name.into(), decoded);
        } else {
            self.variables.remove(name);
        }
    }

    fn handle_declaration(&mut self, node: Node<'_>, source: &str, cwd: &mut BashCwd) {
        if declaration_taints_env(node, source, &self.variables) {
            cwd.path_tainted = true;
        }
        if declaration_has_inline_git_ext_diff(node, source, &self.variables) {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
    }

    fn inspect_heredoc_backticks(
        &mut self,
        node: Node<'_>,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let Some((start, body)) = heredoc_start_and_body(node) else {
            return Ok(());
        };
        if node_text(start, source).contains(['\'', '"', '\\']) {
            return Ok(());
        }
        let (payloads, unterminated) = collect_heredoc_backticks(body, source);
        if unterminated {
            self.program.unresolved = true;
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
        for payload in payloads {
            let mut sub_cwd = cwd.clone();
            self.parse_with_cwd(&payload, &mut sub_cwd, depth + 1)?;
            if sub_cwd.has_prior_mutation {
                cwd.record_mutation();
            }
        }
        Ok(())
    }

    fn build_command_words(&self, node: Node<'_>, source: &str) -> (Vec<Word>, bool) {
        let mut cursor = node.walk();
        let mut words = Vec::new();
        let mut raw_decoded = Vec::new();
        let mut transformed = false;
        for child in node.named_children(&mut cursor) {
            if is_skipped_command_child(child.kind()) {
                continue;
            }
            self.push_command_child(
                child,
                source,
                &mut words,
                &mut raw_decoded,
                &mut transformed,
            );
        }
        let unexpanded_ok = !transformed
            || raw_decoded
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .is_some_and(|argv| crate::readonly::read_only(&argv));
        (words, unexpanded_ok)
    }

    fn push_command_child(
        &self,
        child: Node<'_>,
        source: &str,
        words: &mut Vec<Word>,
        raw_decoded: &mut Vec<Option<String>>,
        transformed: &mut bool,
    ) {
        let raw = node_text(child, source);
        if child.kind() == "process_substitution" {
            let value = decode(raw, &self.variables);
            raw_decoded.push(value.clone());
            words.push(Word {
                raw: raw.into(),
                value,
                unquoted_glob: false,
                process_substitution: true,
            });
            return;
        }
        raw_decoded.push(decode(raw, &self.variables));
        let Some(expanded) = expand_braces(raw) else {
            words.push(Word::dynamic(raw));
            return;
        };
        *transformed |= expanded.len() > 1;
        for piece in expanded {
            let split = decode_command_words(&piece, &self.variables);
            *transformed |= split.len() != 1;
            words.extend(split);
        }
    }

    fn command(
        &mut self,
        node: Node<'_>,
        source: &str,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let mut cursor = node.walk();
        let has_env = node
            .named_children(&mut cursor)
            .any(|n| n.kind() == "variable_assignment");
        let (words, unexpanded_ok) = self.build_command_words(node, source);
        if words.is_empty() {
            return Ok(());
        }
        let typed = node_text(node, source);
        self.words(&words, typed, cwd, depth, has_env, unexpanded_ok)
    }

    fn words(
        &mut self,
        words: &[Word],
        typed: &str,
        cwd: &mut BashCwd,
        depth: usize,
        has_env: bool,
        unexpanded_ok: bool,
    ) -> Result<(), ToolError> {
        super::check(self.cancel)?;
        if depth >= 32 || self.program.units.len() >= 8192 {
            return Err(ToolError(
                "Permission shell inspection limit reached".into(),
            ));
        }
        let Some(first) = words.first() else {
            return Ok(());
        };
        let head = command_head(first);
        if command_touches_path(head, &words[1..]) {
            cwd.path_tainted = true;
        }
        let meta = CommandMeta {
            head,
            inline: inline_script_index(head, words),
            payload: payload_index(head, words),
            has_env,
        };
        let unit_index = self.program.units.len();
        self.program.units.push(build_command_unit(
            first,
            words,
            typed,
            &meta,
            cwd.current.is_some() && unexpanded_ok,
            cwd.path_tainted,
        ));
        self.expand_wrapper(&meta, words, cwd, depth)?;
        if !skips_outer_operands(head, meta.inline) {
            self.extract_operands(head, words, cwd)?;
        }
        self.record_unit_mutation(head, unit_index, cwd);
        Ok(())
    }

    fn record_unit_mutation(&self, head: &str, unit_index: usize, cwd: &mut BashCwd) {
        if !matches!(head, "cd" | "pushd" | "popd" | "mkdir")
            && !self
                .program
                .units
                .get(unit_index)
                .is_some_and(unit_is_read_only)
        {
            cwd.record_mutation();
        }
    }

    fn expand_powershell_wrapper(
        &mut self,
        words: &[Word],
        cwd: &BashCwd,
        depth: usize,
        has_env: bool,
    ) -> Result<(), ToolError> {
        let unit_index = self.program.units.len().saturating_sub(1);
        let pairs = word_pairs(words);
        let outcome = crate::powershell::inspect_wrapper_words(
            &pairs,
            cwd.current.as_deref(),
            &cwd.possible_dirs,
            &cwd.base,
            self.home,
            self.cancel,
            &mut self.program,
            depth,
            has_env || cwd.path_tainted,
            cwd.has_prior_mutation,
        )?;
        if let Some(unit) = self.program.units.get_mut(unit_index) {
            unit.read_only = ReadOnlyVerdict::Explicit(outcome.read_only);
        }
        self.inspect_fallbacks(outcome.fallbacks, depth)
    }

    fn expand_wrapper(
        &mut self,
        meta: &CommandMeta<'_>,
        words: &[Word],
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        if crate::powershell::is_wrapper_name(meta.head) {
            return self.expand_powershell_wrapper(words, cwd, depth, meta.has_env);
        }
        if meta.head == "eval" {
            let text = words[1..]
                .iter()
                .map(|w| w.value.as_deref().unwrap_or(&w.raw))
                .collect::<Vec<_>>()
                .join(" ");
            return self.parse_with_cwd(&text, cwd, depth + 1);
        }
        if meta.head == "find" {
            return self.expand_find(&words[1..], cwd, depth);
        }
        if meta.head == "trap" {
            return self.expand_trap(words, cwd, depth);
        }
        if let Some(split) = find_env_split(meta.head, words) {
            return self.expand_env_split(words, split, cwd, depth);
        }
        if let Some(text) = meta.inline.and_then(|at| words.get(at)?.value.as_deref()) {
            let mut inner_cwd = cwd.clone();
            return self.parse_with_cwd(text, &mut inner_cwd, depth + 1);
        }
        self.expand_outer_wrapper(meta.head, words, meta.payload, cwd, depth)
    }

    fn expand_trap(
        &mut self,
        words: &[Word],
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let Some(at) = trap_action_index(words) else {
            return Ok(());
        };
        let Some(script) = words[at].value.as_deref() else {
            self.program.unresolved = true;
            self.program.unresolved_write = true;
            cwd.record_mutation();
            return Ok(());
        };
        let mut inner_cwd = cwd.clone();
        self.parse_with_cwd(script, &mut inner_cwd, depth + 1)?;
        if inner_cwd.has_prior_mutation {
            cwd.record_mutation();
        }
        Ok(())
    }

    fn expand_env_split(
        &mut self,
        words: &[Word],
        split: EnvSplit<'_>,
        cwd: &BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let Some(split_words) = split.text.and_then(decode_env_split_words) else {
            self.program.unresolved = true;
            self.program.unresolved_write = true;
            self.program.unresolved_read = true;
            return Ok(());
        };
        let mut combined = Vec::with_capacity(words.len() + split_words.len());
        combined.push(words[0].clone());
        combined.extend_from_slice(&words[1..split.flag_index]);
        if let Some(kept) = split.kept_short_flags {
            combined.push(Word::literal(kept.clone(), kept));
        }
        combined.extend(split_words);
        let tail_start = (split.flag_index + split.step).min(words.len());
        combined.extend_from_slice(&words[tail_start..]);
        let text = combined
            .iter()
            .map(|w| w.raw.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let mut inner_cwd = cwd.clone();
        self.words(&combined, &text, &mut inner_cwd, depth + 1, false, true)
    }

    fn apply_env_wrapper_prefix(
        &mut self,
        head: &str,
        prefix: &[Word],
        inner_cwd: &mut BashCwd,
        cwd: &mut BashCwd,
    ) -> bool {
        if head != "env" {
            return false;
        }
        let (modifies_path, has_assign, inline_git_diff) = inspect_env_prefix(prefix);
        if modifies_path {
            inner_cwd.path_tainted = true;
        }
        if inline_git_diff {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
        has_assign
    }

    fn expand_outer_wrapper(
        &mut self,
        head: &str,
        words: &[Word],
        payload: Option<usize>,
        cwd: &mut BashCwd,
        depth: usize,
    ) -> Result<(), ToolError> {
        let Some(at) = payload.filter(|at| *at < words.len()) else {
            if wrapper_chdir_short(head).is_some() {
                let _ = self.wrapper_cwd(head, &words[1..], cwd)?;
            }
            return Ok(());
        };
        let mut inner_cwd = self.wrapper_cwd(head, &words[1..at], cwd)?;
        let env_has_assign =
            self.apply_env_wrapper_prefix(head, &words[1..at], &mut inner_cwd, cwd);
        let text = join_raw_words(&words[at..]);
        let target_cwd = if matches!(head, "command" | "exec") {
            &mut *cwd
        } else {
            &mut inner_cwd
        };
        let units_before = self.program.units.len();
        let writes_before = count_write_paths(&self.program.paths);
        self.words(
            &words[at..],
            &text,
            target_cwd,
            depth + 1,
            env_has_assign,
            true,
        )?;
        self.check_xargs_write(head, &words[at..], units_before, writes_before, cwd);
        Ok(())
    }

    fn check_xargs_write(
        &mut self,
        head: &str,
        payload: &[Word],
        units_before: usize,
        writes_before: usize,
        cwd: &mut BashCwd,
    ) {
        if head == "xargs"
            && xargs_may_write(
                payload,
                &self.program.units[units_before..],
                writes_before,
                &self.program.paths,
            )
        {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
    }

    fn wrapper_cwd(
        &mut self,
        head: &str,
        prefix: &[Word],
        cwd: &BashCwd,
    ) -> Result<BashCwd, ToolError> {
        let mut inner = cwd.clone();
        let Some(short) = wrapper_chdir_short(head) else {
            return Ok(inner);
        };
        let mut at = 0;
        while let Some(value) = prefix.get(at).and_then(|w| w.value.as_deref()) {
            if let Some((step, dir)) = flag_value(prefix, at, Some(short), Some("chdir")) {
                self.apply_chdir(dir, &mut inner)?;
                at += step;
            } else if let Some(step) = wrapper_prefix_step(head, value) {
                at += step;
            } else {
                break;
            }
        }
        Ok(inner)
    }

    fn expand_find(&mut self, args: &[Word], cwd: &BashCwd, depth: usize) -> Result<(), ToolError> {
        let clauses = find_exec_clauses(args);
        if clauses.is_empty() {
            return Ok(());
        }
        let own = find_own_words(args);
        let (roots, _) = find_roots(&own);
        for clause in clauses {
            let text = clause
                .words
                .iter()
                .map(|w| w.raw.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if clause.exec_dir {
                for root in &roots {
                    let mut root_cwd = self.find_exec_cwd(root, cwd)?;
                    self.words(clause.words, &text, &mut root_cwd, depth + 1, false, true)?;
                }
            } else {
                let mut clause_cwd = cwd.clone();
                self.words(clause.words, &text, &mut clause_cwd, depth + 1, false, true)?;
            }
        }
        Ok(())
    }

    fn find_exec_cwd(&self, root: &str, cwd: &BashCwd) -> Result<BashCwd, ToolError> {
        let mut out = cwd.clone();
        let base = match &cwd.current {
            Some(dir) => dir.as_path(),
            None if is_absolute_or_home(root) => cwd.base.as_path(),
            None => {
                out.mark_unknown();
                return Ok(out);
            }
        };
        let mut dir = Access::new(root, base, self.home, None, "read")?.lexical;
        if dir.is_file()
            && let Some(parent) = dir.parent()
        {
            dir = parent.to_owned();
        }
        out.set_known(dir);
        Ok(out)
    }

    fn emit_operand(
        &mut self,
        value: &str,
        cwd: &BashCwd,
        direction: &'static str,
    ) -> Result<(), ToolError> {
        self.program.unresolved_write |= direction == "write" && value.contains("{}");
        if value.is_empty()
            || value.contains(['\n', '\0'])
            || matches!(
                value,
                "-" | "{}" | ";" | "+" | "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
            )
        {
            return Ok(());
        }
        self.path(value, cwd, direction)
    }

    fn extract_operands(
        &mut self,
        head: &str,
        words: &[Word],
        cwd: &mut BashCwd,
    ) -> Result<(), ToolError> {
        let args = &words[1..];
        if head == "git" {
            return self.git_operands(args, cwd);
        }
        if self.check_special_unresolved_write(head, args, cwd) {
            return Ok(());
        }
        let scan = command_operands(head, args);
        self.apply_operand_scan(head, args, scan, cwd)?;
        match head {
            "cd" => self.apply_bash_cd(args, cwd)?,
            "pushd" => self.apply_bash_pushd(args, cwd)?,
            "popd" => self.apply_bash_popd(args, cwd),
            _ => {}
        }
        Ok(())
    }

    fn apply_operand_scan(
        &mut self,
        head: &str,
        args: &[Word],
        scan: OperandScan<'_>,
        cwd: &mut BashCwd,
    ) -> Result<(), ToolError> {
        self.program.unresolved_read |= scan.unresolved_read;
        if scan.unresolved_write || (head == "find" && find_delete_below_dir(args, cwd, self.home))
        {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
        self.emit_scan_paths(head, scan.paths, cwd)?;
        if is_mutating_operand_head(head, args) {
            cwd.record_mutation();
        }
        Ok(())
    }

    fn emit_scan_paths(
        &mut self,
        head: &str,
        paths: Vec<(&str, &'static str)>,
        cwd: &mut BashCwd,
    ) -> Result<(), ToolError> {
        for (value, direction) in paths {
            self.emit_operand(value, cwd, direction)?;
            if head == "mkdir" && direction == "write" {
                cwd.record_created_dir(value, self.home)?;
            }
        }
        Ok(())
    }

    fn check_special_unresolved_write(
        &mut self,
        head: &str,
        args: &[Word],
        cwd: &mut BashCwd,
    ) -> bool {
        let triggered = (matches!(head, "source" | ".") && source_uses_process_substitution(args))
            || (head == "printf" && printf_v_has_non_identifier(args));
        if triggered {
            self.program.unresolved_write = true;
            cwd.record_mutation();
        }
        triggered
    }

    fn apply_bash_cd(&self, args: &[Word], cwd: &mut BashCwd) -> Result<(), ToolError> {
        let mut pos = Vec::new();
        let mut literal = false;
        for word in args {
            let token = word.value.as_deref().unwrap_or(&word.raw);
            if !literal && token == "--" {
                literal = true;
            } else if !literal && is_cd_flag(token) {
                continue;
            } else {
                pos.push(word.value.as_deref());
            }
        }
        if pos.is_empty() {
            cwd.chdir("~", self.home, false)?;
        } else if pos.len() == 1
            && let Some(dir) = pos[0]
            && dir != "-"
        {
            cwd.chdir(dir, self.home, false)?;
        } else {
            cwd.mark_unknown();
        }
        Ok(())
    }

    fn apply_bash_pushd(&self, args: &[Word], cwd: &mut BashCwd) -> Result<(), ToolError> {
        let mut pos = Vec::new();
        let mut literal = false;
        for word in args {
            let token = word.value.as_deref().unwrap_or(&word.raw);
            if !literal && token == "--" {
                literal = true;
            } else if !literal && (token == "-n" || is_dir_stack_index(token)) {
                cwd.mark_unknown();
                return Ok(());
            } else {
                pos.push(word.value.as_deref());
            }
        }
        if pos.is_empty() {
            cwd.swap_top();
        } else if pos.len() == 1
            && let Some(dir) = pos[0]
        {
            cwd.pushd(dir, self.home)?;
        } else {
            cwd.mark_unknown();
        }
        Ok(())
    }

    fn apply_bash_popd(&self, args: &[Word], cwd: &mut BashCwd) {
        if args.is_empty() {
            cwd.popd();
        } else {
            cwd.mark_unknown();
        }
    }

    fn git_operands(&mut self, args: &[Word], cwd: &BashCwd) -> Result<(), ToolError> {
        let mut git_cwd = cwd.clone();
        let mut git_dir: Option<String> = None;
        let Some((sub, rest)) = self.scan_git_globals(args, &mut git_cwd, &mut git_dir)? else {
            return Ok(());
        };
        let scan = git_subcommand_operands(sub, rest);
        self.program.unresolved_write |= scan.unresolved_write;
        for (value, direction) in scan.paths {
            self.emit_operand(value, &git_cwd, direction)?;
        }
        if sub == "config" {
            self.git_config_scope_access(rest, &git_cwd, git_dir.as_deref())?;
        }
        Ok(())
    }

    fn git_config_scope_access(
        &mut self,
        args: &[Word],
        git_cwd: &BashCwd,
        git_dir: Option<&str>,
    ) -> Result<(), ToolError> {
        let mut has_local = false;
        let mut explicit_files: Vec<Option<&str>> = Vec::new();
        let mut read_action: Option<bool> = None; // Some(true) = list, Some(false) = get
        let mut unmodeled_scope = false;
        let mut saw_write_or_unknown_flag = false;
        let mut at = 0;
        let mut saw_ddash = false;
        while let Some(word) = args.get(at) {
            let Some(token) = word.value.as_deref() else {
                unmodeled_scope = true;
                saw_write_or_unknown_flag = true;
                at += 1;
                continue;
            };
            if token == "--" {
                saw_ddash = true;
                at += 1;
                break;
            }
            if !token.starts_with('-') || token == "-" {
                break;
            }
            if matches!(token, "--list" | "-l") {
                if read_action.is_some() {
                    saw_write_or_unknown_flag = true;
                }
                read_action = Some(true);
                at += 1;
            } else if matches!(
                token,
                "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch"
            ) {
                if read_action.is_some() {
                    saw_write_or_unknown_flag = true;
                }
                read_action = Some(false);
                at += 1;
            } else if token == "--local" {
                has_local = true;
                at += 1;
            } else if let Some((step, path)) = flag_value(args, at, Some(('f', "f")), Some("file"))
                .or_else(|| long_prefix_flag_value(args, at, "file", 3))
            {
                if path.is_none_or(|p| p.is_empty() || p == "-") {
                    unmodeled_scope = true;
                }
                explicit_files.push(path);
                at += step;
            } else if matches!(token, "--global" | "--system" | "--worktree" | "--includes")
                || token.starts_with("--blob")
                || token.strip_prefix("--").is_some_and(|name| {
                    let name = name.split('=').next().unwrap_or(name);
                    !name.is_empty()
                        && ["global", "system", "worktree", "blob", "includes"]
                            .iter()
                            .any(|flag| flag.starts_with(name))
                })
            {
                unmodeled_scope = true;
                at += 1;
            } else if matches!(token, "--type" | "--default") {
                at += 2;
            } else if matches!(
                token,
                "--no-includes"
                    | "--null"
                    | "-z"
                    | "--name-only"
                    | "--show-origin"
                    | "--show-scope"
                    | "--bool"
                    | "--int"
                    | "--bool-or-int"
                    | "--path"
                    | "--expiry-date"
                    | "--fixed-value"
                    | "--all"
            ) || token.starts_with("--type=")
                || token.starts_with("--default=")
            {
                at += 1;
            } else {
                saw_write_or_unknown_flag = true;
                at += 1;
            }
        }
        let pos_count = args.len().saturating_sub(at);
        let pos_has_flag = !saw_ddash
            && args[at..]
                .iter()
                .any(|w| w.value.as_deref().is_some_and(|v| v.starts_with('-')));
        let is_pure_read = !saw_write_or_unknown_flag
            && !pos_has_flag
            && match read_action {
                Some(true) => pos_count == 0,
                Some(false) => matches!(pos_count, 1..=2),
                None => false,
            };
        if !is_pure_read {
            for path in explicit_files.iter().flatten() {
                self.emit_operand(path, git_cwd, "write")?;
            }
        }
        if has_local {
            let mut candidate_dirs: Vec<&Path> = Vec::new();
            if let Some(dir) = git_cwd.current.as_deref() {
                candidate_dirs.push(dir);
            }
            for dir in &git_cwd.possible_dirs {
                if !candidate_dirs.contains(&dir.as_path()) {
                    candidate_dirs.push(dir.as_path());
                }
            }
            let mut unresolved_local = candidate_dirs.is_empty() || git_cwd.has_prior_mutation;
            for dir in candidate_dirs {
                match resolve_git_local_config(dir, git_dir, self.home) {
                    Some(paths) => {
                        for path in paths {
                            let display = path.to_string_lossy();
                            self.push_access_in(&display, &git_cwd.base, "read")?;
                            if !is_pure_read {
                                self.push_access_in(&display, &git_cwd.base, "write")?;
                            }
                        }
                    }
                    None => unresolved_local = true,
                }
            }
            if unresolved_local {
                self.program.unresolved_read = true;
                if !is_pure_read {
                    self.program.unresolved_write = true;
                }
            }
        }
        if unmodeled_scope || (!has_local && explicit_files.is_empty()) {
            self.program.unresolved_read = true;
            if !is_pure_read {
                self.program.unresolved_write = true;
            }
        }
        Ok(())
    }

    fn scan_git_globals<'b>(
        &mut self,
        args: &'b [Word],
        git_cwd: &mut BashCwd,
        git_dir: &mut Option<String>,
    ) -> Result<Option<(&'b str, &'b [Word])>, ToolError> {
        let mut at = 0;
        while at < args.len() {
            if let Some((step, dir)) = flag_value(args, at, Some(('C', "Cc")), Some("work-tree")) {
                self.apply_chdir(dir, git_cwd)?;
                at += step;
            } else if let Some((step, dir)) = flag_value(args, at, None, Some("git-dir")) {
                if let Some(dir) = dir {
                    *git_dir = Some(dir.to_owned());
                    self.emit_operand(dir, git_cwd, "read")?;
                }
                at += step;
            } else if let Some(step) = git_global_flag_step(&args[at]) {
                at += step;
            } else {
                return Ok(args[at].value.as_deref().map(|sub| (sub, &args[at + 1..])));
            }
        }
        Ok(None)
    }

    fn apply_chdir(
        &mut self,
        dir: Option<&str>,
        target_cwd: &mut BashCwd,
    ) -> Result<(), ToolError> {
        if let Some(dir) = dir {
            self.emit_operand(dir, target_cwd, "read")?;
            target_cwd.chdir(dir, self.home, true)?;
        } else {
            target_cwd.mark_unknown();
        }
        Ok(())
    }
}

const MAX_POSSIBLE_DIRS: usize = 4;

fn unit_is_read_only(unit: &Unit) -> bool {
    match unit.read_only {
        ReadOnlyVerdict::Explicit(v) => v,
        ReadOnlyVerdict::DeferToPosix => {
            unit.argv.as_deref().is_some_and(crate::readonly::read_only)
        }
    }
}

fn read_small_git_pointer(path: &Path) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    file.take(4096).read_to_string(&mut buf).ok()?;
    Some(buf.trim().to_owned())
}

/// Resolves the actual local Git config file(s) for `git config --local`, following
/// `.git` pointer files and `commondir` in linked worktrees and parent repository lookup.
pub(crate) fn resolve_git_local_config(
    start_dir: &Path,
    git_dir: Option<&str>,
    home: &Path,
) -> Option<Vec<PathBuf>> {
    let dot_git = match git_dir {
        Some(gd) => Access::new(gd, start_dir, home, None, "read").ok()?.lexical,
        None => {
            let mut cursor = Some(start_dir);
            let mut found = None;
            while let Some(dir) = cursor {
                let candidate = dir.join(".git");
                if candidate.symlink_metadata().is_ok() {
                    found = Some(candidate);
                    break;
                }
                if dir.join("HEAD").is_file()
                    && dir.join("config").is_file()
                    && dir.join("objects").is_dir()
                {
                    found = Some(dir.to_owned());
                    break;
                }
                cursor = dir.parent();
            }
            found?
        }
    };
    let actual_git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let content = read_small_git_pointer(&dot_git)?;
        let target = content.strip_prefix("gitdir:")?.trim();
        if target.is_empty() {
            return None;
        }
        let parent = dot_git.parent()?;
        Access::new(target, parent, home, None, "read")
            .ok()?
            .lexical
    } else {
        return None;
    };
    let commondir_file = actual_git_dir.join("commondir");
    let common_dir = match commondir_file.symlink_metadata() {
        Ok(_) => {
            let rel = read_small_git_pointer(&commondir_file)?;
            if rel.is_empty() {
                return None;
            }
            Access::new(&rel, &actual_git_dir, home, None, "read")
                .ok()?
                .lexical
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => actual_git_dir.clone(),
        Err(_) => return None,
    };
    let mut configs = vec![common_dir.join("config")];
    if common_dir != actual_git_dir {
        configs.push(actual_git_dir.join("config.worktree"));
    }
    Some(configs)
}

#[derive(Clone, PartialEq, Eq)]
struct BashCwd {
    base: PathBuf,
    current: Option<PathBuf>,
    possible_dirs: Vec<PathBuf>,
    stack: Vec<Option<PathBuf>>,
    created_dirs: Rc<HashSet<PathBuf>>,
    has_prior_mutation: bool,
    path_tainted: bool,
}

impl BashCwd {
    fn new(cwd: &Path) -> Self {
        Self {
            base: cwd.to_owned(),
            current: Some(cwd.to_owned()),
            possible_dirs: Vec::new(),
            stack: Vec::new(),
            created_dirs: Rc::new(HashSet::new()),
            has_prior_mutation: false,
            path_tainted: false,
        }
    }

    fn from_optional(
        current: Option<PathBuf>,
        possible_dirs: Vec<PathBuf>,
        base: PathBuf,
        path_tainted: bool,
        has_prior_mutation: bool,
    ) -> Self {
        Self {
            base,
            current,
            possible_dirs,
            stack: Vec::new(),
            created_dirs: Rc::new(HashSet::new()),
            has_prior_mutation,
            path_tainted,
        }
    }

    fn mark_unknown(&mut self) {
        self.current = None;
        self.possible_dirs.clear();
        self.stack.clear();
    }

    fn set_known(&mut self, dir: PathBuf) {
        self.current = Some(dir);
        self.possible_dirs.clear();
    }

    fn push_possible_dir(&mut self, dir: PathBuf) {
        if self.possible_dirs.len() < MAX_POSSIBLE_DIRS && !self.possible_dirs.contains(&dir) {
            self.possible_dirs.push(dir);
        }
    }

    fn record_created_dir(&mut self, path: &str, home: &Path) -> Result<(), ToolError> {
        let base = match &self.current {
            Some(dir) => dir.as_path(),
            None if is_absolute_or_home(path) => self.base.as_path(),
            None => return Ok(()),
        };
        let lexical = Access::new(path, base, home, None, "write")?.lexical;
        Rc::make_mut(&mut self.created_dirs).insert(lexical);
        Ok(())
    }

    fn record_mutation(&mut self) {
        self.has_prior_mutation = true;
        if !self.created_dirs.is_empty() {
            Rc::make_mut(&mut self.created_dirs).clear();
        }
    }

    fn is_verified_dir(&self, lexical: &Path) -> bool {
        self.created_dirs.contains(lexical) || (!self.has_prior_mutation && lexical.is_dir())
    }

    fn chdir(&mut self, path: &str, home: &Path, strict_wrapper: bool) -> Result<(), ToolError> {
        if let Some(old) = self.current.clone() {
            let lexical = Access::new(path, &old, home, None, "read")?.lexical;
            if self.is_verified_dir(&lexical) {
                self.current = Some(lexical);
                self.possible_dirs.clear();
            } else {
                self.current = None;
                self.stack.clear();
                self.possible_dirs.clear();
                if !strict_wrapper {
                    self.push_possible_dir(old);
                }
                self.push_possible_dir(lexical);
            }
            return Ok(());
        }
        if is_absolute_or_home(path) {
            let lexical = Access::new(path, &self.base, home, None, "read")?.lexical;
            if self.is_verified_dir(&lexical) {
                self.current = Some(lexical);
                self.possible_dirs.clear();
            } else {
                self.stack.clear();
                if strict_wrapper {
                    self.possible_dirs.clear();
                }
                self.push_possible_dir(lexical);
            }
            return Ok(());
        }
        let existing = self.possible_dirs.clone();
        if strict_wrapper {
            self.possible_dirs.clear();
        }
        for cand in existing {
            let lexical = Access::new(path, &cand, home, None, "read")?.lexical;
            self.push_possible_dir(lexical);
        }
        Ok(())
    }

    fn pushd(&mut self, path: &str, home: &Path) -> Result<(), ToolError> {
        let prev = self.current.clone();
        self.chdir(path, home, false)?;
        if self.current.is_some() {
            self.stack.push(prev);
        }
        Ok(())
    }

    fn popd(&mut self) {
        if let Some(saved) = self.stack.pop() {
            self.current = saved;
            if self.current.is_some() {
                self.possible_dirs.clear();
            }
        } else {
            self.mark_unknown();
        }
    }

    fn swap_top(&mut self) {
        if let Some(top) = self.stack.pop() {
            let prev = std::mem::replace(&mut self.current, top);
            self.stack.push(prev);
            if self.current.is_some() {
                self.possible_dirs.clear();
            }
        } else {
            self.mark_unknown();
        }
    }
}

fn is_tainting_git_env(name: &str) -> bool {
    name.starts_with("GIT_")
        && !name.starts_with("GIT_AUTHOR_")
        && !name.starts_with("GIT_COMMITTER_")
        && !matches!(
            name,
            "GIT_PAGER" | "GIT_INDEX_FILE" | "GIT_TERMINAL_PROMPT" | "GIT_OPTIONAL_LOCKS"
        )
}

fn is_inline_command_value(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        v.chars().any(|c| {
            c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>' | '<' | '`' | '$' | '(' | ')')
        })
    })
}

fn assignment_var_name(text: &str) -> &str {
    let lhs = text.split_once('=').map_or(text, |(name, _)| name);
    lhs.strip_suffix('+').unwrap_or(lhs)
}

fn has_declaration_flag(
    node: Node<'_>,
    source: &str,
    variables: &BTreeMap<String, String>,
    flag: char,
) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "variable_assignment" {
            break;
        }
        let Some(decoded) = decode(node_text(child, source), variables) else {
            continue;
        };
        if decoded == "--" || !is_flag(&decoded, false) {
            break;
        }
        if !decoded.starts_with("--") && decoded.contains(flag) {
            return true;
        }
    }
    false
}

fn declaration_exports(node: Node<'_>, source: &str, variables: &BTreeMap<String, String>) -> bool {
    let Some(kw) = node.child(0).map(|c| node_text(c, source)) else {
        return false;
    };
    if kw == "export" {
        return !has_declaration_flag(node, source, variables, 'n');
    }
    matches!(kw, "declare" | "typeset") && has_declaration_flag(node, source, variables, 'x')
}

fn child_taints_env(
    child: Node<'_>,
    source: &str,
    variables: &BTreeMap<String, String>,
    exporting: bool,
) -> bool {
    let text = node_text(child, source);
    if child.kind() == "variable_assignment" {
        let name = assignment_var_name(text);
        return name.eq_ignore_ascii_case("PATH") || (exporting && is_tainting_git_env(name));
    }
    let Some(decoded) = decode(text, variables) else {
        return true;
    };
    if decoded.starts_with('-') {
        return decoded.contains('n');
    }
    let name = assignment_var_name(&decoded);
    name.eq_ignore_ascii_case("PATH") || (exporting && is_tainting_git_env(name))
}

fn declaration_taints_env(
    node: Node<'_>,
    source: &str,
    variables: &BTreeMap<String, String>,
) -> bool {
    let exporting =
        node.kind() == "declaration_command" && declaration_exports(node, source, variables);
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .any(|child| child_taints_env(child, source, variables, exporting))
}

fn declaration_has_inline_git_ext_diff(
    node: Node<'_>,
    source: &str,
    variables: &BTreeMap<String, String>,
) -> bool {
    if node.kind() != "declaration_command" {
        return false;
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).any(|child| {
        if child.kind() == "variable_assignment" {
            return false;
        }
        decode(node_text(child, source), variables)
            .and_then(|d| d.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
            .is_some_and(|(k, v)| {
                k.strip_suffix('+').unwrap_or(&k) == "GIT_EXTERNAL_DIFF"
                    && is_inline_command_value(Some(&v))
            })
    })
}

fn words_have_short_flag(args: &[Word], flag: char) -> bool {
    args.iter()
        .take_while(|w| w.value.as_deref() != Some("--"))
        .any(|w| {
            w.value
                .as_deref()
                .is_some_and(|t| is_flag(t, false) && !t.starts_with("--") && t.contains(flag))
        })
}

fn command_exports(head: &str, args: &[Word]) -> bool {
    if head == "export" {
        return !words_have_short_flag(args, 'n');
    }
    matches!(head, "declare" | "typeset") && words_have_short_flag(args, 'x')
}

fn command_touches_path(head: &str, args: &[Word]) -> bool {
    if head == "printf" {
        return args.iter().enumerate().any(|(at, word)| {
            let Some(token) = word.value.as_deref() else {
                return true;
            };
            printf_v_target(args, at, token)
                .is_some_and(|(_, var)| var.is_none_or(|v| v.eq_ignore_ascii_case("PATH")))
        });
    }
    if !matches!(
        head,
        "export" | "declare" | "typeset" | "local" | "readonly" | "unset"
    ) {
        return false;
    }
    let exporting = command_exports(head, args);
    args.iter().any(|word| {
        let Some(token) = word.value.as_deref() else {
            return true;
        };
        if token.starts_with('-') {
            return false;
        }
        let name = assignment_var_name(token);
        name.eq_ignore_ascii_case("PATH") || (exporting && is_tainting_git_env(name))
    })
}

fn is_env_clear_flag(token: &str) -> bool {
    matches!(token, "-" | "-i" | "--ignore-environment")
        || short_cluster_has_flag(token, "i", ENV_SHORT_VALUE_FLAGS)
}

fn inspect_env_word(prefix: &[Word], at: usize, token: &str) -> (usize, bool, bool, bool) {
    if is_env_clear_flag(token) {
        let step = if token == "-" {
            1
        } else {
            wrapper_flag_step("env", token).unwrap_or(1)
        };
        return (step, true, true, false);
    }
    if let Some((step, _)) = flag_value(prefix, at, Some(('P', ENV_SHORT_VALUE_FLAGS)), None) {
        return (step, true, true, false);
    }
    if let Some((step, var)) = flag_value(
        prefix,
        at,
        Some(('u', ENV_SHORT_VALUE_FLAGS)),
        Some("unset"),
    ) {
        let taints = var.is_none_or(|v| v.eq_ignore_ascii_case("PATH"));
        return (step, taints, true, false);
    }
    if !token.starts_with('-')
        && let Some((name, val)) = token.split_once('=')
    {
        let inline_git_diff = name == "GIT_EXTERNAL_DIFF" && is_inline_command_value(Some(val));
        return (1, name.eq_ignore_ascii_case("PATH"), true, inline_git_diff);
    }
    let step = if token.starts_with('-') {
        wrapper_flag_step("env", token).unwrap_or(1)
    } else {
        1
    };
    (step, false, false, false)
}

fn inspect_env_prefix(prefix: &[Word]) -> (bool, bool, bool) {
    let mut taints_path = false;
    let mut has_assign = false;
    let mut inline_git_diff = false;
    let mut at = 0;
    while let Some(word) = prefix.get(at) {
        let Some(token) = word.value.as_deref() else {
            return (true, true, false);
        };
        if token == "--" {
            break;
        }
        let (step, taints, assigns, git_diff) = inspect_env_word(prefix, at, token);
        taints_path |= taints;
        has_assign |= assigns;
        inline_git_diff |= git_diff;
        at += step;
    }
    (taints_path, has_assign, inline_git_diff)
}

fn is_cd_flag(token: &str) -> bool {
    token.strip_prefix('-').is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| matches!(c, 'L' | 'P' | 'e' | '@'))
    })
}

fn is_dir_stack_index(token: &str) -> bool {
    token
        .strip_prefix(['+', '-'])
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn is_absolute_or_home(value: &str) -> bool {
    value.starts_with('/')
        || value == "~"
        || value.starts_with("~/")
        || value.starts_with("~\\")
        || {
            let bytes = value.as_bytes();
            bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\')
        }
}

fn is_skipped_command_child(kind: &str) -> bool {
    matches!(
        kind,
        "variable_assignment" | "file_redirect" | "heredoc_redirect"
    )
}

fn join_raw_words(words: &[Word]) -> String {
    words
        .iter()
        .map(|w| w.raw.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn redirect_is_write(node: Node<'_>, op: &str, source: &str) -> bool {
    if op.contains('>') {
        return true;
    }
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| child.kind() == "ERROR" && node_text(child, source).contains('>'))
}

fn heredoc_start_and_body(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let mut cursor = node.walk();
    let (mut start, mut body) = (None, None);
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "heredoc_start" => start = Some(child),
            "heredoc_body" => body = Some(child),
            _ => {}
        }
    }
    start.zip(body)
}

fn push_escaped_char(buf: &mut String, next: char, keep_other_backslash: bool) -> bool {
    if keep_other_backslash && !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
        buf.push('\\');
    }
    if next != '\n' {
        buf.push(next);
        return true;
    }
    false
}

fn read_backtick_payload(chars: &mut std::str::Chars<'_>) -> Option<String> {
    let mut payload = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            return Some(payload);
        }
        if c == '\\' {
            let next = chars.next()?;
            if !matches!(next, '$' | '`' | '\\' | '\n') {
                payload.push('\\');
            }
            if next != '\n' {
                payload.push(next);
            }
        } else {
            payload.push(c);
        }
    }
    None
}

fn extract_backticks_from_slice(text: &str, payloads: &mut Vec<String>) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let _ = chars.next();
        } else if c == '`' {
            match read_backtick_payload(&mut chars) {
                Some(payload) => payloads.push(payload),
                None => return true,
            }
        }
    }
    false
}

fn collect_heredoc_backticks(body: Node<'_>, source: &str) -> (Vec<String>, bool) {
    let mut cursor = body.walk();
    let mut payloads = Vec::new();
    let mut at = body.start_byte();
    let end = body.end_byte();
    for child in body.named_children(&mut cursor) {
        if child.kind() != "command_substitution" {
            continue;
        }
        if child.start_byte() > at
            && extract_backticks_from_slice(&source[at..child.start_byte()], &mut payloads)
        {
            return (payloads, true);
        }
        at = child.end_byte().max(at);
    }
    let unterminated = at < end && extract_backticks_from_slice(&source[at..end], &mut payloads);
    (payloads, unterminated)
}

fn redirect_operator<'a>(node: Node<'a>, source: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| !child.is_named())
        .find(|child| {
            let op = node_text(*child, source);
            op.contains('>') || op.contains('<')
        })
}

fn is_fd_target(value: &str) -> bool {
    if value == "-" {
        return true;
    }
    let digits = value.strip_suffix('-').unwrap_or(value);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn is_decodable_redirect_target(kind: &str) -> bool {
    matches!(
        kind,
        "word"
            | "number"
            | "file_descriptor"
            | "string"
            | "raw_string"
            | "concatenation"
            | "simple_expansion"
            | "expansion"
    )
}

fn is_safe_redirect_sink(op: &str, value: &str, write: bool) -> bool {
    let fd_op = if write { ">&" } else { "<&" };
    (op == fd_op && is_fd_target(value))
        || matches!(value, "/dev/null" | "/dev/stdout" | "/dev/stderr")
        || (!write && value == "/dev/stdin")
}

fn is_wrapper(head: &str, words: &[Word], payload: Option<usize>, inline: Option<usize>) -> bool {
    payload.is_some()
        || inline.is_some()
        || head == "eval"
        || (head == "trap" && trap_action_index(words).is_some())
        || has_find_exec(head, words)
        || find_env_split(head, words).is_some()
        || crate::powershell::is_wrapper_name(head)
}

fn has_find_exec(head: &str, words: &[Word]) -> bool {
    head == "find"
        && words[1..].iter().any(|w| {
            matches!(
                w.value.as_deref(),
                Some("-exec" | "-execdir" | "-ok" | "-okdir")
            )
        })
}

fn skips_outer_operands(head: &str, inline: Option<usize>) -> bool {
    matches!(head, "command" | "exec" | "env" | "sudo" | "xargs" | "eval")
        || inline.is_some()
        || crate::powershell::is_wrapper_name(head)
}

fn git_global_flag_step(word: &Word) -> Option<usize> {
    let token = word.value.as_deref().unwrap_or(&word.raw);
    if matches!(
        token,
        "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
    ) {
        Some(2)
    } else if token.starts_with('-') {
        Some(1)
    } else {
        None
    }
}

fn command_head(first: &Word) -> &str {
    let head = first.value.as_deref().unwrap_or(&first.raw);
    Path::new(head)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(head)
}

fn unit_values(first: &Word, head: &str, rest: &[Word], typed: &str) -> Vec<String> {
    let mut values = vec![typed.to_owned()];
    if let Some(value) = &first.value {
        let args = rest
            .iter()
            .map(|w| w.raw.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        values.push(format!("{value} {args}").trim_end().into());
        values.push(format!("{head} {args}").trim_end().into());
    }
    values
}

fn inline_script_index(head: &str, words: &[Word]) -> Option<usize> {
    matches!(head, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
        .then(|| {
            words.iter().position(|w| {
                w.value
                    .as_deref()
                    .is_some_and(|s| s.starts_with('-') && s.contains('c'))
            })
        })
        .flatten()
        .map(|at| at + 1)
}

const SIMPLE_WRITE_SPECS: &[(&[&str], &str, &[&str])] = &[
    (&["touch"], "dtr", &["date", "reference"]),
    (&["mkdir"], "m", &["mode"]),
    (&["rm", "rmdir", "tee"], "", &[]),
    (&["truncate"], "sr", &["size", "reference"]),
];

const SIMPLE_READ_SPECS: &[(&[&str], &str, &[&str])] = &[
    (
        &[
            "cat",
            "realpath",
            "readlink",
            "dirname",
            "md5sum",
            "sha1sum",
            "sha224sum",
            "sha256sum",
            "sha384sum",
            "sha512sum",
            "cd",
            "pushd",
        ],
        "",
        &[],
    ),
    (&["head"], "nc", &["lines", "bytes"]),
    (&["tail"], "ncs", &["lines", "bytes", "sleep-interval"]),
    (&["less"], "hpjP", &["pattern", "tag"]),
    (&["more"], "n", &["lines"]),
    (&["wc"], "", &["files0-from"]),
    (&["stat"], "c", &["format", "printf"]),
    (&["file"], "Fm", &["separator", "magic-file"]),
    (
        &["diff"],
        "LFIxU",
        &[
            "label",
            "ifdef",
            "ignore-matching-lines",
            "exclude",
            "unified",
        ],
    ),
    (
        &["ls"],
        "TIw",
        &["ignore", "hide", "tabsize", "width", "color", "time-style"],
    ),
    (&["strings"], "nte", &["bytes", "radix", "encoding"]),
    (&["hexdump"], "ens", &["length", "skip"]),
    (
        &["od"],
        "AtNjS",
        &[
            "address-radix",
            "format",
            "read-bytes",
            "skip-bytes",
            "strings",
        ],
    ),
    (&["base64"], "w", &["wrap"]),
    (
        &["nl"],
        "swvibhfn",
        &[
            "number-separator",
            "number-width",
            "starting-line-number",
            "line-increment",
            "body-numbering",
            "header-numbering",
            "footer-numbering",
            "number-format",
        ],
    ),
    (&["paste"], "d", &["delimiters"]),
    (
        &["column"],
        "socN",
        &[
            "separator",
            "output-separator",
            "output-width",
            "table-columns",
        ],
    ),
    (
        &["cut"],
        "dfbc",
        &["delimiter", "fields", "bytes", "characters"],
    ),
    (&["basename"], "s", &["suffix"]),
    (&["md5"], "s", &[]),
    (&["shasum"], "a", &["algorithm"]),
];

fn lookup_spec<'a>(
    head: &str,
    table: &'a [(&[&str], &'a str, &'a [&'a str])],
) -> Option<(&'a str, &'a [&'a str])> {
    table
        .iter()
        .find(|(names, _, _)| names.contains(&head))
        .map(|(_, short, long)| (*short, *long))
}

#[derive(Default)]
struct OperandScan<'a> {
    paths: Vec<(&'a str, &'static str)>,
    unresolved_read: bool,
    unresolved_write: bool,
}

impl<'a> OperandScan<'a> {
    fn write(&mut self, target: Option<&'a str>) {
        match target {
            Some(path) => self.paths.push((path, "write")),
            None => self.unresolved_write = true,
        }
    }

    fn writes(targets: impl IntoIterator<Item = Option<&'a str>>) -> Self {
        let mut scan = Self::default();
        for target in targets {
            scan.write(target);
        }
        scan
    }
}

fn command_operands<'a>(head: &str, args: &'a [Word]) -> OperandScan<'a> {
    if let Some((short, long)) = lookup_spec(head, SIMPLE_WRITE_SPECS) {
        return OperandScan::writes(positional_args(args, short, long));
    }
    if let Some(out) = structured_write_operands(head, args) {
        return out;
    }
    if let Some((short, long)) = lookup_spec(head, SIMPLE_READ_SPECS) {
        let pos = positional_args(args, short, long);
        let unresolved_read = !matches!(head, "cd" | "pushd")
            && (pos.iter().any(Option::is_none) || has_unresolved_read_flag(head, args));
        return OperandScan {
            paths: pos.into_iter().flatten().map(|p| (p, "read")).collect(),
            unresolved_read,
            unresolved_write: false,
        };
    }
    let (paths, unresolved_read) = structured_read_operands_with_unresolved(head, args);
    OperandScan {
        paths,
        unresolved_read,
        unresolved_write: false,
    }
}

fn has_unresolved_read_flag(head: &str, args: &[Word]) -> bool {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if word.value.as_deref() == Some("--") {
            break;
        }
        if word.value.is_none() && word.raw.starts_with('-') && word.raw != "-" {
            return true;
        }
        if head == "wc"
            && let Some((step, val)) = flag_value(args, at, None, Some("files0-from"))
        {
            if val.is_none() {
                return true;
            }
            at += step;
            continue;
        }
        at += 1;
    }
    false
}

fn structured_write_operands<'a>(head: &str, args: &'a [Word]) -> Option<OperandScan<'a>> {
    match head {
        "chmod" => Some(chmod_operands(args)),
        "chown" | "chgrp" => Some(chown_operands(args)),
        "cp" | "mv" | "ln" | "install" => Some(copy_operands(head, args)),
        "dd" => Some(dd_operands(args)),
        "sed" => Some(sed_operands(args)),
        "sort" | "tree" => Some(output_flag_operands(head, args)),
        "find" => Some(find_operands(args)),
        _ => None,
    }
}

fn structured_read_operands_with_unresolved<'a>(
    head: &str,
    args: &'a [Word],
) -> (Vec<(&'a str, &'static str)>, bool) {
    match head {
        "grep" | "egrep" | "fgrep" | "rg" => grep_operands_with_unresolved(args),
        "jq" => jq_operands_with_unresolved(args),
        "uniq" => uniq_operands_with_unresolved(args),
        _ => (Vec::new(), false),
    }
}

fn is_flag(token: &str, literal: bool) -> bool {
    !literal && token.starts_with('-') && token != "-"
}

fn option_takes_next(token: &str, short_val: &str, long_val: &[&str]) -> bool {
    if let Some(name) = token.strip_prefix("--") {
        return !name.contains('=') && long_val.contains(&name);
    }
    let cluster = token.trim_start_matches('-');
    let Some(pos) = cluster.find(|c| short_val.contains(c)) else {
        return false;
    };
    let len = cluster[pos..].chars().next().map_or(0, char::len_utf8);
    pos + len == cluster.len()
}

fn walk_flags(args: &[Word], mut on_flag: impl FnMut(usize, &str) -> usize) -> Vec<Option<&str>> {
    let mut pos = Vec::new();
    let (mut at, mut literal) = (0, false);
    while let Some(word) = args.get(at) {
        let token = flag_token(word);
        if !literal && token == "--" {
            literal = true;
            at += 1;
        } else if is_flag(token, literal) {
            at += on_flag(at, token);
        } else {
            pos.push(word.value.as_deref());
            at += 1;
        }
    }
    pos
}

fn positional_args<'a>(
    args: &'a [Word],
    short_val: &str,
    long_val: &[&str],
) -> Vec<Option<&'a str>> {
    walk_flags(args, |_, token| {
        if option_takes_next(token, short_val, long_val) {
            2
        } else {
            1
        }
    })
}

fn flag_value<'a>(
    args: &'a [Word],
    at: usize,
    short: Option<(char, &str)>,
    long: Option<&str>,
) -> Option<(usize, Option<&'a str>)> {
    let word = args.get(at)?;
    let token = flag_token(word);
    let (step, value) = if token.starts_with("--") {
        long_flag_value(args, at, token, long?)
    } else {
        let (ch, stop) = short?;
        short_flag_value(args, at, token, ch, stop)
    }?;
    Some((step, value.filter(|_| word.value.is_some())))
}

fn flag_token(word: &Word) -> &str {
    word.value
        .as_deref()
        .unwrap_or_else(|| word.raw.trim_start_matches(['"', '\'']))
}

fn long_flag_value<'a>(
    args: &'a [Word],
    at: usize,
    token: &'a str,
    long: &str,
) -> Option<(usize, Option<&'a str>)> {
    let rest = token.strip_prefix("--")?;
    if rest == long {
        return Some((2, args.get(at + 1).and_then(|w| w.value.as_deref())));
    }
    rest.strip_prefix(long)?
        .strip_prefix('=')
        .map(|v| (1, Some(v)))
}

fn short_flag_value<'a>(
    args: &'a [Word],
    at: usize,
    token: &'a str,
    short: char,
    stop: &str,
) -> Option<(usize, Option<&'a str>)> {
    let cluster = token.strip_prefix('-')?;
    let pos = cluster.find(short)?;
    if cluster[..pos].chars().any(|c| stop.contains(c)) {
        return None;
    }
    let tail = &cluster[pos + short.len_utf8()..];
    if tail.is_empty() {
        Some((2, args.get(at + 1).and_then(|w| w.value.as_deref())))
    } else {
        Some((1, Some(tail)))
    }
}

fn has_flag_before_ddash(args: &[Word], target: &str) -> bool {
    args.iter()
        .map(|w| w.value.as_deref().unwrap_or(&w.raw))
        .take_while(|t| *t != "--")
        .any(|t| t == target || t.starts_with(&format!("{target}=")))
}

fn chmod_operands(args: &[Word]) -> OperandScan<'_> {
    let (mut references, mut has_mode) = (Vec::new(), false);
    let pos = walk_flags(args, |at, token| {
        chmod_flag(args, at, token, &mut has_mode, &mut references)
    });
    let mut scan = OperandScan::writes(pos.into_iter().skip(usize::from(!has_mode)));
    scan.paths.extend(references);
    scan
}

fn chmod_flag<'a>(
    args: &'a [Word],
    at: usize,
    token: &str,
    has_mode: &mut bool,
    out: &mut Vec<(&'a str, &'static str)>,
) -> usize {
    if let Some((step, file)) = flag_value(args, at, None, Some("reference")) {
        *has_mode = true;
        if let Some(file) = file {
            out.push((file, "read"));
        }
        return step;
    }
    if !*has_mode && !is_chmod_option(token) {
        *has_mode = true;
    }
    1
}

fn is_chmod_option(token: &str) -> bool {
    if let Some(long) = token.strip_prefix("--") {
        return matches!(
            long,
            "recursive"
                | "silent"
                | "quiet"
                | "verbose"
                | "changes"
                | "no-preserve-root"
                | "preserve-root"
        );
    }
    token
        .strip_prefix('-')
        .is_some_and(|c| !c.is_empty() && c.chars().all(|ch| "RfhvcHLP".contains(ch)))
}

fn chown_operands(args: &[Word]) -> OperandScan<'_> {
    let skip = usize::from(!has_flag_before_ddash(args, "--reference"));
    OperandScan::writes(
        positional_args(args, "", &["reference"])
            .into_iter()
            .skip(skip),
    )
}

struct CopyScan<'a> {
    out: OperandScan<'a>,
    pos: Vec<Option<&'a str>>,
    has_target: bool,
    dir_mode: bool,
}

fn copy_operands<'a>(head: &str, args: &'a [Word]) -> OperandScan<'a> {
    let CopyScan {
        mut out,
        pos,
        has_target,
        dir_mode,
    } = scan_copy_args(head, args);
    let first_target = if has_target {
        pos.len()
    } else if dir_mode {
        0
    } else {
        pos.len().saturating_sub(1)
    };
    let (sources, targets) = pos.split_at(first_target);
    out.paths
        .extend(sources.iter().flatten().map(|p| (*p, "read")));
    for target in targets {
        out.write(*target);
    }
    out
}

fn scan_copy_args<'a>(head: &str, args: &'a [Word]) -> CopyScan<'a> {
    let (short_val, stop, long_val): (&str, &str, &[&str]) = if head == "install" {
        ("mogS", "tmogS", &["mode", "owner", "group", "suffix"])
    } else {
        ("S", "tS", &["suffix"])
    };
    let (mut out, mut has_target, mut dir_mode) = (OperandScan::default(), false, false);
    let pos = walk_flags(args, |at, token| {
        if let Some((step, dir)) = flag_value(args, at, Some(('t', stop)), None)
            .or_else(|| long_prefix_flag_value(args, at, "target-directory", 1))
        {
            has_target = true;
            out.write(dir);
            return step;
        }
        dir_mode |= head == "install" && copy_install_dir_flag(token);
        if option_takes_next(token, short_val, long_val) {
            2
        } else {
            1
        }
    });
    CopyScan {
        out,
        pos,
        has_target,
        dir_mode,
    }
}

fn copy_install_dir_flag(token: &str) -> bool {
    token == "--directory" || (!token.starts_with("--") && token.contains('d'))
}

fn dd_operands(args: &[Word]) -> OperandScan<'_> {
    let mut scan = OperandScan::default();
    for word in args {
        let Some(val) = word.value.as_deref() else {
            scan.unresolved_write |= flag_token(word).starts_with("of=");
            continue;
        };
        if let Some(path) = val.strip_prefix("of=") {
            scan.write(Some(path));
        } else if let Some(path) = val.strip_prefix("if=") {
            scan.paths.push((path, "read"));
        }
    }
    scan
}

#[derive(Default)]
struct SedState<'a> {
    in_place: bool,
    has_script: bool,
    scripts: Vec<&'a str>,
    scan: OperandScan<'a>,
}

fn sed_operands(args: &[Word]) -> OperandScan<'_> {
    let mut state = SedState::default();
    let pos = walk_flags(args, |at, token| sed_flag(args, at, token, &mut state));
    let non_empty: Vec<Option<&str>> = pos.into_iter().filter(|v| *v != Some("")).collect();
    let skip = usize::from(!state.has_script);
    if !state.has_script
        && let Some(Some(script)) = non_empty.first()
    {
        state.scripts.push(script);
    }
    for target in &non_empty[skip.min(non_empty.len())..] {
        match target {
            _ if state.in_place => state.scan.write(*target),
            Some(path) => state.scan.paths.push((path, "read")),
            None => state.scan.unresolved_read = true,
        }
    }
    for script in state.scripts {
        inspect_sed_script(script, &mut state.scan);
    }
    state.scan
}

fn sed_flag<'a>(args: &'a [Word], at: usize, token: &str, state: &mut SedState<'a>) -> usize {
    if matches_long_prefix(token, "in-place", 1).is_some() {
        state.in_place = true;
        return 1;
    }
    if let Some((step, expr)) = long_prefix_flag_value(args, at, "expression", 1) {
        state.has_script = true;
        if let Some(expr) = expr {
            state.scripts.push(expr);
        }
        return step;
    }
    if let Some((step, file)) = flag_value(args, at, None, Some("file")) {
        state.has_script = true;
        if let Some(file) = file {
            state.scan.paths.push((file, "read"));
        } else {
            state.scan.unresolved_read = true;
        }
        return step;
    }
    if args.get(at).is_some_and(|w| w.value.is_none()) {
        state.scan.unresolved_read = true;
        return 1;
    }
    if let Some(decoded) = args.get(at).and_then(|w| w.value.as_deref())
        && !decoded.starts_with("--")
        && let Some(cluster) = decoded.strip_prefix('-')
    {
        return sed_short_cluster(args, at, cluster, state);
    }
    1
}

fn sed_short_cluster<'a>(
    args: &'a [Word],
    at: usize,
    cluster: &'a str,
    state: &mut SedState<'a>,
) -> usize {
    for (idx, ch) in cluster.char_indices() {
        let tail = &cluster[idx + ch.len_utf8()..];
        match ch {
            'i' => {
                state.in_place = true;
                return 1;
            }
            'e' => {
                state.has_script = true;
                let expr = (!tail.is_empty())
                    .then_some(tail)
                    .or_else(|| args.get(at + 1).and_then(|w| w.value.as_deref()));
                if let Some(expr) = expr {
                    state.scripts.push(expr);
                }
                return if tail.is_empty() { 2 } else { 1 };
            }
            'f' => {
                state.has_script = true;
                if let Some(file) = (!tail.is_empty())
                    .then_some(tail)
                    .or_else(|| args.get(at + 1).and_then(|w| w.value.as_deref()))
                {
                    state.scan.paths.push((file, "read"));
                } else {
                    state.scan.unresolved_read = true;
                }
                return if tail.is_empty() { 2 } else { 1 };
            }
            _ => {}
        }
    }
    1
}

struct SedCursor<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SedCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r')) {
            self.pos += 1;
        }
    }

    fn skip_digits(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
    }

    fn skip_bracket_class(&mut self) {
        if self.peek() == Some(b'^') {
            self.pos += 1;
        }
        if self.peek() == Some(b']') {
            self.pos += 1;
        }
        while let Some(b) = self.next_byte() {
            if b == b']' || b == b'\n' {
                break;
            }
        }
    }

    fn skip_delimited(&mut self, delim: u8, bracket_class: bool) {
        while let Some(b) = self.next_byte() {
            if b == delim || b == b'\n' {
                break;
            }
            if b == b'\\' {
                let _ = self.next_byte();
            } else if bracket_class && b == b'[' {
                self.skip_bracket_class();
            }
        }
    }

    fn skip_regex_addr(&mut self, delim: u8) {
        self.skip_delimited(delim, true);
        while matches!(self.peek(), Some(b'I' | b'M')) {
            self.pos += 1;
        }
    }

    fn skip_one_address(&mut self) -> bool {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return false;
        };
        if b.is_ascii_digit() {
            self.skip_digits();
            if self.peek() == Some(b'~') {
                self.pos += 1;
                self.skip_digits();
            }
            return true;
        }
        if matches!(b, b'$' | b'+' | b'~') {
            self.pos += 1;
            self.skip_digits();
            return true;
        }
        if b == b'/' {
            self.pos += 1;
            self.skip_regex_addr(b'/');
            return true;
        }
        if b == b'\\'
            && let Some(delim) = self.bytes.get(self.pos + 1).copied()
            && delim != b'\n'
        {
            self.pos += 2;
            self.skip_regex_addr(delim);
            return true;
        }
        false
    }

    fn skip_addresses(&mut self) {
        if self.skip_one_address() {
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
                let _ = self.skip_one_address();
            }
        }
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'!')) {
            self.pos += 1;
        }
    }

    fn take_rest_of_line(&mut self) -> &'a str {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\n' {
                break;
            }
            self.pos += 1;
        }
        let target = self.text[start..self.pos].trim_end_matches('\r');
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        target
    }

    fn skip_escaped_lines(&mut self) {
        while let Some(b) = self.next_byte() {
            if b == b'\\' {
                let _ = self.next_byte();
            } else if b == b'\n' {
                break;
            }
        }
    }

    fn skip_until_cmd_end(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b';' | b'\n' | b'}') {
                break;
            }
            self.pos += 1;
        }
    }

    fn scan_subst(&mut self, scan: &mut OperandScan<'a>) {
        let Some(delim) = self.next_byte().filter(|b| *b != b'\n') else {
            return;
        };
        self.skip_delimited(delim, true);
        self.skip_delimited(delim, false);
        while let Some(b) = self.peek() {
            if matches!(b, b';' | b'\n' | b'}') {
                break;
            }
            self.pos += 1;
            match b {
                b'e' => scan.unresolved_write = true,
                b'w' | b'W' => {
                    record_sed_write_target(self.take_rest_of_line(), scan);
                    return;
                }
                b'#' => {
                    let _ = self.take_rest_of_line();
                    return;
                }
                _ => {}
            }
        }
    }

    fn skip_separators(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b';' | b'\n' | b'}') {
                self.pos += 1;
            } else if b == b'#' {
                let _ = self.take_rest_of_line();
            } else {
                break;
            }
        }
    }
    fn skip_non_write_cmd(&mut self, cmd: u8) {
        match cmd {
            b'#' | b'r' | b'R' => {
                let _ = self.take_rest_of_line();
            }
            b'y' => {
                if let Some(delim) = self.next_byte().filter(|b| *b != b'\n') {
                    self.skip_delimited(delim, false);
                    self.skip_delimited(delim, false);
                }
            }
            b'a' | b'i' | b'c' => self.skip_escaped_lines(),
            b'b' | b't' | b'T' | b':' | b'q' | b'Q' | b'l' | b'L' => self.skip_until_cmd_end(),
            _ => {}
        }
    }

    fn dispatch_command(&mut self, cmd: u8, scan: &mut OperandScan<'a>) {
        match cmd {
            b'w' | b'W' => record_sed_write_target(self.take_rest_of_line(), scan),
            b'e' => {
                scan.unresolved_write = true;
                let _ = self.take_rest_of_line();
            }
            b's' => self.scan_subst(scan),
            _ => self.skip_non_write_cmd(cmd),
        }
    }
}

fn record_sed_write_target<'a>(target: &'a str, scan: &mut OperandScan<'a>) {
    if target.is_empty() {
        scan.unresolved_write = true;
    } else {
        scan.paths.push((target, "write"));
    }
}

fn inspect_sed_script<'a>(script: &'a str, scan: &mut OperandScan<'a>) {
    let mut cur = SedCursor::new(script);
    loop {
        cur.skip_separators();
        cur.skip_addresses();
        let Some(cmd) = cur.next_byte() else {
            break;
        };
        cur.dispatch_command(cmd, scan);
    }
}

fn output_flag_operands<'a>(head: &str, args: &'a [Word]) -> OperandScan<'a> {
    let (short_val, stop, long_val): (&str, &str, &[&str]) = if head == "sort" {
        (
            "ktST",
            "oktST",
            &[
                "key",
                "field-separator",
                "buffer-size",
                "temporary-directory",
            ],
        )
    } else {
        ("LPI", "oLPI", &[])
    };
    let mut scan = OperandScan::default();
    let pos = walk_flags(args, |at, token| {
        if args.get(at).is_some_and(|w| w.value.is_none()) {
            scan.unresolved_read = true;
        }
        if let Some((step, path)) =
            flag_value(args, at, Some(('o', stop)), Some("output")).or_else(|| {
                (head == "sort")
                    .then(|| long_prefix_flag_value(args, at, "output", 1))
                    .flatten()
            })
        {
            scan.write(path);
            return step;
        }
        if option_takes_next(token, short_val, long_val) {
            2
        } else {
            1
        }
    });
    scan.unresolved_read |= pos.iter().any(Option::is_none);
    scan.paths
        .extend(pos.into_iter().flatten().map(|p| (p, "read")));
    scan
}

struct FindExec<'a> {
    exec_dir: bool,
    words: &'a [Word],
}

fn find_exec_clauses(args: &[Word]) -> Vec<FindExec<'_>> {
    let mut clauses = Vec::new();
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if let Some(flag @ ("-exec" | "-execdir" | "-ok" | "-okdir")) = word.value.as_deref() {
            let start = at + 1;
            let end = args[start..]
                .iter()
                .position(|w| matches!(w.value.as_deref(), Some(";" | "+")))
                .map_or(args.len(), |rel| start + rel);
            if start < end {
                clauses.push(FindExec {
                    exec_dir: matches!(flag, "-execdir" | "-okdir"),
                    words: &args[start..end],
                });
            }
            at = (end + 1).min(args.len());
        } else {
            at += 1;
        }
    }
    clauses
}

fn find_operands(args: &[Word]) -> OperandScan<'_> {
    let own = find_own_words(args);
    let (roots, at, unresolved_root) = find_roots_with_unresolved(&own);
    let mut scan = find_predicate_operands(&own[at..], roots);
    scan.unresolved_read = unresolved_root;
    scan
}

fn find_roots<'a>(own: &[&'a Word]) -> (Vec<&'a str>, usize) {
    let (roots, at, _) = find_roots_with_unresolved(own);
    (roots, at)
}

fn find_roots_with_unresolved<'a>(own: &[&'a Word]) -> (Vec<&'a str>, usize, bool) {
    let mut roots = Vec::new();
    let mut unresolved = false;
    let mut at = scan_find_options(own, &mut roots);
    while let Some(word) = own.get(at) {
        let token = word.value.as_deref().unwrap_or(&word.raw);
        if token.starts_with('-') || matches!(token, "(" | "!") {
            break;
        }
        if let Some(val) = word.value.as_deref() {
            roots.push(val);
        } else {
            unresolved = true;
        }
        at += 1;
    }
    if roots.is_empty() && !unresolved {
        roots.push(".");
    }
    (roots, at, unresolved)
}

fn scan_find_options<'a>(own: &[&'a Word], roots: &mut Vec<&'a str>) -> usize {
    let mut at = 0;
    while let Some(word) = own.get(at) {
        let token = word.value.as_deref().unwrap_or(&word.raw);
        if token == "-D" {
            at += 2;
        } else if let Some((step, root)) = find_file_root(own, at) {
            roots.extend(root);
            at += step;
        } else if is_find_leading_flag(token) {
            at += 1;
        } else {
            break;
        }
    }
    at
}

fn find_file_root<'a>(own: &[&'a Word], at: usize) -> Option<(usize, Option<&'a str>)> {
    let token = own.get(at)?.value.as_deref()?;
    if matches!(
        token,
        "-false" | "-fls" | "-follow" | "-fprint" | "-fprint0" | "-fprintf" | "-fstype"
    ) {
        return None;
    }
    let cluster = token.strip_prefix('-')?;
    let pos = cluster.find('f')?;
    if !cluster[..pos].chars().all(|c| "HLPXdsxE".contains(c)) {
        return None;
    }
    let tail = &cluster[pos + 1..];
    if tail.is_empty() {
        Some((2, own.get(at + 1).and_then(|w| w.value.as_deref())))
    } else {
        Some((1, Some(tail)))
    }
}

fn is_find_leading_flag(token: &str) -> bool {
    if token.starts_with("-O") {
        return true;
    }
    token
        .strip_prefix('-')
        .is_some_and(|c| !c.is_empty() && c.chars().all(|ch| "HLPXdsxE".contains(ch)))
}

fn find_own_words(args: &[Word]) -> Vec<&Word> {
    let mut own = Vec::new();
    let mut skip = false;
    for word in args {
        let token = word.value.as_deref().unwrap_or(&word.raw);
        if skip {
            if matches!(token, ";" | "+") {
                skip = false;
            }
        } else if matches!(token, "-exec" | "-execdir" | "-ok" | "-okdir") {
            skip = true;
        } else {
            own.push(word);
        }
    }
    own
}

fn find_has_delete_action(predicates: &[&Word]) -> bool {
    predicates
        .iter()
        .any(|w| w.value.as_deref() == Some("-delete"))
}

fn has_find_delete_word(args: &[Word]) -> bool {
    let own = find_own_words(args);
    let (_, at, _) = find_roots_with_unresolved(&own);
    find_has_delete_action(&own[at..])
}

fn is_mutating_operand_head(head: &str, args: &[Word]) -> bool {
    matches!(head, "rm" | "rmdir" | "mv") || (head == "find" && has_find_delete_word(args))
}

fn find_root_is_dir(root: &str, base: &Path, home: &Path) -> bool {
    root.ends_with('/')
        || matches!(root, "." | "..")
        || Access::new(root, base, home, None, "read")
            .map_or(true, |a| a.canonical.is_dir() || a.lexical.is_dir())
}

fn find_delete_below_dir(args: &[Word], cwd: &BashCwd, home: &Path) -> bool {
    let own = find_own_words(args);
    let (roots, at, unresolved_root) = find_roots_with_unresolved(&own);
    if !find_has_delete_action(&own[at..]) {
        return false;
    }
    if unresolved_root || cwd.has_prior_mutation {
        return true;
    }
    let Some(base) = cwd.current.as_deref() else {
        return true;
    };
    roots.iter().any(|root| find_root_is_dir(root, base, home))
}

fn find_predicate_operands<'a>(predicates: &[&'a Word], roots: Vec<&'a str>) -> OperandScan<'a> {
    let has_delete = find_has_delete_action(predicates);
    let root_dir = if has_delete { "write" } else { "read" };
    let mut scan = OperandScan::default();
    scan.paths.extend(roots.into_iter().map(|r| (r, root_dir)));
    let mut at = 0;
    while let Some(word) = predicates.get(at) {
        if matches!(
            word.value.as_deref(),
            Some("-fprint" | "-fprint0" | "-fls" | "-fprintf")
        ) {
            if let Some(target) = predicates.get(at + 1) {
                scan.write(target.value.as_deref());
            }
            at += 2;
        } else {
            at += 1;
        }
    }
    scan
}

fn git_subcommand_operands<'a>(sub: &str, args: &'a [Word]) -> OperandScan<'a> {
    let mut scan = git_output_flags(sub, args);
    scan.paths.extend(git_read_input_flags(sub, args));
    match sub {
        "diff" if has_flag_before_ddash(args, "--no-index") => {
            scan.paths.extend(
                positional_args(args, "U", &["unified", "output", "relative"])
                    .into_iter()
                    .take(2)
                    .flatten()
                    .map(|p| (p, "read")),
            );
        }
        "worktree" => {
            let pos = positional_args(args, "bB", &["reason"]);
            if pos.first().copied().flatten() == Some("add")
                && let Some(path) = pos.get(1)
            {
                scan.write(*path);
            }
        }
        "clone" => {
            let pos = positional_args(
                args,
                "boucj",
                &[
                    "branch",
                    "origin",
                    "upload-pack",
                    "reference",
                    "reference-if-able",
                    "separate-git-dir",
                    "config",
                    "depth",
                    "shallow-since",
                    "shallow-exclude",
                    "jobs",
                    "template",
                    "server-option",
                    "filter",
                    "bundle-uri",
                ],
            );
            if let Some(dir) = pos.get(1) {
                scan.write(*dir);
            }
        }
        _ => {}
    }
    scan
}

fn git_read_input_flags<'a>(sub: &str, args: &'a [Word]) -> Vec<(&'a str, &'static str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if word.value.as_deref() == Some("--") {
            break;
        }
        if let Some((step, path)) = flag_value(args, at, None, Some("pathspec-from-file")) {
            if let Some(path) = path {
                out.push((path, "read"));
            }
            at += step;
            continue;
        }
        let matched = match sub {
            "config" => flag_value(args, at, Some(('f', "f")), Some("file"))
                .or_else(|| long_prefix_flag_value(args, at, "file", 3)),
            "grep" => flag_value(args, at, Some(('f', "efmABC")), Some("file")),
            "blame" => flag_value(args, at, None, Some("contents"))
                .or_else(|| flag_value(args, at, None, Some("ignore-revs-file"))),
            "ls-files" => flag_value(args, at, Some(('X', "X")), Some("exclude-from"))
                .or_else(|| flag_value(args, at, None, Some("exclude-per-directory"))),
            "diff" | "log" | "show" | "shortlog" => flag_value(args, at, Some(('O', "O")), None),
            _ => None,
        };
        if let Some((step, path)) = matched {
            if let Some(path) = path {
                out.push((path, "read"));
            }
            at += step;
        } else {
            at += 1;
        }
    }
    out
}

fn matches_long_prefix<'a>(
    token: &'a str,
    canonical: &str,
    min_prefix: usize,
) -> Option<Option<&'a str>> {
    let rest = token.strip_prefix("--")?;
    let (name, inline) = match rest.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (rest, None),
    };
    (name.len() >= min_prefix && canonical.starts_with(name)).then_some(inline)
}

fn long_prefix_flag_value<'a>(
    args: &'a [Word],
    at: usize,
    canonical: &str,
    min_prefix: usize,
) -> Option<(usize, Option<&'a str>)> {
    let word = args.get(at)?;
    match matches_long_prefix(flag_token(word), canonical, min_prefix)? {
        Some(v) => Some((1, word.value.is_some().then_some(v))),
        None => Some((2, args.get(at + 1).and_then(|w| w.value.as_deref()))),
    }
}

fn git_output_flags<'a>(sub: &str, args: &'a [Word]) -> OperandScan<'a> {
    let short = matches!(sub, "archive" | "format-patch").then_some(('o', "o"));
    let mut scan = OperandScan::default();
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if word.value.as_deref() == Some("--") {
            break;
        }
        if let Some((step, path)) = flag_value(args, at, short, Some("output")).or_else(|| {
            (sub == "format-patch")
                .then(|| flag_value(args, at, None, Some("output-directory")))
                .flatten()
        }) {
            scan.write(path);
            at += step;
        } else {
            at += 1;
        }
    }
    scan
}

fn grep_operands_with_unresolved(args: &[Word]) -> (Vec<(&str, &'static str)>, bool) {
    let (mut out, mut has_pattern, mut unresolved_read) = (Vec::new(), false, false);
    let pos = walk_flags(args, |at, token| {
        grep_flag(
            args,
            at,
            token,
            &mut has_pattern,
            &mut unresolved_read,
            &mut out,
        )
    });
    let skip = usize::from(!has_pattern);
    let files: Vec<Option<&str>> = pos.into_iter().skip(skip).collect();
    if files.iter().any(Option::is_none) {
        unresolved_read = true;
    }
    out.extend(files.into_iter().flatten().map(|p| (p, "read")));
    (out, unresolved_read)
}

fn grep_flag<'a>(
    args: &'a [Word],
    at: usize,
    token: &str,
    has_pattern: &mut bool,
    unresolved_read: &mut bool,
    out: &mut Vec<(&'a str, &'static str)>,
) -> usize {
    const STOP: &str = "efmABCgtT";
    if args.get(at).is_some_and(|w| w.value.is_none()) {
        *unresolved_read = true;
        return 1;
    }
    if token == "--files" {
        *has_pattern = true;
        return 1;
    }
    if let Some((step, _)) = flag_value(args, at, Some(('e', STOP)), Some("regexp")) {
        *has_pattern = true;
        return step;
    }
    if let Some((step, file)) = flag_value(args, at, Some(('f', STOP)), Some("file")) {
        *has_pattern = true;
        if let Some(file) = file {
            out.push((file, "read"));
        } else {
            *unresolved_read = true;
        }
        return step;
    }
    let takes = option_takes_next(
        token,
        "mABCgtT",
        &[
            "max-count",
            "after-context",
            "before-context",
            "context",
            "glob",
            "type",
            "type-not",
            "max-depth",
            "max-filesize",
            "color",
            "include",
            "exclude",
            "exclude-dir",
        ],
    );
    if takes { 2 } else { 1 }
}

fn jq_operands_with_unresolved(args: &[Word]) -> (Vec<(&str, &'static str)>, bool) {
    let (mut out, mut has_filter, mut unresolved_read) = (Vec::new(), false, false);
    let pos = walk_flags(args, |at, token| {
        jq_flag(
            args,
            at,
            token,
            &mut has_filter,
            &mut unresolved_read,
            &mut out,
        )
    });
    let skip = usize::from(!has_filter);
    let files: Vec<Option<&str>> = pos.into_iter().skip(skip).collect();
    if files.iter().any(Option::is_none) {
        unresolved_read = true;
    }
    out.extend(files.into_iter().flatten().map(|p| (p, "read")));
    (out, unresolved_read)
}

fn jq_flag<'a>(
    args: &'a [Word],
    at: usize,
    token: &str,
    has_filter: &mut bool,
    unresolved_read: &mut bool,
    out: &mut Vec<(&'a str, &'static str)>,
) -> usize {
    if args.get(at).is_some_and(|w| w.value.is_none()) {
        *unresolved_read = true;
        return 1;
    }
    if let Some((step, file)) = flag_value(args, at, Some(('f', "fL")), Some("from-file")) {
        *has_filter = true;
        if let Some(file) = file {
            out.push((file, "read"));
        } else {
            *unresolved_read = true;
        }
        return step;
    }
    if matches!(token, "--slurpfile" | "--rawfile") {
        if let Some(file) = args.get(at + 2).and_then(|w| w.value.as_deref()) {
            out.push((file, "read"));
        } else {
            *unresolved_read = true;
        }
        return 3;
    }
    if matches!(token, "--arg" | "--argjson") {
        return 3;
    }
    if option_takes_next(token, "L", &["indent"]) {
        return 2;
    }
    1
}

fn uniq_operands_with_unresolved(args: &[Word]) -> (Vec<(&str, &'static str)>, bool) {
    let pos = positional_args(args, "fsw", &["skip-fields", "skip-chars", "check-chars"]);
    let mut out = Vec::new();
    let mut unresolved_read = false;
    match pos.first().copied() {
        Some(Some(input)) => out.push((input, "read")),
        Some(None) => unresolved_read = true,
        None => {}
    }
    if let Some(output) = pos.get(1).copied().flatten() {
        out.push((output, "write"));
    }
    (out, unresolved_read)
}

struct CommandMeta<'a> {
    head: &'a str,
    inline: Option<usize>,
    payload: Option<usize>,
    has_env: bool,
}

#[derive(Clone)]
struct Word {
    raw: String,
    value: Option<String>,
    unquoted_glob: bool,
    process_substitution: bool,
}

impl Word {
    fn literal(raw: String, value: String) -> Self {
        Self {
            raw,
            value: Some(value),
            unquoted_glob: false,
            process_substitution: false,
        }
    }

    fn dynamic(raw: &str) -> Self {
        Self {
            raw: raw.into(),
            value: None,
            unquoted_glob: false,
            process_substitution: false,
        }
    }
}

fn uniq_has_unquoted_glob(args: &[Word]) -> bool {
    let mut literal = false;
    let mut at = 0;
    while let Some(word) = args.get(at) {
        let token = word.value.as_deref().unwrap_or(&word.raw);
        if !literal && token == "--" {
            literal = true;
            at += 1;
        } else if is_flag(token, literal) {
            let takes =
                option_takes_next(token, "fsw", &["skip-fields", "skip-chars", "check-chars"]);
            at += 1 + usize::from(takes);
        } else {
            if word.unquoted_glob {
                return true;
            }
            at += 1;
        }
    }
    false
}

fn build_command_unit(
    first: &Word,
    words: &[Word],
    typed: &str,
    meta: &CommandMeta<'_>,
    cwd_known: bool,
    path_tainted: bool,
) -> Unit {
    let values = unit_values(first, meta.head, &words[1..], typed);
    let wrapper = is_wrapper(meta.head, words, meta.payload, meta.inline);
    let argv: Option<Vec<String>> = (!meta.has_env && !path_tainted)
        .then(|| words.iter().map(|w| w.value.clone()).collect())
        .flatten();
    let read_only = if !cwd_known
        || path_tainted
        || crate::powershell::is_wrapper_name(meta.head)
        || (meta.head == "uniq" && uniq_has_unquoted_glob(&words[1..]))
    {
        ReadOnlyVerdict::Explicit(false)
    } else {
        ReadOnlyVerdict::DeferToPosix
    };
    Unit {
        values,
        wrapper,
        argv,
        read_only,
    }
}

fn word_pairs(words: &[Word]) -> Vec<(&str, Option<&str>)> {
    words
        .iter()
        .map(|w| (w.raw.as_str(), w.value.as_deref()))
        .collect()
}

const PAYLOAD_WRAPPERS: &[&str] = &[
    "command", "exec", "env", "sudo", "xargs", "nohup", "nice", "timeout", "stdbuf", "setsid",
    "time",
];

struct EnvSplit<'a> {
    flag_index: usize,
    step: usize,
    kept_short_flags: Option<String>,
    text: Option<&'a str>,
}

fn kept_short_flags_before_s(value: &str) -> Option<String> {
    if value.starts_with("--") {
        return None;
    }
    let cluster = value.trim_start_matches('-');
    let prefix = &cluster[..cluster.find('S')?];
    (!prefix.is_empty()).then(|| format!("-{prefix}"))
}

fn find_env_split<'a>(head: &str, words: &'a [Word]) -> Option<EnvSplit<'a>> {
    if head != "env" {
        return None;
    }
    let mut at = 1;
    while let Some(value) = words.get(at).and_then(|w| w.value.as_deref()) {
        if value == "--" || (!value.starts_with('-') && !value.contains('=')) {
            return None;
        }
        if value == "-" || !value.starts_with('-') {
            at += 1;
            continue;
        }
        if let Some((step, text)) = flag_value(
            words,
            at,
            Some(('S', ENV_SHORT_VALUE_FLAGS)),
            Some("split-string"),
        ) {
            return Some(EnvSplit {
                flag_index: at,
                step,
                kept_short_flags: kept_short_flags_before_s(value),
                text,
            });
        }
        at += wrapper_flag_step("env", value).unwrap_or(1);
    }
    None
}

enum SplitEscape {
    Char(char),
    Space,
    Stop,
}

fn decode_env_split_escape(next: char, in_double: bool) -> SplitEscape {
    match next {
        '_' | 't' if !in_double => SplitEscape::Space,
        '_' => SplitEscape::Char(' '),
        't' => SplitEscape::Char('\t'),
        'n' => SplitEscape::Char('\n'),
        'r' => SplitEscape::Char('\r'),
        'c' => SplitEscape::Stop,
        other => SplitEscape::Char(other),
    }
}

#[derive(Default)]
struct EnvSplitState {
    words: Vec<Word>,
    current: String,
    in_word: bool,
    dynamic: bool,
    quote: Option<char>,
}

impl EnvSplitState {
    fn flush(&mut self) {
        if !self.in_word {
            return;
        }
        let raw = std::mem::take(&mut self.current);
        let value = (!self.dynamic).then(|| raw.clone());
        self.dynamic = false;
        self.in_word = false;
        self.words.push(Word {
            raw,
            value,
            unquoted_glob: false,
            process_substitution: false,
        });
    }

    fn step_double(&mut self, c: char, chars: &mut std::str::Chars<'_>) -> Option<bool> {
        match c {
            '"' => self.quote = None,
            '\\' => match decode_env_split_escape(chars.next()?, true) {
                SplitEscape::Char(ch) => self.current.push(ch),
                SplitEscape::Space => self.current.push(' '),
                SplitEscape::Stop => return Some(true),
            },
            '$' => {
                self.dynamic = true;
                self.current.push(c);
            }
            _ => self.current.push(c),
        }
        Some(false)
    }

    fn step_unquoted_escape(&mut self, chars: &mut std::str::Chars<'_>) -> Option<bool> {
        match decode_env_split_escape(chars.next()?, false) {
            SplitEscape::Char(ch) => {
                self.in_word = true;
                self.current.push(ch);
            }
            SplitEscape::Space => self.flush(),
            SplitEscape::Stop => return Some(true),
        }
        Some(false)
    }

    fn step_unquoted(&mut self, c: char, chars: &mut std::str::Chars<'_>) -> Option<bool> {
        if c.is_ascii_whitespace() {
            self.flush();
            return Some(false);
        }
        if c == '#' && !self.in_word {
            return Some(true);
        }
        if c == '\\' {
            return self.step_unquoted_escape(chars);
        }
        if matches!(c, '\'' | '"') {
            self.in_word = true;
            self.quote = Some(c);
            return Some(false);
        }
        self.dynamic |= c == '$';
        self.in_word = true;
        self.current.push(c);
        Some(false)
    }
}

fn decode_env_split_words(text: &str) -> Option<Vec<Word>> {
    let mut chars = text.chars();
    let mut state = EnvSplitState::default();
    while let Some(c) = chars.next() {
        let stop = match state.quote {
            Some('\'') => {
                if c == '\'' {
                    state.quote = None;
                } else {
                    state.current.push(c);
                }
                false
            }
            Some('"') => state.step_double(c, &mut chars)?,
            _ => state.step_unquoted(c, &mut chars)?,
        };
        if stop {
            break;
        }
    }
    if state.quote.is_some() {
        return None;
    }
    state.flush();
    Some(state.words)
}

fn is_wrapper_env_assign(head: &str, value: &str) -> bool {
    matches!(head, "env" | "sudo") && !value.starts_with('-') && value.contains('=')
}

fn payload_step(head: &str, value: &str, options_done: bool) -> Option<Option<usize>> {
    if !options_done && let Some(step) = wrapper_prefix_step(head, value) {
        return Some(Some(step));
    }
    if options_done && is_wrapper_env_assign(head, value) {
        return Some(Some(1));
    }
    if !options_done && value.starts_with('-') && value != "-" {
        return Some(None);
    }
    None
}

fn trap_action_index(words: &[Word]) -> Option<usize> {
    let mut at = 1;
    if let Some(token) = words.get(at).and_then(|w| w.value.as_deref()) {
        if token == "--" {
            at += 1;
        } else if is_flag(token, false) {
            return None;
        }
    }
    if words.len().saturating_sub(at) < 2 {
        return None;
    }
    if matches!(words[at].value.as_deref(), Some("" | "-")) {
        return None;
    }
    Some(at)
}

fn coproc_payload_index(words: &[Word]) -> Option<usize> {
    let idx = if words.get(1).and_then(|w| w.value.as_deref()) == Some("{") {
        2
    } else if words.get(2).and_then(|w| w.value.as_deref()) == Some("{") {
        3
    } else {
        1
    };
    (idx < words.len()).then_some(idx)
}

fn source_uses_process_substitution(args: &[Word]) -> bool {
    let mut at = 0;
    if args.get(at).and_then(|w| w.value.as_deref()) == Some("--") {
        at += 1;
    }
    args.get(at).is_some_and(|w| w.process_substitution)
}

fn printf_v_target<'a>(
    args: &'a [Word],
    at: usize,
    token: &'a str,
) -> Option<(usize, Option<&'a str>)> {
    if token == "-v" {
        Some((2, args.get(at + 1).and_then(|w| w.value.as_deref())))
    } else {
        token.strip_prefix("-v").map(|target| (1, Some(target)))
    }
}

fn printf_v_has_non_identifier(args: &[Word]) -> bool {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        let Some(token) = word.value.as_deref() else {
            return is_flag(&word.raw, false);
        };
        if token == "--" || !is_flag(token, false) {
            break;
        }
        match printf_v_target(args, at, token) {
            Some((_, target)) if !target.is_some_and(is_plain_identifier) => return true,
            Some((step, _)) => at += step,
            None => at += 1,
        }
    }
    false
}

fn count_write_paths(paths: &[Access]) -> usize {
    paths.iter().filter(|a| a.direction == "write").count()
}

fn is_file_writing_head(head: &str) -> bool {
    lookup_spec(head, SIMPLE_WRITE_SPECS).is_some()
        || matches!(
            head,
            "chmod" | "chown" | "chgrp" | "cp" | "mv" | "ln" | "install" | "dd"
        )
}

fn is_sed_in_place_arg(word: &Word) -> bool {
    let Some(token) = word.value.as_deref() else {
        return false;
    };
    matches_long_prefix(token, "in-place", 1).is_some()
        || (!token.starts_with("--")
            && token
                .strip_prefix('-')
                .is_some_and(|cluster| cluster.contains('i')))
}

fn xargs_may_write(
    payload: &[Word],
    added_units: &[Unit],
    writes_before: usize,
    paths: &[Access],
) -> bool {
    if count_write_paths(paths) > writes_before {
        return true;
    }
    if let Some(first) = payload.first() {
        let head = command_head(first);
        if is_file_writing_head(head)
            || (head == "env" && payload_index("env", payload).is_none())
            || (head == "sed" && payload[1..].iter().any(is_sed_in_place_arg))
        {
            return true;
        }
    }
    added_units.iter().any(|unit| {
        unit.argv
            .as_deref()
            .and_then(|argv| argv.first())
            .is_some_and(|head| is_file_writing_head(command_basename(head)))
    })
}

fn payload_index(head: &str, words: &[Word]) -> Option<usize> {
    if head == "coproc" {
        return coproc_payload_index(words);
    }
    if !PAYLOAD_WRAPPERS.contains(&head) {
        return None;
    }
    let mut at = 1;
    let mut options_done = false;
    while let Some(word) = words.get(at) {
        let value = word.value.as_deref()?;
        if !options_done && value == "--" {
            options_done = true;
            at += 1;
            continue;
        }
        if let Some(step) = payload_step(head, value, options_done) {
            at += step?;
        } else {
            return Some(at + usize::from(head == "timeout"));
        }
    }
    None
}

fn wrapper_chdir_short(head: &str) -> Option<(char, &'static str)> {
    match head {
        "env" => Some(('C', ENV_SHORT_VALUE_FLAGS)),
        "sudo" => Some(('D', SUDO_SHORT_VALUE_FLAGS)),
        _ => None,
    }
}

fn wrapper_prefix_step(head: &str, value: &str) -> Option<usize> {
    if (head == "env" && value == "-") || is_wrapper_env_assign(head, value) {
        return Some(1);
    }
    if value.starts_with('-') && !matches!(value, "-" | "--") {
        return wrapper_flag_step(head, value);
    }
    None
}

const WRAPPER_VALUE_FLAGS: &[(&str, &str, &[&str])] = &[
    (
        "env",
        ENV_SHORT_VALUE_FLAGS,
        &["unset", "chdir", "split-string", "argv0"],
    ),
    ("sudo", SUDO_SHORT_VALUE_FLAGS, SUDO_LONG_VALUE_FLAGS),
    ("timeout", "ks", &["kill-after", "signal"]),
    ("stdbuf", "ioe", &["input", "output", "error"]),
    ("time", "fo", &["format", "output"]),
    (
        "xargs",
        "InPdsELa",
        &[
            "max-args",
            "max-procs",
            "max-chars",
            "delimiter",
            "arg-file",
        ],
    ),
    ("nice", "n", &["adjustment"]),
];

fn wrapper_flag_step(head: &str, value: &str) -> Option<usize> {
    if head == "command" {
        return value.chars().skip(1).all(|c| c == 'p').then_some(1);
    }
    if head == "exec" {
        return exec_flag_step(value);
    }
    let takes_next = WRAPPER_VALUE_FLAGS
        .iter()
        .find(|(name, _, _)| *name == head)
        .is_some_and(|(_, short_val, long_val)| option_takes_next(value, short_val, long_val));
    Some(1 + usize::from(takes_next))
}

fn exec_flag_step(value: &str) -> Option<usize> {
    let flags = value.trim_start_matches('-');
    for (index, flag) in flags.char_indices() {
        if flag == 'a' {
            return Some(1 + usize::from(index + 1 == flags.len()));
        }
        if !matches!(flag, 'c' | 'l') {
            return None;
        }
    }
    Some(1)
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

const MAX_BRACE_EXPANSIONS: usize = 64;
const MAX_BRACE_DEPTH: usize = 4;

fn advance_quoted_byte(bytes: &[u8], at: usize, quote: &mut Option<u8>) -> Option<usize> {
    let b = bytes[at];
    if *quote == Some(b'\'') {
        if b == b'\'' {
            *quote = None;
        }
        return Some(at + 1);
    }
    if b == b'\\' {
        return Some((at + 2).min(bytes.len()));
    }
    if *quote == Some(b'"') {
        if b == b'"' {
            *quote = None;
        }
        return Some(at + 1);
    }
    if matches!(b, b'\'' | b'"') {
        *quote = Some(b);
        return Some(at + 1);
    }
    None
}

fn step_brace_byte(
    b: u8,
    at: usize,
    depth: &mut usize,
    seg_start: &mut usize,
    spans: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    match b {
        b'{' => *depth += 1,
        b',' if *depth == 0 => {
            spans.push((*seg_start, at));
            *seg_start = at + 1;
        }
        b'}' if *depth == 0 => {
            spans.push((*seg_start, at));
            return Some(at);
        }
        b'}' => *depth -= 1,
        _ => {}
    }
    None
}

fn scan_brace_group(text: &str, open: usize) -> Option<(usize, Vec<(usize, usize)>)> {
    let bytes = text.as_bytes();
    let (mut at, mut depth, mut quote) = (open + 1, 0usize, None);
    let (mut seg_start, mut spans) = (at, Vec::new());
    while at < bytes.len() {
        if let Some(next) = advance_quoted_byte(bytes, at, &mut quote) {
            at = next;
            continue;
        }
        if let Some(close) = step_brace_byte(bytes[at], at, &mut depth, &mut seg_start, &mut spans)
        {
            return (spans.len() >= 2).then_some((close, spans));
        }
        at += 1;
    }
    None
}

fn is_cmd_sub_start(bytes: &[u8], at: usize) -> bool {
    bytes[at] == b'`' || (bytes[at] == b'$' && bytes.get(at + 1) == Some(&b'('))
}

struct BraceGroup {
    open: usize,
    close: usize,
    spans: Vec<(usize, usize)>,
}

fn find_unquoted_brace(text: &str) -> Option<BraceGroup> {
    let bytes = text.as_bytes();
    let (mut at, mut quote) = (0, None);
    while at < bytes.len() {
        if let Some(next) = advance_quoted_byte(bytes, at, &mut quote) {
            at = next;
            continue;
        }
        if is_cmd_sub_start(bytes, at) {
            return None;
        }
        if bytes[at] == b'$' && bytes.get(at + 1) == Some(&b'{') {
            at += 2;
            continue;
        }
        if bytes[at] == b'{'
            && let Some((close, spans)) = scan_brace_group(text, at)
        {
            return Some(BraceGroup {
                open: at,
                close,
                spans,
            });
        }
        at += 1;
    }
    None
}

fn expand_braces_into(text: &str, depth: usize, out: &mut Vec<String>) -> bool {
    let Some(group) = find_unquoted_brace(text) else {
        if out.len() >= MAX_BRACE_EXPANSIONS {
            return false;
        }
        out.push(text.to_owned());
        return true;
    };
    if depth >= MAX_BRACE_DEPTH {
        return false;
    }
    let (prefix, suffix) = (&text[..group.open], &text[group.close + 1..]);
    for (start, end) in group.spans {
        let candidate = format!("{prefix}{}{suffix}", &text[start..end]);
        if !expand_braces_into(&candidate, depth + 1, out) {
            return false;
        }
    }
    true
}

/// `None` when the list is larger than the expansion bounds.
fn expand_braces(raw: &str) -> Option<Vec<String>> {
    if !raw.contains('{') || !raw.contains(',') {
        return Some(vec![raw.to_owned()]);
    }
    let mut out = Vec::new();
    expand_braces_into(raw, 0, &mut out).then_some(out)
}

fn read_var_name(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    if chars.peek() == Some(&'(') {
        return None;
    }
    let braced = chars.peek() == Some(&'{');
    if braced {
        chars.next();
    }
    let mut name = String::new();
    while chars
        .peek()
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
    {
        name.push(chars.next()?);
    }
    if (braced && chars.next() != Some('}')) || name.is_empty() {
        return None;
    }
    Some(name)
}

fn is_glob_char(c: char) -> bool {
    matches!(c, '*' | '?' | '[')
}

#[derive(Default)]
struct WordSplitState {
    words: Vec<Word>,
    current: String,
    has_content: bool,
    unquoted_glob: bool,
    did_split: bool,
    quote: Option<char>,
}

impl WordSplitState {
    fn flush(&mut self) {
        if !self.has_content {
            return;
        }
        let val = std::mem::take(&mut self.current);
        let glob = std::mem::take(&mut self.unquoted_glob);
        self.has_content = false;
        self.words.push(Word {
            raw: val.clone(),
            value: Some(val),
            unquoted_glob: glob,
            process_substitution: false,
        });
    }

    fn push_unquoted_var(&mut self, value: &str) {
        for ch in value.chars() {
            if matches!(ch, ' ' | '\t' | '\n') {
                self.did_split = true;
                self.flush();
            } else {
                self.unquoted_glob |= is_glob_char(ch);
                self.current.push(ch);
                self.has_content = true;
            }
        }
    }

    fn step_escape(&mut self, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
        let next = chars.next()?;
        if push_escaped_char(&mut self.current, next, self.quote == Some('"')) {
            self.has_content = true;
        }
        Some(())
    }

    fn step_dollar(
        &mut self,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        variables: &BTreeMap<String, String>,
    ) -> Option<()> {
        let name = read_var_name(chars)?;
        let value = variables.get(&name)?;
        if self.quote == Some('"') {
            self.current.push_str(value);
            self.has_content = true;
        } else {
            self.push_unquoted_var(value);
        }
        Some(())
    }

    fn step_quote_boundary(&mut self, c: char) -> bool {
        if Some(c) == self.quote {
            self.quote = None;
            return true;
        }
        if self.quote.is_none() && matches!(c, '\'' | '"') {
            self.quote = Some(c);
            self.has_content = true;
            return true;
        }
        false
    }

    fn step(
        &mut self,
        c: char,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        variables: &BTreeMap<String, String>,
    ) -> Option<()> {
        if self.quote == Some('\'') {
            if c == '\'' {
                self.quote = None;
            } else {
                self.current.push(c);
            }
            return Some(());
        }
        if c == '\\' {
            return self.step_escape(chars);
        }
        if self.step_quote_boundary(c) {
            return Some(());
        }
        match c {
            '`' => return None,
            '$' => return self.step_dollar(chars, variables),
            _ => {
                self.unquoted_glob |= self.quote.is_none() && is_glob_char(c);
                self.current.push(c);
                self.has_content = true;
            }
        }
        Some(())
    }
}

fn decode_command_words(raw: &str, variables: &BTreeMap<String, String>) -> Vec<Word> {
    if raw.is_empty() {
        return vec![Word::literal(String::new(), String::new())];
    }
    let mut chars = raw.chars().peekable();
    let mut state = WordSplitState::default();
    while let Some(c) = chars.next() {
        if state.step(c, &mut chars, variables).is_none() {
            return vec![Word::dynamic(raw)];
        }
    }
    if state.quote.is_some() {
        return vec![Word::dynamic(raw)];
    }
    state.flush();
    if !state.did_split
        && state.words.len() == 1
        && let Some(only) = state.words.first_mut()
    {
        only.raw = raw.to_owned();
    }
    state.words
}

/// Decode literal shell words without evaluating substitutions or scripts.
fn decode(text: &str, variables: &BTreeMap<String, String>) -> Option<String> {
    let mut chars = text.chars().peekable();
    let (mut quote, mut result) = (None, String::new());
    while let Some(c) = chars.next() {
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                result.push(c);
            }
        } else if c == '\\' {
            let next = chars.next()?;
            let _ = push_escaped_char(&mut result, next, quote == Some('"'));
        } else if Some(c) == quote {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '`' {
            return None;
        } else if c == '$' {
            let name = read_var_name(&mut chars)?;
            result.push_str(variables.get(&name)?);
        } else {
            result.push(c);
        }
    }
    quote.is_none().then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_program(command: &str) -> Program {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        inspect(command, &root, &root, &CancellationToken::new()).unwrap()
    }

    #[test]
    fn redirects_distinguish_fd_dups_safe_sinks_literal_writes_and_unresolved_writes() {
        for safe in [
            "cat a.txt 2>&1",
            "cat a.txt >&2",
            "cat a.txt 2>&-",
            "cat a.txt >&-",
            "cat a.txt >& -",
            "cat a.txt 2>&1-",
            "cat a.txt 2>/dev/null",
            "cat a.txt >/dev/null",
            "cat a.txt &>/dev/null",
            "cat a.txt >/dev/stdout",
            "cat a.txt 2>/dev/stderr",
        ] {
            let p = parse_program(safe);
            assert!(!p.has_write(), "{safe}: unexpected write");
            assert!(!p.unresolved_write, "{safe}: unexpected unresolved_write");
            assert!(!p.unresolved, "{safe}: unexpected unresolved");
        }

        for unresolved in [
            r#"cat a.txt > "$OUT""#,
            r#"cat a.txt >> "${DIR}/x""#,
            r#"cat a.txt > "$(echo x)""#,
            r#"cat a.txt > $(echo x)"#,
            r#"cat a.txt &> "$LOG""#,
            r#"cat a.txt &>> "$LOG""#,
            r#"cat a.txt >| "$OUT""#,
            r#"cat a.txt >& "$OUT""#,
            r#"cat a.txt >&-"$OUT""#,
            r#"cat a.txt >&-$(echo x)"#,
            r#"cat a.txt >&-"""#,
            r#"cat a.txt > >(tee out.txt)"#,
            r#"cat a.txt 2> "$ERR""#,
            r#"cat a.txt > """#,
        ] {
            let p = parse_program(unresolved);
            assert!(p.has_write(), "{unresolved}: must mark write");
            assert!(
                p.unresolved_write,
                "{unresolved}: must mark unresolved_write (unresolved={})",
                p.unresolved
            );
        }

        for literal_write in [
            "cat a.txt > out.txt",
            "cat a.txt &> 1",
            "cat a.txt >& out.txt",
            "cat a.txt > -",
            "cat a.txt >&-foo",
            "cat a.txt >&-1",
            "cat a.txt >& -foo",
            r#"cat a.txt >&"-foo""#,
        ] {
            let p = parse_program(literal_write);
            assert!(p.has_write(), "{literal_write}: must mark write");
            assert!(
                p.paths.iter().any(|a| a.direction == "write"),
                "{literal_write}: must extract write path"
            );
        }

        let dash_foo = parse_program("cat a.txt >&-foo");
        assert!(
            dash_foo
                .paths
                .iter()
                .any(|a| a.direction == "write" && a.lexical.ends_with("-foo"))
        );

        let rw = parse_program(r#"cat a.txt <> "$OUT""#);
        assert!(
            rw.unresolved_write,
            "rw redirect must mark unresolved_write"
        );
    }

    #[test]
    fn many_mkdir_statements_inspect_without_quadratic_cwd_cloning() {
        let mut script = String::with_capacity(8000 * 14);
        for i in 0..8000 {
            if i > 0 {
                script.push('\n');
            }
            use std::fmt::Write;
            let _ = write!(&mut script, "mkdir d{i}");
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let started = std::time::Instant::now();
        let program = inspect(&script, &root, &root, &CancellationToken::new()).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(program.units.len(), 8000);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "inspecting 8000 mkdir commands took {elapsed:?} (possible O(n^2) regression)"
        );
    }

    #[test]
    fn command_safety_analyzer_strips_dangerous_constructs_and_bypasses() {
        for safe in [
            "cargo test --lib",
            "git status",
            "git commit -m 'hello world'",
            "git commit -m 'a < b'",
            "echo SHOULD_NOT_ARRIVE",
            "npm run build",
            "pytest tests/test_auth.py",
            "nohup printf hello",
            "python3 -Wonce app.py",
        ] {
            assert!(is_safe_for_session_allow(safe), "expected safe: {safe}");
        }
        for unsafe_cmd in [
            "",
            "git status && echo SHOULD_NOT_ARRIVE",
            "ls || echo fail",
            "echo a; echo SHOULD_NOT_ARRIVE",
            "cat foo | bash",
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "echo $(whoami)",
            "echo `id`",
            "diff <(ls a) <(ls b)",
            "(cd /tmp && ls)",
            "{ ls; pwd; }",
            "$CMD --version",
            "echo ${SECRET}",
            "eval 'echo SHOULD_NOT_ARRIVE'",
            "exec /bin/sh",
            "xargs echo SHOULD_NOT_ARRIVE",
            "sh -c 'echo hi'",
            "bash -lc 'whoami'",
            "bash -ec 'whoami'",
            "bash -xeuc 'whoami'",
            "FOO=1 bash -c 'whoami'",
            "env python3 -c 'import os'",
            "env -u X bash -c 'whoami'",
            "env --unset X bash -c 'whoami'",
            "env -C /tmp sh -c 'id'",
            "env -S 'rm .env'",
            "env --split-string='rm .env'",
            "sudo node -e 'process.exit(0)'",
            "sudo -u root sh -c 'id'",
            "sudo --user root bash -ec 'id'",
            "sudo -p 'enter pass: ' sh -c 'id'",
            "sudo -s",
            "sudo -i",
            "timeout -s KILL 5 sh -c 'id'",
            "timeout -k 1 5 bash -ec 'id'",
            "stdbuf -o L node -p 'process.env'",
            "nice -n 10 python3.12 -c 'import os'",
            "python3.12 -c 'import os'",
            "/usr/bin/python3.12 -uc 'import os'",
            "pypy3 -c 'import os'",
            "node -p 'process.exit(0)'",
            "node -pe '1+1'",
            "node --print '1+1'",
            "deno eval 'console.log(1)'",
            "ruby -ne 'puts $_'",
            "perl -pe 's/a/b/'",
            "php -r 'echo 1;'",
            "'sh' -c 'id'",
            "\"bash\" '-ec' 'id'",
            "s\\h -c 'id'",
            "sh < x.sh",
            "bash <<< 'id'",
            "sh -s",
            "sh",
            "echo a\necho b",
            "echo 'unterminated",
            "echo trailing\\",
        ] {
            assert!(
                !is_safe_for_session_allow(unsafe_cmd),
                "expected unsafe: {unsafe_cmd}"
            );
        }
    }
}
