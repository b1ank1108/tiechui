use std::path::{Path, PathBuf};

use tiechui_plugin_api::{CancellationToken, ToolError};

use crate::bash::{Program, ReadOnlyVerdict, Unit};
use crate::path::Access;

const MAX_DEPTH: usize = 32;
const MAX_PATHS: usize = 8192;
const MAX_UNITS: usize = 8192;

const COMMON_VALUE_FLAGS: &[&str] = &[
    "-erroraction",
    "-ea",
    "-warningaction",
    "-wa",
    "-informationaction",
    "-infa",
    "-outvariable",
    "-ov",
    "-errorvariable",
    "-ev",
    "-warningvariable",
    "-wv",
    "-pipelinevariable",
    "-pv",
    "-outbuffer",
    "-ob",
    "-credential",
];

const PATH_FLAGS: &[&str] = &["-path", "-literalpath", "-lp", "-pspath"];
const FILE_PATH_FLAGS: &[&str] = &["-filepath", "-literalpath", "-lp", "-path", "-pspath"];
const DEST_FLAGS: &[&str] = &["-destination", "-dest"];

const PS_STANDALONE_ALIASES: &[&str] = &[
    "ri", "rd", "del", "erase", "cpi", "mi", "sc", "ac", "ni", "clc", "rni", "ren", "copy", "move",
    "si", "sl", "chdir", "iex", "icm", "saps",
];

const PS_VERBS: &[&str] = &[
    "get",
    "set",
    "new",
    "remove",
    "copy",
    "move",
    "rename",
    "clear",
    "add",
    "out",
    "select",
    "test",
    "resolve",
    "measure",
    "sort",
    "where",
    "foreach",
    "format",
    "write",
    "invoke",
    "start",
    "stop",
    "push",
    "pop",
    "tee",
    "export",
    "import",
    "convertto",
    "convertfrom",
    "expand",
    "compress",
];

const KNOWN_PS_CMDLETS: &[&str] = &[
    "get-content",
    "get-childitem",
    "get-item",
    "select-string",
    "test-path",
    "get-location",
    "resolve-path",
    "get-date",
    "measure-object",
    "sort-object",
    "select-object",
    "get-command",
    "get-help",
    "get-member",
    "get-variable",
    "format-table",
    "format-list",
    "out-string",
    "write-output",
    "remove-item",
    "copy-item",
    "move-item",
    "set-content",
    "add-content",
    "out-file",
    "new-item",
    "clear-content",
    "rename-item",
    "set-item",
    "set-location",
    "push-location",
    "tee-object",
    "where-object",
    "foreach-object",
    "invoke-expression",
    "invoke-command",
    "start-process",
    "set-itemproperty",
    "new-itemproperty",
    "remove-itemproperty",
];

#[derive(Clone, Copy)]
enum ReadOnlyKind {
    ContentReader,
    ListingReader { require_path: bool },
    SelectString,
    NoArgs,
    ValueOnly,
    PropertyFilter,
}

struct ReadOnlySpec {
    kind: ReadOnlyKind,
    allow_as_tail: bool,
    path_flags: &'static [&'static str],
    value_flags: &'static [&'static str],
    switch_flags: &'static [&'static str],
}

const READ_ONLY_SPECS: &[(&[&str], ReadOnlySpec)] = &[
    (
        &["get-content", "gc", "cat", "type"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ContentReader,
            allow_as_tail: false,
            path_flags: PATH_FLAGS,
            value_flags: &[
                "-totalcount",
                "-head",
                "-first",
                "-tail",
                "-last",
                "-readcount",
                "-encoding",
                "-delimiter",
            ],
            switch_flags: &["-raw", "-force", "-asbytestream"],
        },
    ),
    (
        &["get-childitem", "gci", "dir", "ls"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ListingReader {
                require_path: false,
            },
            allow_as_tail: false,
            path_flags: PATH_FLAGS,
            value_flags: &["-filter", "-include", "-exclude", "-depth", "-attributes"],
            switch_flags: &[
                "-recurse",
                "-r",
                "-force",
                "-name",
                "-file",
                "-directory",
                "-hidden",
                "-readonly",
                "-system",
                "-followsymlink",
            ],
        },
    ),
    (
        &["get-item", "gi"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ListingReader { require_path: true },
            allow_as_tail: false,
            path_flags: PATH_FLAGS,
            value_flags: &["-filter", "-include", "-exclude"],
            switch_flags: &["-force"],
        },
    ),
    (
        &["test-path"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ListingReader { require_path: true },
            allow_as_tail: false,
            path_flags: PATH_FLAGS,
            value_flags: &[
                "-pathtype",
                "-filter",
                "-include",
                "-exclude",
                "-newerthan",
                "-olderthan",
            ],
            switch_flags: &["-isvalid"],
        },
    ),
    (
        &["resolve-path", "rvpa"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ListingReader { require_path: true },
            allow_as_tail: false,
            path_flags: &["-path", "-literalpath", "-lp", "-relativebasepath"],
            value_flags: &[],
            switch_flags: &["-relative"],
        },
    ),
    (
        &["select-string", "sls"],
        ReadOnlySpec {
            kind: ReadOnlyKind::SelectString,
            allow_as_tail: true,
            path_flags: &["-path", "-literalpath", "-lp"],
            value_flags: &["-pattern", "-encoding", "-context", "-culture"],
            switch_flags: &[
                "-simplematch",
                "-casesensitive",
                "-notmatch",
                "-allmatches",
                "-quiet",
                "-list",
                "-raw",
                "-noemphasis",
            ],
        },
    ),
    (
        &["get-location", "gl", "pwd"],
        ReadOnlySpec {
            kind: ReadOnlyKind::NoArgs,
            allow_as_tail: false,
            path_flags: &[],
            value_flags: &[],
            switch_flags: &[],
        },
    ),
    (
        &["get-date"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ValueOnly,
            allow_as_tail: false,
            path_flags: &[],
            value_flags: &["-format", "-uformat", "-displayhint"],
            switch_flags: &["-asutc"],
        },
    ),
    (
        &["get-command", "gcm"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: false,
            path_flags: &[],
            value_flags: &["-name", "-commandtype", "-module", "-totalcount", "-type"],
            switch_flags: &["-all", "-syntax", "-listimported"],
        },
    ),
    (
        &["get-help"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: false,
            path_flags: &[],
            value_flags: &[
                "-name",
                "-category",
                "-component",
                "-functionality",
                "-role",
                "-parameter",
            ],
            switch_flags: &["-detailed", "-examples", "-full"],
        },
    ),
    (
        &["get-member", "gm"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &["-name", "-membertype", "-view"],
            switch_flags: &["-static", "-force"],
        },
    ),
    (
        &["measure-object", "measure"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &["-property"],
            switch_flags: &[
                "-line",
                "-word",
                "-character",
                "-ignorewhitespace",
                "-sum",
                "-average",
                "-maximum",
                "-minimum",
                "-allstats",
                "-standarddeviation",
            ],
        },
    ),
    (
        &["sort-object", "sort"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &["-property", "-top", "-bottom", "-culture"],
            switch_flags: &["-descending", "-unique", "-casesensitive", "-stable"],
        },
    ),
    (
        &["select-object", "select"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &[
                "-property",
                "-excludeproperty",
                "-expandproperty",
                "-first",
                "-last",
                "-skip",
                "-skiplast",
                "-index",
                "-skipindex",
            ],
            switch_flags: &["-unique"],
        },
    ),
    (
        &["format-table", "ft", "format-list", "fl"],
        ReadOnlySpec {
            kind: ReadOnlyKind::PropertyFilter,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &["-property", "-groupby", "-view"],
            switch_flags: &["-autosize", "-wrap", "-hidetableheaders", "-force"],
        },
    ),
    (
        &["out-string"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ValueOnly,
            allow_as_tail: true,
            path_flags: &[],
            value_flags: &["-width"],
            switch_flags: &["-stream", "-notrim"],
        },
    ),
    (
        &["write-output", "echo"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ValueOnly,
            allow_as_tail: false,
            path_flags: &[],
            value_flags: &["-inputobject"],
            switch_flags: &["-noenumerate"],
        },
    ),
];

#[derive(Clone, Debug)]
struct PsWord {
    raw: String,
    literal: Option<String>,
    quoted: bool,
    starts_quoted: bool,
    has_unsafe: bool,
}

impl PsWord {
    fn normalized_flag(&self) -> Option<String> {
        if self.starts_quoted {
            return None;
        }
        let text = self.literal.as_deref().unwrap_or(&self.raw);
        let first = text.chars().next()?;
        if !is_ps_dash(first) || text.len() == first.len_utf8() {
            return None;
        }
        Some(format!("-{}", &text[first.len_utf8()..]))
    }
}

#[derive(Clone, Debug)]
struct ArgGroup {
    items: Vec<PsWord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RedirectKind {
    FileWrite,
    Merge,
}

#[derive(Clone, Debug)]
enum TokenKind {
    Word(PsWord),
    Pipe,
    Comma,
    Separator,
    Redirect(RedirectKind),
    OpenGroup,
    CloseGroup,
    CallOp,
    InputRedirect,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
enum RedirectTarget {
    Literal(String),
    SafeSink,
    Unresolved,
}

#[derive(Clone, Debug)]
struct Statement {
    raw: String,
    args: Vec<ArgGroup>,
    redirects: Vec<RedirectTarget>,
}

struct ParsedScript {
    statements: Vec<Statement>,
    single_pipeline: bool,
    unsafe_syntax: bool,
}

pub(crate) fn is_wrapper_name(head: &str) -> bool {
    let base = basename_any(head);
    matches!(
        base.to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    )
}

pub(crate) fn looks_like_powershell(command: &str) -> bool {
    if dotnet_read_prefix_len(command.trim_start()).is_some() {
        return true;
    }
    let parsed = parse_script(command);
    parsed.statements.iter().any(statement_looks_powershell)
}

struct InspectCtx<'a> {
    home: &'a Path,
    cancel: &'a CancellationToken,
    program: &'a mut Program,
    fallbacks: Vec<(String, PathBuf)>,
}

pub(crate) struct InspectOutcome {
    pub read_only: bool,
    pub fallbacks: Vec<(String, PathBuf)>,
}

pub(crate) fn inspect_standalone(
    command: &str,
    cwd: &Path,
    home: &Path,
    cancel: &CancellationToken,
    program: &mut Program,
    depth: usize,
) -> Result<InspectOutcome, ToolError> {
    let mut ctx = InspectCtx {
        home,
        cancel,
        program,
        fallbacks: Vec::new(),
    };
    let read_only = inspect_script_with_result(command, cwd, &mut ctx, depth, true)?;
    Ok(InspectOutcome {
        read_only,
        fallbacks: ctx.fallbacks,
    })
}

pub(crate) fn inspect_wrapper_words(
    words: &[(&str, Option<&str>)],
    cwd: &Path,
    home: &Path,
    cancel: &CancellationToken,
    program: &mut Program,
    depth: usize,
    has_env: bool,
) -> Result<InspectOutcome, ToolError> {
    let mut ctx = InspectCtx {
        home,
        cancel,
        program,
        fallbacks: Vec::new(),
    };
    let read_only = inspect_wrapper_ctx(words, cwd, &mut ctx, depth, has_env)?;
    Ok(InspectOutcome {
        read_only,
        fallbacks: ctx.fallbacks,
    })
}

fn inspect_wrapper_ctx(
    words: &[(&str, Option<&str>)],
    cwd: &Path,
    ctx: &mut InspectCtx<'_>,
    depth: usize,
    has_env: bool,
) -> Result<bool, ToolError> {
    let Some(((head_raw, _), rest)) = words.split_first() else {
        return Ok(false);
    };
    let parsed = parse_wrapper_args(rest);
    let inner_cwd = apply_wrapper_working_dir(&parsed, cwd, ctx)?;
    let allow_fast_pass = allow_wrapper_fast_pass(&parsed, head_raw, depth, has_env);
    let Some(payload) = parsed.payload else {
        return Ok(false);
    };
    let inner_ro =
        inspect_script_with_result(&payload, &inner_cwd, ctx, depth + 1, allow_fast_pass)?;
    let read_only = allow_fast_pass && inner_ro;
    if !read_only {
        push_fallback(&mut ctx.fallbacks, payload, inner_cwd);
    }
    Ok(read_only)
}

fn push_fallback(fallbacks: &mut Vec<(String, PathBuf)>, payload: String, cwd: PathBuf) {
    let entry = (payload, cwd);
    if !fallbacks.contains(&entry) {
        fallbacks.push(entry);
    }
}

pub(crate) fn extract_decoded_command(
    head: &str,
    words: &[(&str, Option<&str>)],
    cwd: &mut PathBuf,
    home: &Path,
    program: &mut Program,
    ps_inspected: bool,
) -> Result<(), ToolError> {
    if matches!(head, "rm" | "rmdir" | "cp" | "mv" | "tee" | "cd" | "pushd") {
        return Ok(());
    }
    let lower = head.to_ascii_lowercase();
    if let Some(kind) = lookup_write_cmdlet(&lower) {
        let is_location = matches!(kind, WriteCmdlet::SetLocation);
        if !is_location && !needs_decoded_extraction(head, words, ps_inspected) {
            return Ok(());
        }
        let groups = decoded_arg_groups(&words[1..], is_location);
        return dispatch_write_cmdlet(kind, &groups, cwd, home, program);
    }
    if is_explicit_ps_read_cmdlet(&lower) && needs_decoded_extraction(head, words, ps_inspected) {
        let groups = decoded_arg_groups(&words[1..], false);
        return extract_read_cmdlet_paths(&lower, &groups, cwd, home, program);
    }
    Ok(())
}

fn needs_decoded_extraction(
    head: &str,
    words: &[(&str, Option<&str>)],
    ps_inspected: bool,
) -> bool {
    !ps_inspected
        || !words
            .first()
            .is_some_and(|(raw, _)| raw.eq_ignore_ascii_case(head))
        || words.iter().any(|(raw, _)| raw.contains('$'))
}

fn is_explicit_ps_read_cmdlet(lower: &str) -> bool {
    matches!(
        lower,
        "get-content"
            | "get-childitem"
            | "get-item"
            | "test-path"
            | "resolve-path"
            | "select-string"
    )
}

fn decoded_arg_groups(args: &[(&str, Option<&str>)], prefer_alias: bool) -> Vec<ArgGroup> {
    args.iter()
        .map(|&(raw, decoded)| decoded_word_group(raw, decoded, prefer_alias))
        .collect()
}

fn decoded_word_group(raw: &str, decoded: Option<&str>, prefer_alias: bool) -> ArgGroup {
    let Some(val) = decoded else {
        return ArgGroup {
            items: vec![make_decoded_word(raw, None, true)],
        };
    };
    let alias = (!val.chars().next().is_some_and(is_ps_dash))
        .then(|| windows_path_alias(raw, val))
        .flatten();
    if prefer_alias && let Some(alias) = alias {
        return ArgGroup {
            items: vec![make_decoded_word(raw, Some(alias), false)],
        };
    }
    let mut items = vec![make_decoded_word(raw, Some(val.to_owned()), false)];
    if let Some(alias) = alias {
        items.push(make_decoded_word(raw, Some(alias), false));
    }
    ArgGroup { items }
}

fn make_decoded_word(raw: &str, literal: Option<String>, has_unsafe: bool) -> PsWord {
    let starts_quoted = raw
        .chars()
        .next()
        .is_some_and(|c| is_ps_single_quote(c) || is_ps_double_quote(c));
    let quoted = raw
        .chars()
        .any(|c| is_ps_single_quote(c) || is_ps_double_quote(c));
    PsWord {
        raw: raw.to_owned(),
        literal,
        quoted,
        starts_quoted,
        has_unsafe,
    }
}

fn apply_wrapper_working_dir(
    parsed: &WrapperParse,
    cwd: &Path,
    ctx: &mut InspectCtx<'_>,
) -> Result<PathBuf, ToolError> {
    let mut inner_cwd = cwd.to_owned();
    if let Some(dir) = &parsed.working_dir {
        let normalized = normalize_ps_path(dir);
        push_access(ctx.program, &normalized, &inner_cwd, ctx.home, "read")?;
        inner_cwd = inner_cwd.join(crate::policy::expand_home(&normalized, ctx.home));
    }
    Ok(inner_cwd)
}

fn allow_wrapper_fast_pass(
    parsed: &WrapperParse,
    head_raw: &str,
    depth: usize,
    has_env: bool,
) -> bool {
    !has_env && is_wrapper_name(head_raw) && parsed.safe_flags && parsed.payload_safe && depth == 0
}

pub(crate) fn windows_path_alias(raw: &str, decoded: &str) -> Option<String> {
    let unquoted = strip_matching_quotes(raw)?;
    if !looks_like_windows_backslash_path(unquoted) {
        return None;
    }
    let normalized = normalize_ps_path(unquoted);
    (normalized != decoded).then_some(normalized)
}

fn strip_matching_quotes(raw: &str) -> Option<&str> {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Some(&raw[1..raw.len() - 1]);
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        return (!inner.contains(['$', '`'])).then_some(inner);
    }
    (!raw.contains(['$', '`', '\'', '"'])).then_some(raw)
}

fn looks_like_windows_backslash_path(value: &str) -> bool {
    if !value.contains('\\') || value.contains("\\ ") || value.contains("\\;") {
        return false;
    }
    value.starts_with(".\\")
        || value.starts_with("..\\")
        || value.starts_with("~\\")
        || is_windows_drive_path(value)
        || has_backslash_separator_between_segments(value)
}

fn has_backslash_separator_between_segments(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes
        .windows(3)
        .any(|w| w[1] == b'\\' && is_path_segment_byte(w[0]) && is_path_segment_byte(w[2]))
}

fn is_path_segment_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn inspect_script_with_result(
    script: &str,
    cwd: &Path,
    ctx: &mut InspectCtx<'_>,
    depth: usize,
    allow_read_only: bool,
) -> Result<bool, ToolError> {
    super::check(ctx.cancel)?;
    if depth >= MAX_DEPTH || script.len() > 256 * 1024 {
        return Err(ToolError(
            "Permission shell inspection limit reached".into(),
        ));
    }
    let parsed = parse_script(script);
    let read_only = allow_read_only && is_script_read_only(&parsed);
    let mut local_cwd = cwd.to_owned();
    for stmt in &parsed.statements {
        super::check(ctx.cancel)?;
        record_statement(stmt, &mut local_cwd, ctx, depth, read_only)?;
    }
    Ok(read_only)
}

fn record_statement(
    stmt: &Statement,
    cwd: &mut PathBuf,
    ctx: &mut InspectCtx<'_>,
    depth: usize,
    read_only: bool,
) -> Result<(), ToolError> {
    extract_redirects(&stmt.redirects, cwd, ctx.home, ctx.program)?;
    if stmt.args.is_empty() {
        return Ok(());
    }
    if ctx.program.units.len() >= MAX_UNITS {
        return Err(ToolError(
            "Permission shell inspection limit reached".into(),
        ));
    }
    let head_word = &stmt.args[0].items[0];
    let head = head_word.literal.as_deref().unwrap_or(&head_word.raw);
    let wrapper = is_wrapper_name(head);
    ctx.program.units.push(Unit {
        values: statement_unit_values(stmt, head),
        wrapper,
        argv: None,
        read_only: ReadOnlyVerdict::Explicit(read_only),
    });
    if wrapper {
        let pairs = flatten_statement_words(&stmt.args);
        let _ = inspect_wrapper_ctx(&pairs, cwd, ctx, depth, false)?;
        return Ok(());
    }
    extract_statement_paths(stmt, head, cwd, ctx.home, ctx.program)
}

fn statement_unit_values(stmt: &Statement, head: &str) -> Vec<String> {
    let mut values = vec![stmt.raw.clone()];
    let base = basename_any(head);
    if base != head {
        let rest = stmt
            .raw
            .split_once(char::is_whitespace)
            .map(|(_, tail)| tail.trim_start())
            .unwrap_or("");
        let short = format!("{base} {rest}").trim_end().to_owned();
        if !values.contains(&short) {
            values.push(short);
        }
    }
    values
}

fn flatten_statement_words(args: &[ArgGroup]) -> Vec<(&str, Option<&str>)> {
    args.iter()
        .flat_map(|group| group.items.iter())
        .map(|w| (w.raw.as_str(), w.literal.as_deref()))
        .collect()
}

fn basename_any(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn statement_looks_powershell(stmt: &Statement) -> bool {
    let Some(first) = stmt.args.first().and_then(|g| g.items.first()) else {
        return false;
    };
    let head = first.literal.as_deref().unwrap_or(&first.raw);
    let lower = head.to_ascii_lowercase();
    if KNOWN_PS_CMDLETS.contains(&lower.as_str()) || PS_STANDALONE_ALIASES.contains(&lower.as_str())
    {
        return true;
    }
    is_pascal_case_ps_cmdlet(head)
}

fn is_pascal_case_ps_cmdlet(head: &str) -> bool {
    let Some((verb, noun)) = head.split_once('-') else {
        return false;
    };
    if verb.is_empty() || noun.is_empty() || noun.contains('-') {
        return false;
    }
    let starts_upper = verb.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && noun.chars().next().is_some_and(|c| c.is_ascii_uppercase());
    starts_upper
        && noun.chars().all(|c| c.is_ascii_alphabetic())
        && PS_VERBS.contains(&verb.to_ascii_lowercase().as_str())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WrapperFlag {
    SafeSwitch,
    SafeValue,
    WorkingDir,
    Command,
    Unsafe,
}

struct WrapperParse {
    safe_flags: bool,
    payload: Option<String>,
    payload_safe: bool,
    working_dir: Option<String>,
}

impl WrapperParse {
    fn unsafe_empty(working_dir: Option<String>) -> Self {
        Self {
            safe_flags: false,
            payload: None,
            payload_safe: false,
            working_dir,
        }
    }
}

enum WrapperStep {
    Advance(usize),
    Finish(WrapperParse),
}

struct WrapperScan {
    safe_flags: bool,
    working_dir: Option<String>,
}

fn parse_wrapper_args(args: &[(&str, Option<&str>)]) -> WrapperParse {
    let mut scan = WrapperScan {
        safe_flags: true,
        working_dir: None,
    };
    let mut at = 0;
    while at < args.len() {
        match step_wrapper_arg(&mut scan, args, at) {
            WrapperStep::Advance(step) => at += step,
            WrapperStep::Finish(done) => return done,
        }
    }
    WrapperParse::unsafe_empty(scan.working_dir)
}

fn step_wrapper_arg(
    scan: &mut WrapperScan,
    args: &[(&str, Option<&str>)],
    at: usize,
) -> WrapperStep {
    let (raw, decoded) = args[at];
    let lossy;
    let token = match decoded {
        Some(val) => val,
        None => {
            scan.safe_flags = false;
            lossy = unwrap_bash_quotes_lossy(raw);
            &lossy
        }
    };
    let Some((flag, inline_val)) = split_wrapper_flag(token) else {
        return step_wrapper_non_flag(scan);
    };
    dispatch_wrapper_flag(scan, args, at, &flag, inline_val, raw)
}

fn step_wrapper_non_flag(scan: &mut WrapperScan) -> WrapperStep {
    if scan.safe_flags {
        WrapperStep::Finish(WrapperParse::unsafe_empty(scan.working_dir.take()))
    } else {
        WrapperStep::Advance(1)
    }
}

fn dispatch_wrapper_flag(
    scan: &mut WrapperScan,
    args: &[(&str, Option<&str>)],
    at: usize,
    flag: &str,
    inline_val: Option<&str>,
    raw: &str,
) -> WrapperStep {
    match classify_wrapper_flag(flag) {
        WrapperFlag::SafeSwitch if inline_val.is_none() => WrapperStep::Advance(1),
        WrapperFlag::SafeValue => match consume_wrapper_value(args, at, inline_val) {
            Some(step) => WrapperStep::Advance(step),
            None => {
                scan.safe_flags = false;
                WrapperStep::Advance(1)
            }
        },
        WrapperFlag::WorkingDir => {
            scan.safe_flags = false;
            let (step, dir) = consume_wrapper_dir(args, at, inline_val);
            scan.working_dir = dir;
            WrapperStep::Advance(step)
        }
        WrapperFlag::Command => {
            finish_wrapper_command(scan, flag, inline_val, raw, &args[at + 1..])
        }
        _ => step_unsafe_wrapper_flag(scan, flag, raw),
    }
}

fn finish_wrapper_command(
    scan: &mut WrapperScan,
    flag: &str,
    inline_val: Option<&str>,
    raw: &str,
    rest: &[(&str, Option<&str>)],
) -> WrapperStep {
    let canonical = matches!(flag, "-c" | "-command")
        && inline_val.is_none()
        && !raw.contains(['\'', '"', '\\', '$', '`']);
    let (payload, payload_safe) = match inline_val {
        Some(val) => extract_inline_command_payload(val, rest),
        None => extract_command_payload(rest),
    };
    WrapperStep::Finish(WrapperParse {
        safe_flags: scan.safe_flags && canonical,
        payload,
        payload_safe: payload_safe && canonical,
        working_dir: scan.working_dir.take(),
    })
}

fn step_unsafe_wrapper_flag(scan: &mut WrapperScan, flag: &str, raw: &str) -> WrapperStep {
    scan.safe_flags = false;
    if is_terminal_unsafe_wrapper_flag(flag) || raw == "-" {
        return WrapperStep::Finish(WrapperParse::unsafe_empty(scan.working_dir.take()));
    }
    WrapperStep::Advance(1)
}

fn is_terminal_unsafe_wrapper_flag(flag: &str) -> bool {
    flag == "-ec"
        || (flag.len() >= 2 && ("-encodedcommand".starts_with(flag) || "-file".starts_with(flag)))
}

fn split_wrapper_flag(token: &str) -> Option<(String, Option<&str>)> {
    let first = token.chars().next()?;
    if !is_ps_dash(first) || token.len() == first.len_utf8() {
        return None;
    }
    let body = &token[first.len_utf8()..];
    let (name, inline) = match body.split_once(':') {
        Some((n, v)) => (n, Some(v)),
        None => (body, None),
    };
    Some((format!("-{}", name.to_ascii_lowercase()), inline))
}

fn classify_wrapper_flag(flag: &str) -> WrapperFlag {
    match flag {
        "-noprofile" | "-nop" | "-noninteractive" | "-noni" | "-nologo" | "-nol" | "-sta"
        | "-mta" => WrapperFlag::SafeSwitch,
        "-executionpolicy" | "-ep" | "-ex" | "-windowstyle" | "-w" | "-outputformat" | "-of"
        | "-inputformat" | "-if" => WrapperFlag::SafeValue,
        "-workingdirectory" | "-wd" => WrapperFlag::WorkingDir,
        _ if flag.len() >= 2 && "-command".starts_with(flag) => WrapperFlag::Command,
        _ => WrapperFlag::Unsafe,
    }
}

fn consume_wrapper_value(
    args: &[(&str, Option<&str>)],
    at: usize,
    inline_val: Option<&str>,
) -> Option<usize> {
    if let Some(val) = inline_val {
        return (!val.is_empty()).then_some(1);
    }
    let next = args.get(at + 1)?.1?;
    (!next.is_empty() && !next.starts_with('-')).then_some(2)
}

fn consume_wrapper_dir(
    args: &[(&str, Option<&str>)],
    at: usize,
    inline_val: Option<&str>,
) -> (usize, Option<String>) {
    if let Some(val) = inline_val {
        return (1, (!val.is_empty()).then(|| val.to_owned()));
    }
    let dir = args
        .get(at + 1)
        .and_then(|(raw, dec)| strip_matching_quotes(raw).or(*dec))
        .map(str::to_owned);
    (if dir.is_some() { 2 } else { 1 }, dir)
}

fn extract_inline_command_payload(
    val: &str,
    rest: &[(&str, Option<&str>)],
) -> (Option<String>, bool) {
    if rest.is_empty() && (val.is_empty() || val == "-") {
        return (None, false);
    }
    let mut parts = Vec::with_capacity(rest.len() + 1);
    if !val.is_empty() {
        parts.push(val.to_owned());
    }
    for &(raw, decoded) in rest {
        let (part, _) = unwrap_shell_word(raw, decoded);
        parts.push(part);
    }
    (Some(parts.join(" ")), false)
}

fn extract_command_payload(rest: &[(&str, Option<&str>)]) -> (Option<String>, bool) {
    if rest.is_empty() {
        return (None, false);
    }
    if rest.len() == 1 && rest[0].1 == Some("-") {
        return (None, false);
    }
    let mut parts = Vec::with_capacity(rest.len());
    let mut all_safe = true;
    for &(raw, decoded) in rest {
        let (part, safe) = unwrap_shell_word(raw, decoded);
        all_safe &= safe;
        parts.push(part);
    }
    (Some(parts.join(" ")), all_safe)
}

fn unwrap_shell_word(raw: &str, decoded: Option<&str>) -> (String, bool) {
    if let Some(val) = decoded {
        return (val.to_owned(), is_shell_word_safe(raw));
    }
    (unwrap_bash_quotes_lossy(raw), false)
}

fn is_shell_word_safe(raw: &str) -> bool {
    let mut chars = raw.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if !step_shell_word_safe(c, &mut chars, &mut quote) {
            return false;
        }
    }
    quote.is_none()
}

fn step_shell_word_safe(
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: &mut Option<char>,
) -> bool {
    match *quote {
        Some('\'') => {
            if c == '\'' {
                *quote = None;
            }
            true
        }
        Some('"') => step_double_quote_safe(c, chars, quote),
        _ => {
            if matches!(c, '\'' | '"') {
                *quote = Some(c);
                true
            } else {
                !matches!(c, '$' | '`' | '\\')
            }
        }
    }
}

fn step_double_quote_safe(
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: &mut Option<char>,
) -> bool {
    match c {
        '"' => {
            *quote = None;
            true
        }
        '$' | '`' => false,
        '\\' => match chars.peek().copied() {
            Some('"') => {
                chars.next();
                true
            }
            Some('$' | '`' | '\\' | '\n') | None => false,
            Some(_) => true,
        },
        _ => true,
    }
}

fn unwrap_bash_quotes_lossy(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        step_lossy_quote_char(c, &mut chars, &mut quote, &mut out);
    }
    out
}

fn step_lossy_quote_char(
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: &mut Option<char>,
    out: &mut String,
) {
    match *quote {
        Some('\'') => {
            if c == '\'' {
                *quote = None;
            } else {
                out.push(c);
            }
        }
        Some('"') => step_lossy_double_quote(c, chars, quote, out),
        _ => {
            if matches!(c, '\'' | '"') {
                *quote = Some(c);
            } else {
                out.push(c);
            }
        }
    }
}

fn step_lossy_double_quote(
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: &mut Option<char>,
    out: &mut String,
) {
    if c == '"' {
        *quote = None;
    } else if c == '\\' && chars.peek() == Some(&'"') {
        chars.next();
        out.push('"');
    } else {
        out.push(c);
    }
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    unsafe_syntax: bool,
}

fn is_ps_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn is_ps_double_quote(c: char) -> bool {
    matches!(c, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

fn is_ps_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}')
}

fn is_word_break(c: char) -> bool {
    c.is_whitespace() || matches!(c, '|' | ',' | ';' | '>' | '<' | '&' | '{' | '}' | '(' | ')')
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            unsafe_syntax: false,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn tokenize(mut self) -> (Vec<Token>, bool) {
        let mut tokens = Vec::new();
        while let Some(tok) = self.next_token() {
            tokens.push(tok);
        }
        (tokens, self.unsafe_syntax)
    }

    fn next_token(&mut self) -> Option<Token> {
        self.skip_ws_and_comments();
        let start = self.pos;
        if let Some(word) = self.try_scan_dotnet_read_call() {
            return Some(Token {
                kind: TokenKind::Word(word),
                start,
                end: self.pos,
            });
        }
        let ch = self.peek()?;
        if let Some(kind) = self.scan_operator(ch) {
            return Some(Token {
                kind,
                start,
                end: self.pos,
            });
        }
        let word = self.scan_word();
        Some(Token {
            kind: TokenKind::Word(word),
            start,
            end: self.pos,
        })
    }

    fn try_scan_dotnet_read_call(&mut self) -> Option<PsWord> {
        let len = dotnet_read_all_text_prefix_len(self.rest())?;
        let raw = self.src[self.pos..self.pos + len].to_owned();
        self.pos += len;
        Some(PsWord {
            literal: Some(raw.clone()),
            raw,
            quoted: false,
            starts_quoted: false,
            has_unsafe: false,
        })
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while self
                .peek()
                .is_some_and(|c| c.is_whitespace() && !matches!(c, '\n' | '\r'))
            {
                self.bump();
            }
            if self.rest().starts_with("<#") {
                self.unsafe_syntax = true;
                self.skip_block_comment();
            } else if self.peek() == Some('#') {
                self.unsafe_syntax = true;
                while self.peek().is_some_and(|c| !matches!(c, '\n' | '\r')) {
                    self.bump();
                }
            } else {
                break;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        if let Some(offset) = self.rest().find("#>") {
            self.pos += offset + 2;
        } else {
            self.pos = self.src.len();
        }
    }

    fn scan_operator(&mut self, ch: char) -> Option<TokenKind> {
        let rest = self.rest();
        if ch == '>' || is_stream_redirect_prefix(rest) {
            return Some(self.scan_redirect());
        }
        if rest.starts_with("$(") || rest.starts_with("@(") || rest.starts_with("@{") {
            self.pos += 2;
            self.unsafe_syntax = true;
            return Some(TokenKind::OpenGroup);
        }
        if rest.starts_with("&&") || rest.starts_with("||") {
            self.pos += 2;
            self.unsafe_syntax = true;
            return Some(TokenKind::Separator);
        }
        self.scan_single_char_operator(ch)
    }

    fn scan_single_char_operator(&mut self, ch: char) -> Option<TokenKind> {
        let kind = match ch {
            '|' => TokenKind::Pipe,
            ',' => TokenKind::Comma,
            ';' | '\n' | '\r' => {
                self.unsafe_syntax = true;
                TokenKind::Separator
            }
            '{' | '(' => {
                self.unsafe_syntax = true;
                TokenKind::OpenGroup
            }
            '}' | ')' => {
                self.unsafe_syntax = true;
                TokenKind::CloseGroup
            }
            '&' => {
                self.unsafe_syntax = true;
                TokenKind::CallOp
            }
            '<' => {
                self.unsafe_syntax = true;
                TokenKind::InputRedirect
            }
            _ => return None,
        };
        self.bump();
        Some(kind)
    }

    fn scan_redirect(&mut self) -> TokenKind {
        self.unsafe_syntax = true;
        if matches!(self.peek(), Some('1'..='6' | '*')) {
            self.bump();
        }
        self.bump();
        if self.peek() == Some('>') {
            self.bump();
            return TokenKind::Redirect(RedirectKind::FileWrite);
        }
        if self.rest().starts_with('&') && is_merge_target(self.rest()) {
            self.pos += 2;
            return TokenKind::Redirect(RedirectKind::Merge);
        }
        TokenKind::Redirect(RedirectKind::FileWrite)
    }

    fn scan_word(&mut self) -> PsWord {
        let start = self.pos;
        let mut lit = Some(String::new());
        let mut quoted = false;
        let mut starts_quoted = false;
        let mut has_unsafe = false;
        let mut first_char = true;
        while let Some(ch) = self.peek() {
            if is_word_break(ch) || self.starts_subexpr() {
                break;
            }
            if is_ps_single_quote(ch) {
                quoted = true;
                starts_quoted |= first_char;
                self.scan_single_quoted(&mut lit, &mut has_unsafe);
            } else if is_ps_double_quote(ch) {
                quoted = true;
                starts_quoted |= first_char;
                self.scan_double_quoted(&mut lit, &mut has_unsafe);
            } else {
                self.scan_unquoted_char(ch, first_char, &mut lit, &mut has_unsafe);
            }
            first_char = false;
        }
        PsWord {
            raw: self.src[start..self.pos].to_owned(),
            literal: lit,
            quoted,
            starts_quoted,
            has_unsafe,
        }
    }

    fn starts_subexpr(&self) -> bool {
        let rest = self.rest();
        rest.starts_with("$(") || rest.starts_with("@(") || rest.starts_with("@{")
    }

    fn scan_single_quoted(&mut self, lit: &mut Option<String>, has_unsafe: &mut bool) {
        self.bump();
        while let Some(ch) = self.bump() {
            if is_ps_single_quote(ch) {
                if self.peek().is_some_and(is_ps_single_quote) {
                    self.bump();
                    push_lit(lit, '\'');
                } else {
                    return;
                }
            } else {
                push_lit(lit, ch);
            }
        }
        *lit = None;
        *has_unsafe = true;
        self.unsafe_syntax = true;
    }

    fn scan_double_quoted(&mut self, lit: &mut Option<String>, has_unsafe: &mut bool) {
        self.bump();
        while let Some(ch) = self.bump() {
            if is_ps_double_quote(ch) {
                if self.peek().is_some_and(is_ps_double_quote) {
                    self.bump();
                    push_lit(lit, '"');
                } else {
                    return;
                }
            } else if matches!(ch, '$' | '`') {
                *lit = None;
                *has_unsafe = true;
                self.unsafe_syntax = true;
                if ch == '`' {
                    self.bump();
                }
            } else {
                push_lit(lit, ch);
            }
        }
        *lit = None;
        *has_unsafe = true;
        self.unsafe_syntax = true;
    }

    fn scan_unquoted_char(
        &mut self,
        ch: char,
        first_char: bool,
        lit: &mut Option<String>,
        has_unsafe: &mut bool,
    ) {
        self.bump();
        if matches!(ch, '$' | '`') {
            *lit = None;
            *has_unsafe = true;
            self.unsafe_syntax = true;
            if ch == '`' {
                self.bump();
            }
            return;
        }
        if ch == '=' || (first_char && ch == '@') {
            *has_unsafe = true;
            self.unsafe_syntax = true;
        }
        let mapped = if first_char && is_ps_dash(ch) {
            '-'
        } else {
            ch
        };
        push_lit(lit, mapped);
    }
}

fn push_lit(lit: &mut Option<String>, ch: char) {
    if let Some(buf) = lit {
        buf.push(ch);
    }
}

fn is_stream_redirect_prefix(rest: &str) -> bool {
    let mut chars = rest.chars();
    matches!(chars.next(), Some('1'..='6' | '*')) && chars.next() == Some('>')
}

fn is_merge_target(rest: &str) -> bool {
    let mut chars = rest.chars();
    chars.next() == Some('&') && matches!(chars.next(), Some('1'..='6'))
}

struct StatementBuilder<'a> {
    src: &'a str,
    statements: Vec<Statement>,
    args: Vec<ArgGroup>,
    redirects: Vec<RedirectTarget>,
    span: Option<(usize, usize)>,
    pending_comma: bool,
    single_pipeline: bool,
    unsafe_syntax: bool,
}

impl<'a> StatementBuilder<'a> {
    fn new(src: &'a str, unsafe_syntax: bool) -> Self {
        Self {
            src,
            statements: Vec::new(),
            args: Vec::new(),
            redirects: Vec::new(),
            span: None,
            pending_comma: false,
            single_pipeline: !unsafe_syntax,
            unsafe_syntax,
        }
    }

    fn extend_span(&mut self, start: usize, end: usize) {
        self.span = Some(match self.span {
            Some((s, _)) => (s, end),
            None => (start, end),
        });
    }

    fn flush(&mut self) {
        if self.pending_comma {
            self.unsafe_syntax = true;
            self.single_pipeline = false;
            self.pending_comma = false;
        }
        if self.args.is_empty() && self.redirects.is_empty() {
            self.span = None;
            return;
        }
        let raw = self
            .span
            .map(|(s, e)| self.src[s..e].trim().to_owned())
            .unwrap_or_default();
        self.statements.push(Statement {
            raw,
            args: std::mem::take(&mut self.args),
            redirects: std::mem::take(&mut self.redirects),
        });
        self.span = None;
    }

    fn push_word(&mut self, word: PsWord, start: usize, end: usize) {
        self.extend_span(start, end);
        if self.pending_comma {
            self.pending_comma = false;
            if let Some(last) = self.args.last_mut() {
                last.items.push(word);
                return;
            }
            self.unsafe_syntax = true;
            self.single_pipeline = false;
        }
        self.args.push(ArgGroup { items: vec![word] });
    }

    fn push_redirect(
        &mut self,
        kind: RedirectKind,
        next: Option<&Token>,
        start: usize,
        end: usize,
    ) -> usize {
        self.extend_span(start, end);
        self.single_pipeline = false;
        self.unsafe_syntax = true;
        if kind == RedirectKind::Merge {
            return 1;
        }
        match next {
            Some(Token {
                kind: TokenKind::Word(word),
                end: next_end,
                ..
            }) => {
                self.extend_span(start, *next_end);
                self.redirects.push(classify_redirect_target(word));
                2
            }
            _ => {
                self.redirects.push(RedirectTarget::Unresolved);
                1
            }
        }
    }
}

fn classify_redirect_target(word: &PsWord) -> RedirectTarget {
    if word.raw.eq_ignore_ascii_case("$null") {
        return RedirectTarget::SafeSink;
    }
    let Some(lit) = &word.literal else {
        return RedirectTarget::Unresolved;
    };
    if lit.is_empty() {
        return RedirectTarget::Unresolved;
    }
    if lit.eq_ignore_ascii_case("/dev/null") || lit.eq_ignore_ascii_case("nul") {
        return RedirectTarget::SafeSink;
    }
    RedirectTarget::Literal(lit.clone())
}

fn parse_script(source: &str) -> ParsedScript {
    let (tokens, lex_unsafe) = Lexer::new(source).tokenize();
    let mut builder = StatementBuilder::new(source, lex_unsafe);
    let mut at = 0;
    while let Some(tok) = tokens.get(at) {
        at += step_statement_token(&mut builder, &tokens, at, tok);
    }
    builder.flush();
    ParsedScript {
        statements: builder.statements,
        single_pipeline: builder.single_pipeline,
        unsafe_syntax: builder.unsafe_syntax,
    }
}

fn step_statement_token(
    builder: &mut StatementBuilder<'_>,
    tokens: &[Token],
    at: usize,
    tok: &Token,
) -> usize {
    match &tok.kind {
        TokenKind::Word(word) => {
            builder.push_word(word.clone(), tok.start, tok.end);
            1
        }
        TokenKind::Comma => {
            if builder.pending_comma || builder.args.is_empty() {
                builder.unsafe_syntax = true;
                builder.single_pipeline = false;
            }
            builder.pending_comma = true;
            builder.extend_span(tok.start, tok.end);
            1
        }
        TokenKind::Pipe => {
            if builder.args.is_empty() || tokens.get(at + 1).is_none() {
                builder.single_pipeline = false;
                builder.unsafe_syntax = true;
            }
            builder.flush();
            1
        }
        TokenKind::Redirect(kind) => {
            builder.push_redirect(*kind, tokens.get(at + 1), tok.start, tok.end)
        }
        TokenKind::Separator
        | TokenKind::OpenGroup
        | TokenKind::CloseGroup
        | TokenKind::CallOp
        | TokenKind::InputRedirect => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush();
            1
        }
    }
}

fn is_script_read_only(parsed: &ParsedScript) -> bool {
    if parsed.statements.is_empty() || parsed.unsafe_syntax || !parsed.single_pipeline {
        return false;
    }
    parsed
        .statements
        .iter()
        .enumerate()
        .all(|(idx, stmt)| is_stage_read_only(stmt, idx == 0))
}

fn is_stage_read_only(stmt: &Statement, is_source: bool) -> bool {
    if !stmt.redirects.is_empty() {
        return false;
    }
    if is_source && let Some(path) = dotnet_read_all_text_path(&stmt.raw) {
        return validate_path_operand(&path, true).is_some();
    }
    let Some((lower, rest)) = stage_head_and_args(stmt) else {
        return false;
    };
    if let Some(spec) = lookup_read_only_spec(&lower) {
        return (is_source || spec.allow_as_tail) && validate_read_only_args(spec, rest, is_source);
    }
    is_source && is_read_only_native_cli(&lower, rest)
}

fn stage_head_and_args(stmt: &Statement) -> Option<(String, &[ArgGroup])> {
    let (head_group, rest) = stmt.args.split_first()?;
    if head_group.items.len() != 1 || head_group.items[0].has_unsafe {
        return None;
    }
    let head = head_group.items[0].literal.as_deref()?;
    Some((head.to_ascii_lowercase(), rest))
}

fn lookup_read_only_spec(lower: &str) -> Option<&'static ReadOnlySpec> {
    READ_ONLY_SPECS
        .iter()
        .find(|(names, _)| names.contains(&lower))
        .map(|(_, spec)| spec)
}

fn is_read_only_native_cli(lower: &str, args: &[ArgGroup]) -> bool {
    let base = basename_any(lower);
    let native = base.strip_suffix(".exe").unwrap_or(base);
    if native != "git" {
        return false;
    }
    let mut argv = vec!["git".to_owned()];
    for group in args {
        let Some(arg) = native_git_arg(group) else {
            return false;
        };
        argv.push(arg);
    }
    crate::readonly::read_only(&argv)
}

fn native_git_arg(group: &ArgGroup) -> Option<String> {
    let [word] = group.items.as_slice() else {
        return None;
    };
    let lit = word.literal.as_deref()?;
    if word.has_unsafe
        || lit.starts_with('@')
        || is_disallowed_git_flag(lit)
        || is_external_git_arg(lit)
    {
        return None;
    }
    Some(lit.to_owned())
}

fn is_disallowed_git_flag(lit: &str) -> bool {
    if lit.starts_with("-C") {
        return true;
    }
    let name = lit.split_once('=').map_or(lit, |(flag, _)| flag);
    name.strip_prefix("--").is_some_and(|long| {
        !long.is_empty()
            && ["git-dir", "work-tree", "no-index"]
                .iter()
                .any(|flag| flag.starts_with(long))
    })
}

fn is_external_git_arg(lit: &str) -> bool {
    if is_external_git_path(lit) {
        return true;
    }
    if let Some((_, val)) = lit.starts_with('-').then(|| lit.split_once('=')).flatten() {
        return is_external_git_path(val);
    }
    let bytes = lit.as_bytes();
    bytes.len() > 2
        && bytes[0] == b'-'
        && bytes[1].is_ascii_alphabetic()
        && is_external_git_path(&lit[2..])
}

fn is_external_git_path(value: &str) -> bool {
    is_unc_path(value)
        || value.starts_with(['/', '\\', '~'])
        || has_windows_drive_prefix(value)
        || value.split(['/', '\\']).any(|seg| seg == "..")
}

fn has_windows_drive_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn validate_read_only_args(spec: &ReadOnlySpec, args: &[ArgGroup], is_source: bool) -> bool {
    let mut path_count = 0;
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut has_named_pattern = false;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if group
            .items
            .iter()
            .any(|w| w.has_unsafe || w.literal.is_none())
        {
            return false;
        }
        if let Some(flag_text) = group.items[0].normalized_flag() {
            if group.items[0].quoted {
                return false;
            }
            let Some(step) = consume_read_only_flag(
                spec,
                args,
                at,
                &flag_text,
                &mut path_count,
                &mut has_named_pattern,
            ) else {
                return false;
            };
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    finalize_read_only_positionals(
        spec,
        &positionals,
        &mut path_count,
        has_named_pattern,
        is_source,
    )
    .is_some()
}

fn consume_read_only_flag(
    spec: &ReadOnlySpec,
    args: &[ArgGroup],
    at: usize,
    flag_text: &str,
    path_count: &mut usize,
    has_named_pattern: &mut bool,
) -> Option<usize> {
    let (name, inline) = match flag_text.split_once(':') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (flag_text.to_ascii_lowercase(), None),
    };
    if spec.switch_flags.contains(&name.as_str()) {
        return (inline.is_none() && args[at].items.len() == 1).then_some(1);
    }
    let content_reader = matches!(
        spec.kind,
        ReadOnlyKind::ContentReader | ReadOnlyKind::SelectString
    );
    if spec.path_flags.contains(&name.as_str()) {
        return consume_read_only_path_flag(args, at, inline, content_reader, path_count);
    }
    if spec.value_flags.contains(&name.as_str()) {
        if name == "-pattern" {
            *has_named_pattern = true;
        }
        return consume_read_only_value_flag(spec, args, at, &name, inline);
    }
    None
}

fn consume_read_only_path_flag(
    args: &[ArgGroup],
    at: usize,
    inline: Option<&str>,
    content_reader: bool,
    path_count: &mut usize,
) -> Option<usize> {
    if let Some(first) = inline {
        validate_path_operand(first, content_reader)?;
        *path_count += 1;
        count_validated_words(&args[at].items[1..], content_reader, false, path_count)?;
        return Some(1);
    }
    if args[at].items.len() != 1 {
        return None;
    }
    let next = args.get(at + 1)?;
    count_validated_words(&next.items, content_reader, true, path_count)?;
    Some(2)
}

fn count_validated_words(
    items: &[PsWord],
    content_reader: bool,
    reject_flag: bool,
    path_count: &mut usize,
) -> Option<()> {
    for item in items {
        if reject_flag && item.normalized_flag().is_some() {
            return None;
        }
        validate_path_operand(item.literal.as_deref()?, content_reader)?;
        *path_count += 1;
    }
    Some(())
}

fn consume_read_only_value_flag(
    spec: &ReadOnlySpec,
    args: &[ArgGroup],
    at: usize,
    name: &str,
    inline: Option<&str>,
) -> Option<usize> {
    if let Some(val) = inline {
        return validate_value_str(spec, name, val).then_some(1);
    }
    if args[at].items.len() != 1 {
        return None;
    }
    let next = args.get(at + 1)?;
    for item in &next.items {
        validate_value_word(spec, name, item)?;
    }
    Some(2)
}

fn validate_value_str(spec: &ReadOnlySpec, name: &str, value: &str) -> bool {
    !value.is_empty() && !value.starts_with('@') && check_property_value(spec, name, value)
}

fn validate_value_word(spec: &ReadOnlySpec, name: &str, item: &PsWord) -> Option<()> {
    let lit = item.literal.as_deref()?;
    if item.has_unsafe || item.normalized_flag().is_some() {
        return None;
    }
    validate_value_str(spec, name, lit).then_some(())
}

fn check_property_value(spec: &ReadOnlySpec, flag_name: &str, value: &str) -> bool {
    if matches!(spec.kind, ReadOnlyKind::PropertyFilter)
        && matches!(
            flag_name,
            "-name" | "-property" | "-excludeproperty" | "-expandproperty" | "-groupby"
        )
    {
        return is_safe_identifier(value);
    }
    true
}

fn finalize_read_only_positionals(
    spec: &ReadOnlySpec,
    positionals: &[&ArgGroup],
    path_count: &mut usize,
    has_named_pattern: bool,
    is_source: bool,
) -> Option<()> {
    match spec.kind {
        ReadOnlyKind::NoArgs => positionals.is_empty().then_some(()),
        ReadOnlyKind::ValueOnly => validate_non_path_positionals(positionals, false, true),
        ReadOnlyKind::PropertyFilter => validate_non_path_positionals(positionals, true, true),
        ReadOnlyKind::ContentReader => {
            finalize_path_positionals(positionals, true, true, path_count)
        }
        ReadOnlyKind::ListingReader { require_path } => {
            finalize_path_positionals(positionals, false, require_path, path_count)
        }
        ReadOnlyKind::SelectString => finalize_select_string_positionals(
            positionals,
            path_count,
            has_named_pattern,
            is_source,
        ),
    }
}

fn finalize_path_positionals(
    positionals: &[&ArgGroup],
    content_reader: bool,
    require_path: bool,
    path_count: &mut usize,
) -> Option<()> {
    count_validated_paths(positionals, content_reader, path_count)?;
    (!require_path || *path_count > 0).then_some(())
}

fn finalize_select_string_positionals(
    positionals: &[&ArgGroup],
    path_count: &mut usize,
    has_named_pattern: bool,
    is_source: bool,
) -> Option<()> {
    let skip = usize::from(!has_named_pattern);
    if skip == 1 {
        let pat_group = *positionals.first()?;
        validate_non_path_positionals(&[pat_group], false, false)?;
    }
    finalize_path_positionals(&positionals[skip..], true, is_source, path_count)
}

fn validate_non_path_positionals(
    groups: &[&ArgGroup],
    ident_only: bool,
    reject_provider: bool,
) -> Option<()> {
    for group in groups {
        for item in &group.items {
            if !is_valid_non_path_word(item, ident_only, reject_provider) {
                return None;
            }
        }
    }
    Some(())
}

fn is_valid_non_path_word(item: &PsWord, ident_only: bool, reject_provider: bool) -> bool {
    let Some(lit) = item.literal.as_deref() else {
        return false;
    };
    if lit.starts_with('@') || is_unc_path(lit) {
        return false;
    }
    if reject_provider && is_provider_or_ads_path(lit) {
        return false;
    }
    !ident_only || is_safe_identifier(lit)
}

fn count_validated_paths(
    groups: &[&ArgGroup],
    content_reader: bool,
    path_count: &mut usize,
) -> Option<()> {
    for group in groups {
        count_validated_words(&group.items, content_reader, false, path_count)?;
    }
    Some(())
}

fn is_safe_identifier(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    !is_ps_dash(first)
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn dotnet_read_all_text_prefix_len(rest: &str) -> Option<usize> {
    let prefix_len = dotnet_read_prefix_len(rest)?;
    let tail = &rest[prefix_len..];
    let close = find_dotnet_close_paren(tail)?;
    let candidate = &rest[..prefix_len + close + 1];
    dotnet_read_all_text_path(candidate)?;
    Some(prefix_len + close + 1)
}

fn dotnet_read_prefix_len(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("[system.io.file]::readalltext(") {
        Some("[system.io.file]::readalltext(".len())
    } else if lower.starts_with("[io.file]::readalltext(") {
        Some("[io.file]::readalltext(".len())
    } else {
        None
    }
}

fn find_dotnet_close_paren(tail: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (idx, ch) in tail.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == ')' {
            return Some(idx);
        }
    }
    None
}

fn dotnet_read_all_text_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let prefix_len = dotnet_read_prefix_len(trimmed)?;
    let rest = trimmed.get(prefix_len..)?.strip_suffix(')')?.trim();
    strip_dotnet_quoted_arg(rest)
}

fn strip_dotnet_quoted_arg(rest: &str) -> Option<String> {
    if let Some(inner) = rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return (!inner.contains('\'')).then(|| inner.to_owned());
    }
    if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return (!inner.contains(['"', '$', '`'])).then(|| inner.to_owned());
    }
    None
}

fn validate_path_operand(value: &str, content_reader: bool) -> Option<String> {
    if value.is_empty() || value.starts_with('@') {
        return None;
    }
    if is_unc_path(value) || is_provider_or_ads_path(value) {
        return None;
    }
    if !has_wildcard(value) {
        return Some(normalize_ps_path(value));
    }
    (!content_reader).then(|| normalize_ps_path(&wildcard_parent(value)))
}

fn is_unc_path(value: &str) -> bool {
    value.starts_with("\\\\") || value.starts_with("//")
}

fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn is_provider_or_ads_path(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    if colon == 1 && is_windows_drive_path(value) {
        return value[2..].contains(':');
    }
    true
}

fn has_wildcard(value: &str) -> bool {
    value.contains(['*', '?', '[', ']'])
}

fn wildcard_parent(value: &str) -> String {
    let cut = value.find(['*', '?', '[', ']']).unwrap_or(value.len());
    let prefix = &value[..cut];
    match prefix.rfind(['/', '\\']) {
        Some(sep) => prefix[..=sep].to_owned(),
        None => ".".to_owned(),
    }
}

fn normalize_ps_path(value: &str) -> String {
    value.replace('\\', "/")
}

fn extract_redirects(
    redirects: &[RedirectTarget],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for target in redirects {
        match target {
            RedirectTarget::Literal(raw) => {
                emit_ps_path(program, raw, cwd, home, "write")?;
            }
            RedirectTarget::SafeSink => {}
            RedirectTarget::Unresolved => {
                program.unresolved_write = true;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum WriteCmdlet {
    AllWrite,
    Copy,
    Move,
    ContentWrite,
    OutFile,
    TeeObject,
    NewItem,
    RenameItem,
    SetLocation,
}

const WRITE_CMDS: &[(&[&str], WriteCmdlet)] = &[
    (
        &[
            "remove-item",
            "ri",
            "rd",
            "del",
            "erase",
            "rm",
            "rmdir",
            "clear-content",
            "clc",
        ],
        WriteCmdlet::AllWrite,
    ),
    (&["copy-item", "cpi", "copy", "cp"], WriteCmdlet::Copy),
    (&["move-item", "mi", "move", "mv"], WriteCmdlet::Move),
    (
        &["set-content", "sc", "add-content", "ac", "set-item", "si"],
        WriteCmdlet::ContentWrite,
    ),
    (&["out-file"], WriteCmdlet::OutFile),
    (&["tee-object", "tee"], WriteCmdlet::TeeObject),
    (&["new-item", "ni"], WriteCmdlet::NewItem),
    (&["rename-item", "rni", "ren"], WriteCmdlet::RenameItem),
    (
        &[
            "set-location",
            "sl",
            "cd",
            "chdir",
            "push-location",
            "pushd",
        ],
        WriteCmdlet::SetLocation,
    ),
];

fn lookup_write_cmdlet(lower: &str) -> Option<WriteCmdlet> {
    WRITE_CMDS
        .iter()
        .find(|(names, _)| names.contains(&lower))
        .map(|(_, kind)| *kind)
}

fn extract_statement_paths(
    stmt: &Statement,
    head: &str,
    cwd: &mut PathBuf,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if let Some(path) = dotnet_read_all_text_path(&stmt.raw) {
        return emit_ps_path(program, &path, cwd, home, "read");
    }
    let lower = head.to_ascii_lowercase();
    let args = &stmt.args[1..];
    match lookup_write_cmdlet(&lower) {
        Some(kind) => dispatch_write_cmdlet(kind, args, cwd, home, program),
        None => extract_read_cmdlet_paths(&lower, args, cwd, home, program),
    }
}

fn dispatch_write_cmdlet(
    kind: WriteCmdlet,
    args: &[ArgGroup],
    cwd: &mut PathBuf,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    match kind {
        WriteCmdlet::AllWrite => extract_all_write_paths(args, cwd, home, program),
        WriteCmdlet::Copy => extract_copy_or_move(args, "read", cwd, home, program),
        WriteCmdlet::Move => extract_copy_or_move(args, "write", cwd, home, program),
        WriteCmdlet::ContentWrite => extract_single_target_write(
            args,
            PATH_FLAGS,
            &[
                "-value",
                "-encoding",
                "-filter",
                "-include",
                "-exclude",
                "-stream",
                "-delimiter",
            ],
            cwd,
            home,
            program,
        ),
        WriteCmdlet::OutFile => extract_single_target_write(
            args,
            FILE_PATH_FLAGS,
            &["-encoding", "-width", "-inputobject"],
            cwd,
            home,
            program,
        ),
        WriteCmdlet::TeeObject => extract_single_target_write(
            args,
            FILE_PATH_FLAGS,
            &["-variable", "-inputobject"],
            cwd,
            home,
            program,
        ),
        WriteCmdlet::NewItem => extract_new_item(args, cwd, home, program),
        WriteCmdlet::RenameItem => extract_rename_item(args, cwd, home, program),
        WriteCmdlet::SetLocation => extract_set_location(args, cwd, home, program),
    }
}

fn extract_all_write_paths(
    args: &[ArgGroup],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let skip_flags = &["-filter", "-include", "-exclude", "-stream"];
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, values) = consume_named_flag(args, at, &flag_text, PATH_FLAGS, skip_flags);
            emit_ps_paths(&values, "write", cwd, home, program)?;
            at += step;
        } else {
            emit_group_list(&[group], "write", cwd, home, program)?;
            at += 1;
        }
    }
    Ok(())
}

fn extract_copy_or_move(
    args: &[ArgGroup],
    source_dir: &'static str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let skip_flags = &[
        "-filter",
        "-include",
        "-exclude",
        "-fromsession",
        "-tosession",
    ];
    let mut has_source = false;
    let mut has_dest = false;
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, src_vals) = consume_named_flag(args, at, &flag_text, PATH_FLAGS, skip_flags);
            if !src_vals.is_empty() {
                has_source = true;
                emit_ps_paths(&src_vals, source_dir, cwd, home, program)?;
                at += step;
                continue;
            }
            let (dstep, dst_vals) =
                consume_named_flag(args, at, &flag_text, DEST_FLAGS, skip_flags);
            if !dst_vals.is_empty() {
                has_dest = true;
                emit_ps_paths(&dst_vals, "write", cwd, home, program)?;
                at += dstep;
                continue;
            }
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    emit_copy_positionals(
        &positionals,
        has_source,
        has_dest,
        source_dir,
        cwd,
        home,
        program,
    )
}

fn emit_copy_positionals(
    positionals: &[&ArgGroup],
    has_source: bool,
    has_dest: bool,
    source_dir: &'static str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_dest && !has_source {
        return emit_group_list(positionals, source_dir, cwd, home, program);
    }
    if has_source || positionals.len() <= 1 {
        return emit_group_list(positionals, "write", cwd, home, program);
    }
    let last = positionals.len() - 1;
    emit_group_list(&positionals[..last], source_dir, cwd, home, program)?;
    emit_group_list(&positionals[last..], "write", cwd, home, program)
}

fn extract_single_target_write(
    args: &[ArgGroup],
    target_flags: &[&str],
    skip_flags: &[&str],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut has_target = false;
    let mut first_pos: Option<&ArgGroup> = None;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, values) = consume_named_flag(args, at, &flag_text, target_flags, skip_flags);
            has_target |= !values.is_empty();
            emit_ps_paths(&values, "write", cwd, home, program)?;
            at += step;
        } else {
            first_pos = first_pos.or(Some(group));
            at += 1;
        }
    }
    if !has_target && let Some(group) = first_pos {
        emit_group_list(&[group], "write", cwd, home, program)?;
    }
    Ok(())
}

fn emit_ps_paths(
    paths: &[String],
    direction: &'static str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for path in paths {
        emit_ps_path(program, path, cwd, home, direction)?;
    }
    Ok(())
}

fn extract_new_item(
    args: &[ArgGroup],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let skip_flags = &["-itemtype", "-type", "-value"];
    let mut paths: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut first_pos: Option<&ArgGroup> = None;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, pvals) = consume_named_flag(args, at, &flag_text, PATH_FLAGS, skip_flags);
            if !pvals.is_empty() {
                paths.extend(pvals);
                at += step;
                continue;
            }
            let (nstep, nvals) = consume_named_flag(args, at, &flag_text, &["-name"], skip_flags);
            if !nvals.is_empty() {
                names.extend(nvals);
                at += nstep;
                continue;
            }
            at += step;
        } else {
            if first_pos.is_none() {
                first_pos = Some(group);
            }
            at += 1;
        }
    }
    emit_new_item_targets(&paths, &names, first_pos, cwd, home, program)
}

fn emit_new_item_targets(
    paths: &[String],
    names: &[String],
    first_pos: Option<&ArgGroup>,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut roots: Vec<&str> = paths.iter().map(String::as_str).collect();
    if roots.is_empty()
        && let Some(group) = first_pos
    {
        roots.extend(group.items.iter().filter_map(|w| w.literal.as_deref()));
    }
    for root in &roots {
        emit_ps_path(program, root, cwd, home, "write")?;
    }
    for name in names {
        emit_new_item_name(&roots, name, cwd, home, program)?;
    }
    Ok(())
}

fn emit_new_item_name(
    roots: &[&str],
    name: &str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if roots.is_empty() {
        return emit_ps_path(program, name, cwd, home, "write");
    }
    for root in roots {
        let joined = format!("{}/{}", root.trim_end_matches(['/', '\\']), name);
        emit_ps_path(program, &joined, cwd, home, "write")?;
    }
    Ok(())
}

fn extract_rename_item(
    args: &[ArgGroup],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut sources: Vec<String> = Vec::new();
    let mut new_names: Vec<String> = Vec::new();
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, svals) = consume_named_flag(args, at, &flag_text, PATH_FLAGS, &[]);
            if !svals.is_empty() {
                sources.extend(svals);
                at += step;
                continue;
            }
            let (nstep, nvals) = consume_named_flag(args, at, &flag_text, &["-newname"], &[]);
            if !nvals.is_empty() {
                new_names.extend(nvals);
                at += nstep;
                continue;
            }
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    emit_rename_targets(
        &mut sources,
        &mut new_names,
        &positionals,
        cwd,
        home,
        program,
    )
}

fn emit_rename_targets(
    sources: &mut Vec<String>,
    new_names: &mut Vec<String>,
    positionals: &[&ArgGroup],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut pos_iter = positionals.iter();
    if sources.is_empty()
        && let Some(group) = pos_iter.next()
    {
        sources.extend(group.items.iter().filter_map(|w| w.literal.clone()));
    }
    if new_names.is_empty()
        && let Some(group) = pos_iter.next()
    {
        new_names.extend(group.items.iter().filter_map(|w| w.literal.clone()));
    }
    for src in sources.iter() {
        emit_ps_path(program, src, cwd, home, "write")?;
    }
    for name in new_names.iter() {
        emit_renamed_path(
            sources.first().map(String::as_str),
            name,
            cwd,
            home,
            program,
        )?;
    }
    Ok(())
}

fn emit_renamed_path(
    source: Option<&str>,
    new_name: &str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if !new_name.contains(['/', '\\'])
        && let Some(src) = source
        && let Some((parent, _)) = normalize_ps_path(src).rsplit_once('/')
    {
        let joined = format!("{parent}/{new_name}");
        return emit_ps_path(program, &joined, cwd, home, "write");
    }
    emit_ps_path(program, new_name, cwd, home, "write")
}

fn extract_set_location(
    args: &[ArgGroup],
    cwd: &mut PathBuf,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let Some(dir) = find_set_location_target(args) else {
        return Ok(());
    };
    if !is_unc_path(&dir) && !is_provider_or_ads_path(&dir) {
        let normalized = normalize_ps_path(&dir);
        emit_ps_path(program, &dir, cwd, home, "read")?;
        *cwd = Access::new(&normalized, cwd, home, None, "read")?.lexical;
    }
    Ok(())
}

fn find_set_location_target(args: &[ArgGroup]) -> Option<String> {
    let mut target: Option<String> = None;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, vals) =
                consume_named_flag(args, at, &flag_text, PATH_FLAGS, &["-stackname"]);
            target = target.or_else(|| vals.into_iter().next());
            at += step;
        } else {
            target = target.or_else(|| group.items[0].literal.clone());
            at += 1;
        }
    }
    target
}

fn is_path_read_spec(spec: &ReadOnlySpec) -> bool {
    matches!(
        spec.kind,
        ReadOnlyKind::ContentReader
            | ReadOnlyKind::ListingReader { .. }
            | ReadOnlyKind::SelectString
    )
}

fn extract_read_cmdlet_paths(
    lower: &str,
    args: &[ArgGroup],
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let Some(spec) = lookup_read_only_spec(lower).filter(|s| is_path_read_spec(s)) else {
        return Ok(());
    };
    let is_listing = matches!(spec.kind, ReadOnlyKind::ListingReader { .. });
    let mut has_pattern = false;
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            has_pattern |= flag_text.to_ascii_lowercase().starts_with("-pattern");
            let (step, vals) =
                consume_named_flag(args, at, &flag_text, spec.path_flags, spec.value_flags);
            emit_read_operands(&vals, is_listing, cwd, home, program)?;
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    let skip = usize::from(matches!(spec.kind, ReadOnlyKind::SelectString) && !has_pattern);
    for group in positionals.into_iter().skip(skip) {
        emit_read_group(group, is_listing, cwd, home, program)?;
    }
    Ok(())
}

fn emit_read_operands(
    paths: &[String],
    is_listing: bool,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for path in paths {
        emit_read_operand(program, path, is_listing, cwd, home)?;
    }
    Ok(())
}

fn emit_read_group(
    group: &ArgGroup,
    is_listing: bool,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for item in &group.items {
        if let Some(lit) = item.literal.as_deref() {
            emit_read_operand(program, lit, is_listing, cwd, home)?;
        }
    }
    Ok(())
}

fn emit_read_operand(
    program: &mut Program,
    raw: &str,
    is_listing: bool,
    cwd: &Path,
    home: &Path,
) -> Result<(), ToolError> {
    let target = if is_listing && has_wildcard(raw) {
        wildcard_parent(raw)
    } else {
        raw.to_owned()
    };
    emit_ps_path(program, &target, cwd, home, "read")
}

const SHORT_FLAG_PREFIXES: &[(&str, &str)] = &[
    ("-pa", "-path"),
    ("-li", "-literalpath"),
    ("-de", "-destination"),
    ("-it", "-itemtype"),
    ("-na", "-name"),
    ("-va", "-value"),
    ("-en", "-encoding"),
    ("-fi", "-filepath"),
    ("-fi", "-filter"),
    ("-ne", "-newname"),
];

enum NamedFlagAction {
    Target,
    Skip,
    Ignore,
}

fn flag_matches(name: &str, canonical: &str) -> bool {
    name == canonical
        || (name.len() >= 4 && canonical.starts_with(name))
        || SHORT_FLAG_PREFIXES
            .iter()
            .any(|&(prefix, target)| name == prefix && canonical == target)
}

fn flag_matches_any(name: &str, flags: &[&str]) -> bool {
    flags.iter().any(|&flag| flag_matches(name, flag))
}

fn is_skip_flag_exact(name: &str, skip_flags: &[&str]) -> bool {
    skip_flags.contains(&name) || COMMON_VALUE_FLAGS.contains(&name)
}

fn is_skip_flag_prefix(name: &str, skip_flags: &[&str]) -> bool {
    flag_matches_any(name, skip_flags) || flag_matches_any(name, COMMON_VALUE_FLAGS)
}

fn classify_named_flag(name: &str, target_flags: &[&str], skip_flags: &[&str]) -> NamedFlagAction {
    if target_flags.contains(&name) {
        NamedFlagAction::Target
    } else if is_skip_flag_exact(name, skip_flags) {
        NamedFlagAction::Skip
    } else if flag_matches_any(name, target_flags) {
        NamedFlagAction::Target
    } else if is_skip_flag_prefix(name, skip_flags) {
        NamedFlagAction::Skip
    } else {
        NamedFlagAction::Ignore
    }
}

fn consume_named_flag(
    args: &[ArgGroup],
    at: usize,
    flag_text: &str,
    target_flags: &[&str],
    skip_flags: &[&str],
) -> (usize, Vec<String>) {
    let (name, inline) = match flag_text.split_once(':') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (flag_text.to_ascii_lowercase(), None),
    };
    match classify_named_flag(&name, target_flags, skip_flags) {
        NamedFlagAction::Target => extract_flag_values(args, at, inline),
        NamedFlagAction::Skip => {
            let step = if inline.is_some() || args.get(at + 1).is_none() {
                1
            } else {
                2
            };
            (step, Vec::new())
        }
        NamedFlagAction::Ignore => (1, Vec::new()),
    }
}

fn extract_flag_values(args: &[ArgGroup], at: usize, inline: Option<&str>) -> (usize, Vec<String>) {
    let mut vals = Vec::new();
    if let Some(first) = inline {
        if !first.is_empty() {
            vals.push(first.to_owned());
        }
        vals.extend(args[at].items[1..].iter().filter_map(|w| w.literal.clone()));
        return (1, vals);
    }
    if let Some(next) = args.get(at + 1) {
        vals.extend(next.items.iter().filter_map(|w| w.literal.clone()));
        return (2, vals);
    }
    (1, vals)
}

fn emit_group_list(
    groups: &[&ArgGroup],
    direction: &'static str,
    cwd: &Path,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for group in groups {
        for item in &group.items {
            if let Some(lit) = item.literal.as_deref() {
                emit_ps_path(program, lit, cwd, home, direction)?;
            }
        }
    }
    Ok(())
}

fn emit_ps_path(
    program: &mut Program,
    raw: &str,
    cwd: &Path,
    home: &Path,
    direction: &'static str,
) -> Result<(), ToolError> {
    if raw.is_empty()
        || raw.contains(['\n', '\0'])
        || raw.starts_with('@')
        || is_unc_path(raw)
        || is_provider_or_ads_path(raw)
        || raw.eq_ignore_ascii_case("nul")
        || raw.eq_ignore_ascii_case("/dev/null")
    {
        return Ok(());
    }
    let normalized = normalize_ps_path(raw);
    push_access(program, &normalized, cwd, home, direction)
}

fn push_access(
    program: &mut Program,
    value: &str,
    cwd: &Path,
    home: &Path,
    direction: &'static str,
) -> Result<(), ToolError> {
    if program.paths.len() >= MAX_PATHS {
        return Err(ToolError("Permission shell path limit reached".into()));
    }
    program
        .paths
        .push(Access::new(value, cwd, home, None, direction)?);
    Ok(())
}
