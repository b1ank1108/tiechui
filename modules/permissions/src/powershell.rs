use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tiechui_plugin_api::{CancellationToken, ToolError};

use crate::bash::{Program, ReadOnlyVerdict, Unit};
use crate::path::Access;

const MAX_DEPTH: usize = 32;
const MAX_PATHS: usize = 8192;
const MAX_UNITS: usize = 8192;
const MAX_POSSIBLE_DIRS: usize = 4;
const CANCEL_CHECK_STRIDE: usize = 256;

const COMMON_VALUE_FLAGS: &[&str] = &[
    "-erroraction",
    "-ea",
    "-warningaction",
    "-wa",
    "-informationaction",
    "-infa",
    "-progressaction",
    "-proga",
    "-outvariable",
    "-ov",
    "-errorvariable",
    "-ev",
    "-warningvariable",
    "-wv",
    "-informationvariable",
    "-iv",
    "-pipelinevariable",
    "-pv",
    "-outbuffer",
    "-ob",
    "-credential",
];

const COMMON_SWITCH_FLAGS: &[&str] = &[
    "-verbose", "-vb", "-debug", "-db", "-whatif", "-wi", "-confirm", "-cf",
];

const SAFE_FILE_OBJECT_PROPERTIES: &[&str] = &[
    "name",
    "fullname",
    "length",
    "mode",
    "lastwritetime",
    "lastwritetimeutc",
    "creationtime",
    "creationtimeutc",
    "lastaccesstime",
    "lastaccesstimeutc",
    "extension",
    "directoryname",
    "basename",
    "psiscontainer",
    "exists",
    "attributes",
    "isreadonly",
    "path",
    "pschildname",
    "psparentpath",
];

const PATH_FLAGS: &[&str] = &["-path", "-literalpath", "-lp", "-pspath"];
const FILE_PATH_FLAGS: &[&str] = &["-filepath", "-literalpath", "-lp", "-path", "-pspath"];
const DEST_FLAGS: &[&str] = &["-destination", "-dest"];
const LITERAL_PATH_FLAGS: &[&str] = &["-literalpath", "-lp"];

const MODULE_PREFIXES: &[&str] = &[
    "microsoft.powershell.management\\",
    "microsoft.powershell.utility\\",
    "microsoft.powershell.core\\",
    "microsoft.powershell.security\\",
    "microsoft.powershell.archive\\",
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
    "clear-item",
    "rename-item",
    "set-item",
    "set-location",
    "push-location",
    "pop-location",
    "tee-object",
    "where-object",
    "foreach-object",
    "invoke-expression",
    "invoke-command",
    "start-process",
    "set-itemproperty",
    "new-itemproperty",
    "remove-itemproperty",
    "clear-itemproperty",
    "rename-itemproperty",
    "export-csv",
    "export-clixml",
    "compress-archive",
    "expand-archive",
    "set-acl",
];

const CONTROL_FLOW_KEYWORDS: &[&str] = &[
    "if", "elseif", "else", "switch", "for", "foreach", "while", "do", "try", "catch", "finally",
    "trap",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipelineOutput {
    Text,
    FileObject,
    OtherObject,
}

#[derive(Clone, Copy)]
enum StageOutputRule {
    Fixed(PipelineOutput),
    PreserveUpstream,
    PreserveUpstreamIfPiped,
    SelectObject,
    TextIfTextUpstream,
}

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
    output: StageOutputRule,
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
            output: StageOutputRule::Fixed(PipelineOutput::Text),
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
            output: StageOutputRule::Fixed(PipelineOutput::FileObject),
            path_flags: PATH_FLAGS,
            value_flags: &["-filter", "-include", "-exclude", "-attributes"],
            switch_flags: &[
                "-force",
                "-name",
                "-file",
                "-directory",
                "-hidden",
                "-readonly",
                "-system",
            ],
        },
    ),
    (
        &["get-item", "gi"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ListingReader { require_path: true },
            allow_as_tail: false,
            output: StageOutputRule::Fixed(PipelineOutput::FileObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::FileObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::FileObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::PreserveUpstream,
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
            output: StageOutputRule::SelectObject,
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
            output: StageOutputRule::Fixed(PipelineOutput::OtherObject),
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
            output: StageOutputRule::TextIfTextUpstream,
            path_flags: &[],
            value_flags: &["-width"],
            switch_flags: &["-stream", "-notrim"],
        },
    ),
    (
        &["write-output", "echo", "write"],
        ReadOnlySpec {
            kind: ReadOnlyKind::ValueOnly,
            allow_as_tail: false,
            output: StageOutputRule::PreserveUpstreamIfPiped,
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

    fn is_splat(&self) -> bool {
        !self.starts_quoted
            && (self.raw.starts_with('@')
                || self.literal.as_deref().is_some_and(|s| s.starts_with('@')))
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
    ConditionalAnd,
    ConditionalOr,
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
    in_uncertain_flow: bool,
    preceded_by_or: bool,
    has_pipe_in: bool,
}

struct ParsedScript {
    statements: Vec<Statement>,
    single_pipeline: bool,
    unsafe_syntax: bool,
    unresolved_dotnet_read: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FallbackCommand {
    pub payload: String,
    pub cwd: Option<PathBuf>,
    pub possible_dirs: Vec<PathBuf>,
    pub base: PathBuf,
    pub path_tainted: bool,
    pub has_prior_mutation: bool,
}

pub(crate) struct InspectOutcome {
    pub read_only: bool,
    pub fallbacks: Vec<FallbackCommand>,
}

struct InspectCtx<'a> {
    home: &'a Path,
    cancel: &'a CancellationToken,
    program: &'a mut Program,
    fallbacks: Vec<FallbackCommand>,
}

struct DirTracker {
    base: PathBuf,
    current: Option<PathBuf>,
    possible_dirs: Vec<PathBuf>,
    stack: Vec<Option<PathBuf>>,
    ever_changed: bool,
    created_dirs: HashSet<PathBuf>,
    verified_created_dirs: HashSet<PathBuf>,
    has_prior_mutation: bool,
    path_tainted: bool,
}

impl DirTracker {
    fn from_optional(
        current: Option<&Path>,
        possible_dirs: &[PathBuf],
        base: &Path,
        path_tainted: bool,
        has_prior_mutation: bool,
    ) -> Self {
        Self {
            base: base.to_owned(),
            current: current.map(Path::to_owned),
            possible_dirs: possible_dirs.to_vec(),
            stack: Vec::new(),
            ever_changed: false,
            created_dirs: HashSet::new(),
            verified_created_dirs: HashSet::new(),
            has_prior_mutation,
            path_tainted,
        }
    }

    fn unknown(base: &Path, path_tainted: bool, has_prior_mutation: bool) -> Self {
        Self {
            base: base.to_owned(),
            current: None,
            possible_dirs: Vec::new(),
            stack: Vec::new(),
            ever_changed: true,
            created_dirs: HashSet::new(),
            verified_created_dirs: HashSet::new(),
            has_prior_mutation,
            path_tainted,
        }
    }

    fn mark_unknown(&mut self) {
        self.current = None;
        self.possible_dirs.clear();
        self.stack.clear();
        self.ever_changed = true;
    }

    fn push_possible_dir(&mut self, dir: PathBuf) {
        if self.possible_dirs.len() < MAX_POSSIBLE_DIRS && !self.possible_dirs.contains(&dir) {
            self.possible_dirs.push(dir);
        }
    }

    fn record_mutation(&mut self) {
        self.has_prior_mutation = true;
        self.verified_created_dirs.clear();
    }

    fn is_verified_dir(&self, lexical: &Path) -> bool {
        self.verified_created_dirs.contains(lexical)
            || (!self.has_prior_mutation && lexical.is_dir())
    }

    fn resolve_base<'a>(&'a self, path: &str) -> Option<&'a Path> {
        match &self.current {
            Some(dir) => Some(dir.as_path()),
            None if is_absolute_or_home_ps_path(path) => Some(self.base.as_path()),
            None => None,
        }
    }

    fn chdir(
        &mut self,
        dir: &str,
        home: &Path,
        program: &mut Program,
        strict_wrapper: bool,
    ) -> Result<(), ToolError> {
        self.ever_changed = true;
        let normalized = normalize_ps_path(dir);
        emit_read_path(program, dir, self, home)?;
        if let Some(old) = self.current.clone() {
            let lexical = Access::new(&normalized, &old, home, None, "read")?.lexical;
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
        if is_absolute_or_home_ps_path(&normalized) {
            let lexical = Access::new(&normalized, &self.base, home, None, "read")?.lexical;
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
            let lexical = Access::new(&normalized, &cand, home, None, "read")?.lexical;
            self.push_possible_dir(lexical);
        }
        Ok(())
    }

    fn push_current(&mut self) {
        self.ever_changed = true;
        self.stack.push(self.current.clone());
    }

    fn push_location(
        &mut self,
        dir: &str,
        home: &Path,
        program: &mut Program,
    ) -> Result<(), ToolError> {
        let prev = self.current.clone();
        self.chdir(dir, home, program, false)?;
        if self.current.is_some() {
            self.stack.push(prev);
        }
        Ok(())
    }

    fn pop(&mut self) {
        self.ever_changed = true;
        if let Some(saved) = self.stack.pop() {
            self.current = saved;
            if self.current.is_some() {
                self.possible_dirs.clear();
            }
        } else {
            self.mark_unknown();
        }
    }

    fn record_created_dir(&mut self, normalized: &str, home: &Path) -> Result<(), ToolError> {
        if let Some(base) = self.resolve_base(normalized).map(Path::to_owned) {
            let lexical = Access::new(normalized, &base, home, None, "write")?.lexical;
            self.created_dirs.insert(lexical);
        }
        Ok(())
    }

    fn record_verified_created_dir(
        &mut self,
        normalized: &str,
        home: &Path,
    ) -> Result<(), ToolError> {
        if let Some(base) = self.resolve_base(normalized).map(Path::to_owned) {
            let lexical = Access::new(normalized, &base, home, None, "write")?.lexical;
            self.verified_created_dirs.insert(lexical.clone());
            self.created_dirs.insert(lexical);
        }
        Ok(())
    }
}

pub(crate) fn is_wrapper_name(head: &str) -> bool {
    let base = basename_any(head);
    matches!(
        base.to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    )
}

fn is_bare_wrapper_name(token: &str) -> bool {
    !token.contains(['/', '\\', ':', '\'', '"', '$', '`'])
        && matches!(
            token.to_ascii_lowercase().as_str(),
            "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
        )
}

#[cfg(test)]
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
    let mut tracker = DirTracker::from_optional(Some(cwd), &[], cwd, false, false);
    let read_only = inspect_script_with_result(command, &mut tracker, &mut ctx, depth, true)?;
    Ok(InspectOutcome {
        read_only,
        fallbacks: ctx.fallbacks,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn inspect_wrapper_words(
    words: &[(&str, Option<&str>)],
    cwd: Option<&Path>,
    possible_dirs: &[PathBuf],
    base_cwd: &Path,
    home: &Path,
    cancel: &CancellationToken,
    program: &mut Program,
    depth: usize,
    has_env: bool,
    has_prior_mutation: bool,
) -> Result<InspectOutcome, ToolError> {
    let mut ctx = InspectCtx {
        home,
        cancel,
        program,
        fallbacks: Vec::new(),
    };
    let read_only = inspect_wrapper_ctx(
        words,
        cwd,
        possible_dirs,
        base_cwd,
        &mut ctx,
        depth,
        has_env,
        has_prior_mutation,
    )?;
    Ok(InspectOutcome {
        read_only,
        fallbacks: ctx.fallbacks,
    })
}

#[allow(clippy::too_many_arguments)]
fn inspect_wrapper_ctx(
    words: &[(&str, Option<&str>)],
    cwd: Option<&Path>,
    possible_dirs: &[PathBuf],
    base_cwd: &Path,
    ctx: &mut InspectCtx<'_>,
    depth: usize,
    has_env: bool,
    has_prior_mutation: bool,
) -> Result<bool, ToolError> {
    let Some(((head_raw, head_decoded), rest)) = words.split_first() else {
        return Ok(false);
    };
    let parsed = parse_wrapper_args(rest);
    let mut tracker = apply_wrapper_working_dir(
        &parsed,
        cwd,
        possible_dirs,
        base_cwd,
        has_env,
        has_prior_mutation,
        ctx,
    )?;
    let allow_fast_pass = allow_wrapper_fast_pass(
        &parsed,
        head_raw,
        *head_decoded,
        tracker.current.is_some(),
        depth,
        has_env || tracker.path_tainted,
    );
    let Some(payload) = parsed.payload else {
        return Ok(false);
    };
    let inner_ro =
        inspect_script_with_result(&payload, &mut tracker, ctx, depth + 1, allow_fast_pass)?;
    Ok(allow_fast_pass && inner_ro)
}

fn push_fallback(fallbacks: &mut Vec<FallbackCommand>, payload: String, tracker: &DirTracker) {
    let entry = FallbackCommand {
        payload,
        cwd: tracker.current.clone(),
        possible_dirs: tracker.possible_dirs.clone(),
        base: tracker.base.clone(),
        path_tainted: tracker.path_tainted,
        has_prior_mutation: tracker.has_prior_mutation,
    };
    if !fallbacks.contains(&entry) {
        fallbacks.push(entry);
    }
}

fn apply_wrapper_working_dir(
    parsed: &WrapperParse,
    cwd: Option<&Path>,
    possible_dirs: &[PathBuf],
    base_cwd: &Path,
    path_tainted: bool,
    has_prior_mutation: bool,
    ctx: &mut InspectCtx<'_>,
) -> Result<DirTracker, ToolError> {
    match &parsed.working_dir {
        WrapperWorkingDir::Unchanged => Ok(DirTracker::from_optional(
            cwd,
            possible_dirs,
            base_cwd,
            path_tainted,
            has_prior_mutation,
        )),
        WrapperWorkingDir::Unknown => Ok(DirTracker::unknown(
            base_cwd,
            path_tainted,
            has_prior_mutation,
        )),
        WrapperWorkingDir::Known(dir) => {
            let mut tracker = DirTracker::from_optional(
                cwd,
                possible_dirs,
                base_cwd,
                path_tainted,
                has_prior_mutation,
            );
            tracker.chdir(dir, ctx.home, ctx.program, true)?;
            Ok(tracker)
        }
    }
}

fn allow_wrapper_fast_pass(
    parsed: &WrapperParse,
    head_raw: &str,
    head_decoded: Option<&str>,
    cwd_known: bool,
    depth: usize,
    has_env: bool,
) -> bool {
    !has_env
        && cwd_known
        && is_bare_wrapper_name(head_raw)
        && head_decoded.is_some_and(|d| d.eq_ignore_ascii_case(head_raw))
        && parsed.safe_flags
        && parsed.payload_safe
        && depth == 0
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
    tracker: &mut DirTracker,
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
    let parsed = parse_script(script, ctx.cancel)?;
    if parsed.unresolved_dotnet_read {
        ctx.program.unresolved_read = true;
    }
    let read_only = allow_read_only
        && !tracker.path_tainted
        && tracker.current.is_some()
        && is_script_read_only(&parsed);
    let mut upstream: Option<PipelineOutput> = None;
    for stmt in &parsed.statements {
        super::check(ctx.cancel)?;
        if !stmt.has_pipe_in {
            upstream = None;
        }
        record_statement(stmt, upstream, tracker, ctx, depth, read_only)?;
        upstream = infer_statement_pipeline_output(stmt, upstream);
    }
    Ok(read_only)
}

fn record_statement(
    stmt: &Statement,
    upstream: Option<PipelineOutput>,
    tracker: &mut DirTracker,
    ctx: &mut InspectCtx<'_>,
    depth: usize,
    read_only: bool,
) -> Result<(), ToolError> {
    if stmt.preceded_by_or && tracker.ever_changed {
        tracker.mark_unknown();
    }
    if statement_taints_path(stmt) {
        tracker.path_tainted = true;
    }
    extract_redirects(&stmt.redirects, tracker, ctx.home, ctx.program)?;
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
        read_only: ReadOnlyVerdict::Explicit(
            read_only && !tracker.path_tainted && tracker.current.is_some(),
        ),
    });
    if wrapper {
        let pairs = flatten_statement_words(&stmt.args);
        let nested_ro = inspect_wrapper_ctx(
            &pairs,
            tracker.current.as_deref(),
            &tracker.possible_dirs,
            &tracker.base,
            ctx,
            depth,
            tracker.path_tainted,
            tracker.has_prior_mutation,
        )?;
        if !nested_ro {
            tracker.record_mutation();
        }
        return Ok(());
    }
    let handled = extract_statement_paths(stmt, head, upstream, tracker, ctx.home, ctx.program)?;
    if !read_only && !handled {
        push_fallback(&mut ctx.fallbacks, stmt.raw.clone(), tracker);
        tracker.record_mutation();
    }
    Ok(())
}

fn statement_taints_path(stmt: &Statement) -> bool {
    let lower = stmt.raw.to_ascii_lowercase();
    lower.contains("$env:path")
        || lower.contains("env:path")
        || lower.contains("setenvironmentvariable")
}

fn infer_statement_pipeline_output(
    stmt: &Statement,
    upstream: Option<PipelineOutput>,
) -> Option<PipelineOutput> {
    if dotnet_read_all_text_path(&stmt.raw).is_some() {
        return Some(PipelineOutput::Text);
    }
    let head_word = stmt.args.first()?.items.first()?;
    let head = head_word.literal.as_deref().unwrap_or(&head_word.raw);
    let lower = head.to_ascii_lowercase();
    let bare = strip_ps_module_prefix(&lower);
    if let Some(spec) = lookup_read_only_spec(bare) {
        let rest = &stmt.args[1..];
        return Some(match spec.output {
            StageOutputRule::Fixed(kind) => kind,
            StageOutputRule::PreserveUpstream => upstream.unwrap_or(PipelineOutput::OtherObject),
            StageOutputRule::PreserveUpstreamIfPiped => {
                if stmt.has_pipe_in {
                    upstream.unwrap_or(PipelineOutput::OtherObject)
                } else {
                    PipelineOutput::Text
                }
            }
            StageOutputRule::SelectObject => {
                let projects = select_object_projects_properties(rest);
                if upstream == Some(PipelineOutput::Text) && !projects {
                    PipelineOutput::Text
                } else if upstream == Some(PipelineOutput::FileObject) && !projects {
                    PipelineOutput::FileObject
                } else {
                    PipelineOutput::OtherObject
                }
            }
            StageOutputRule::TextIfTextUpstream => {
                if upstream == Some(PipelineOutput::Text) {
                    PipelineOutput::Text
                } else {
                    PipelineOutput::OtherObject
                }
            }
        });
    }
    if is_git_basename(&lower) {
        return Some(PipelineOutput::Text);
    }
    None
}

fn select_object_projects_properties(args: &[ArgGroup]) -> bool {
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if flag_matches_any(&name, &["-property", "-excludeproperty", "-expandproperty"]) {
                return true;
            }
            let takes_value = flag_matches_any(
                &name,
                &[
                    "-first",
                    "-last",
                    "-skip",
                    "-skiplast",
                    "-index",
                    "-skipindex",
                ],
            ) || COMMON_VALUE_FLAGS.contains(&name.as_str());
            at += if takes_value && !flag_text.contains(':') && args.get(at + 1).is_some() {
                2
            } else {
                1
            };
        } else {
            return true;
        }
    }
    false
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

fn strip_ps_module_prefix(lower: &str) -> &str {
    for prefix in MODULE_PREFIXES {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest;
        }
    }
    lower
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

enum WrapperWorkingDir {
    Unchanged,
    Known(String),
    Unknown,
}

struct WrapperParse {
    safe_flags: bool,
    payload: Option<String>,
    payload_safe: bool,
    working_dir: WrapperWorkingDir,
}

impl WrapperParse {
    fn unsafe_empty(working_dir: WrapperWorkingDir) -> Self {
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
    working_dir: WrapperWorkingDir,
}

fn parse_wrapper_args(args: &[(&str, Option<&str>)]) -> WrapperParse {
    let mut scan = WrapperScan {
        safe_flags: true,
        working_dir: WrapperWorkingDir::Unchanged,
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
        let dir = std::mem::replace(&mut scan.working_dir, WrapperWorkingDir::Unchanged);
        WrapperStep::Finish(WrapperParse::unsafe_empty(dir))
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
    let working_dir = std::mem::replace(&mut scan.working_dir, WrapperWorkingDir::Unchanged);
    WrapperStep::Finish(WrapperParse {
        safe_flags: scan.safe_flags && canonical,
        payload,
        payload_safe: payload_safe && canonical,
        working_dir,
    })
}

fn step_unsafe_wrapper_flag(scan: &mut WrapperScan, flag: &str, raw: &str) -> WrapperStep {
    scan.safe_flags = false;
    if is_terminal_unsafe_wrapper_flag(flag) || raw == "-" {
        let dir = std::mem::replace(&mut scan.working_dir, WrapperWorkingDir::Unchanged);
        return WrapperStep::Finish(WrapperParse::unsafe_empty(dir));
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

fn is_valid_static_working_dir(dir: &str) -> bool {
    !dir.is_empty()
        && !dir.starts_with('@')
        && !is_unc_path(dir)
        && !is_provider_or_ads_path(dir)
        && !has_wildcard(dir)
}

fn consume_wrapper_dir(
    args: &[(&str, Option<&str>)],
    at: usize,
    inline_val: Option<&str>,
) -> (usize, WrapperWorkingDir) {
    if let Some(val) = inline_val {
        let dir = if is_valid_static_working_dir(val) {
            WrapperWorkingDir::Known(val.to_owned())
        } else {
            WrapperWorkingDir::Unknown
        };
        return (1, dir);
    }
    let Some(&(raw, dec)) = args.get(at + 1) else {
        return (1, WrapperWorkingDir::Unknown);
    };
    let resolved = strip_matching_quotes(raw).or(dec);
    match resolved {
        Some(dir) if is_valid_static_working_dir(dir) => (2, WrapperWorkingDir::Known(dir.into())),
        _ => (2, WrapperWorkingDir::Unknown),
    }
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
                !matches!(
                    c,
                    '$' | '`' | '\\' | '*' | '?' | '[' | ']' | '{' | '}' | '~'
                )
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
    unresolved_dotnet_read: bool,
    no_single_quote_after: Option<usize>,
    no_double_quote_after: Option<usize>,
    no_non_ws_after: Option<usize>,
}

fn is_ps_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn is_ps_double_quote(c: char) -> bool {
    matches!(c, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

fn is_ps_curly_quote(c: char) -> bool {
    matches!(c, '\u{2018}'..='\u{201B}' | '\u{201C}'..='\u{201F}')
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
            unresolved_dotnet_read: false,
            no_single_quote_after: None,
            no_double_quote_after: None,
            no_non_ws_after: None,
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

    fn tokenize(
        mut self,
        cancel: &CancellationToken,
    ) -> Result<(Vec<Token>, bool, bool), ToolError> {
        let mut tokens = Vec::new();
        while let Some(tok) = self.next_token(cancel)? {
            if tokens.len().is_multiple_of(CANCEL_CHECK_STRIDE) {
                super::check(cancel)?;
            }
            tokens.push(tok);
        }
        Ok((tokens, self.unsafe_syntax, self.unresolved_dotnet_read))
    }

    fn next_token(&mut self, cancel: &CancellationToken) -> Result<Option<Token>, ToolError> {
        self.skip_ws_and_comments();
        let start = self.pos;
        if let Some(word) = self.try_scan_dotnet_read_call(cancel)? {
            return Ok(Some(Token {
                kind: TokenKind::Word(word),
                start,
                end: self.pos,
            }));
        }
        let Some(ch) = self.peek() else {
            return Ok(None);
        };
        if let Some(kind) = self.scan_operator(ch) {
            return Ok(Some(Token {
                kind,
                start,
                end: self.pos,
            }));
        }
        let word = self.scan_word();
        Ok(Some(Token {
            kind: TokenKind::Word(word),
            start,
            end: self.pos,
        }))
    }

    fn try_scan_dotnet_read_call(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<PsWord>, ToolError> {
        let Some(prefix_len) = dotnet_read_prefix_len(self.rest()) else {
            return Ok(None);
        };
        let Some(len) = self.scan_dotnet_quoted_call(prefix_len, cancel)? else {
            self.unsafe_syntax = true;
            self.unresolved_dotnet_read = true;
            return Ok(None);
        };
        let raw = self.src[self.pos..self.pos + len].to_owned();
        self.pos += len;
        Ok(Some(PsWord {
            literal: Some(raw.clone()),
            raw,
            quoted: false,
            starts_quoted: false,
            has_unsafe: false,
        }))
    }

    fn scan_dotnet_quoted_call(
        &mut self,
        prefix_len: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<usize>, ToolError> {
        let after_prefix = self.pos + prefix_len;
        let Some(quote_pos) = self.skip_inline_ws(after_prefix, cancel)? else {
            return Ok(None);
        };
        let Some(quote) = self.src[quote_pos..].chars().next() else {
            return Ok(None);
        };
        if !matches!(quote, '\'' | '"') {
            return Ok(None);
        }
        let body_start = quote_pos + 1;
        let Some(close_quote_pos) = self.find_safe_dotnet_quote_end(body_start, quote, cancel)?
        else {
            return Ok(None);
        };
        let Some(close_paren_pos) = self.skip_inline_ws(close_quote_pos + 1, cancel)? else {
            return Ok(None);
        };
        if self.src.as_bytes().get(close_paren_pos) != Some(&b')') {
            return Ok(None);
        }
        let total = close_paren_pos + 1 - self.pos;
        let candidate = &self.src[self.pos..self.pos + total];
        Ok(dotnet_read_all_text_path(candidate).map(|_| total))
    }

    fn skip_inline_ws(
        &mut self,
        start: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<usize>, ToolError> {
        if self.no_non_ws_after.is_some_and(|mark| start >= mark) {
            return Ok(None);
        }
        let bytes = self.src.as_bytes();
        let mut at = start;
        let mut steps = 0usize;
        while let Some(&b) = bytes.get(at) {
            if matches!(b, b' ' | b'\t') {
                at += 1;
                steps += 1;
                if steps.is_multiple_of(CANCEL_CHECK_STRIDE) {
                    super::check(cancel)?;
                }
            } else {
                return Ok(Some(at));
            }
        }
        self.no_non_ws_after = Some(start);
        Ok(None)
    }

    fn find_safe_dotnet_quote_end(
        &mut self,
        start: usize,
        quote: char,
        cancel: &CancellationToken,
    ) -> Result<Option<usize>, ToolError> {
        let memo = if quote == '\'' {
            self.no_single_quote_after
        } else {
            self.no_double_quote_after
        };
        if memo.is_some_and(|mark| start >= mark) {
            return Ok(None);
        }
        let mut steps = 0usize;
        for (rel, ch) in self.src[start..].char_indices() {
            steps += 1;
            if steps.is_multiple_of(CANCEL_CHECK_STRIDE) {
                super::check(cancel)?;
            }
            if ch == quote {
                return Ok(Some(start + rel));
            }
            if matches!(ch, '\r' | '\n')
                || is_ps_curly_quote(ch)
                || (quote == '"' && matches!(ch, '$' | '`'))
            {
                return Ok(None);
            }
        }
        if quote == '\'' {
            self.no_single_quote_after = Some(start);
        } else {
            self.no_double_quote_after = Some(start);
        }
        Ok(None)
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
        if rest.starts_with("&&") {
            self.pos += 2;
            self.unsafe_syntax = true;
            return Some(TokenKind::ConditionalAnd);
        }
        if rest.starts_with("||") {
            self.pos += 2;
            self.unsafe_syntax = true;
            return Some(TokenKind::ConditionalOr);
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
    group_depth: usize,
    after_conditional: bool,
    stmt_preceded_by_or: bool,
    stmt_has_pipe_in: bool,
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
            group_depth: 0,
            after_conditional: false,
            stmt_preceded_by_or: false,
            stmt_has_pipe_in: false,
        }
    }

    fn extend_span(&mut self, start: usize, end: usize) {
        self.span = Some(match self.span {
            Some((s, _)) => (s, end),
            None => (start, end),
        });
    }

    fn flush(&mut self, next_pipe_in: bool) {
        if self.pending_comma {
            self.unsafe_syntax = true;
            self.single_pipeline = false;
            self.pending_comma = false;
        }
        if self.args.is_empty() && self.redirects.is_empty() {
            self.span = None;
            self.stmt_has_pipe_in = next_pipe_in;
            return;
        }
        let raw = self
            .span
            .map(|(s, e)| self.src[s..e].trim().to_owned())
            .unwrap_or_default();
        if let Some(head) = self
            .args
            .first()
            .and_then(|g| g.items.first())
            .and_then(|w| w.literal.as_deref())
            && CONTROL_FLOW_KEYWORDS.contains(&head.to_ascii_lowercase().as_str())
        {
            self.after_conditional = true;
        }
        let in_uncertain_flow = self.group_depth > 0 || self.after_conditional;
        let preceded_by_or = std::mem::take(&mut self.stmt_preceded_by_or);
        let has_pipe_in = std::mem::replace(&mut self.stmt_has_pipe_in, next_pipe_in);
        self.statements.push(Statement {
            raw,
            args: std::mem::take(&mut self.args),
            redirects: std::mem::take(&mut self.redirects),
            in_uncertain_flow,
            preceded_by_or,
            has_pipe_in,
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
    if lit.is_empty() || word.is_splat() {
        return RedirectTarget::Unresolved;
    }
    if lit.eq_ignore_ascii_case("/dev/null") || lit.eq_ignore_ascii_case("nul") {
        return RedirectTarget::SafeSink;
    }
    RedirectTarget::Literal(lit.clone())
}

fn parse_script(source: &str, cancel: &CancellationToken) -> Result<ParsedScript, ToolError> {
    let (tokens, lex_unsafe, unresolved_dotnet_read) = Lexer::new(source).tokenize(cancel)?;
    let mut builder = StatementBuilder::new(source, lex_unsafe);
    let mut at = 0;
    let mut steps = 0usize;
    while let Some(tok) = tokens.get(at) {
        if steps.is_multiple_of(CANCEL_CHECK_STRIDE) {
            super::check(cancel)?;
        }
        steps += 1;
        at += step_statement_token(&mut builder, &tokens, at, tok);
    }
    builder.flush(false);
    Ok(ParsedScript {
        statements: builder.statements,
        single_pipeline: builder.single_pipeline,
        unsafe_syntax: builder.unsafe_syntax,
        unresolved_dotnet_read,
    })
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
            builder.flush(true);
            1
        }
        TokenKind::Redirect(kind) => {
            builder.push_redirect(*kind, tokens.get(at + 1), tok.start, tok.end)
        }
        TokenKind::ConditionalAnd => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush(false);
            builder.after_conditional = true;
            1
        }
        TokenKind::ConditionalOr => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush(false);
            builder.after_conditional = true;
            builder.stmt_preceded_by_or = true;
            1
        }
        TokenKind::OpenGroup => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush(false);
            builder.group_depth += 1;
            1
        }
        TokenKind::CloseGroup => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush(false);
            builder.group_depth = builder.group_depth.saturating_sub(1);
            1
        }
        TokenKind::Separator | TokenKind::CallOp | TokenKind::InputRedirect => {
            builder.single_pipeline = false;
            builder.unsafe_syntax = true;
            builder.flush(false);
            1
        }
    }
}

fn is_script_read_only(parsed: &ParsedScript) -> bool {
    if parsed.statements.is_empty() || parsed.unsafe_syntax || !parsed.single_pipeline {
        return false;
    }
    let mut upstream: Option<PipelineOutput> = None;
    for (idx, stmt) in parsed.statements.iter().enumerate() {
        let Some(output) = stage_read_only_output(stmt, idx == 0, upstream) else {
            return false;
        };
        upstream = Some(output);
    }
    true
}

fn stage_read_only_output(
    stmt: &Statement,
    is_source: bool,
    upstream: Option<PipelineOutput>,
) -> Option<PipelineOutput> {
    if !stmt.redirects.is_empty() {
        return None;
    }
    if is_source && let Some(path) = dotnet_read_all_text_path(&stmt.raw) {
        return validate_path_operand(&path, true).map(|_| PipelineOutput::Text);
    }
    let (head_word, lower, rest) = stage_head_and_args(stmt)?;
    if let Some(spec) = lookup_read_only_spec(&lower) {
        if !is_source && !spec.allow_as_tail {
            return None;
        }
        if !is_source
            && matches!(spec.kind, ReadOnlyKind::SelectString)
            && upstream != Some(PipelineOutput::Text)
        {
            return None;
        }
        let validated = validate_read_only_args(spec, &lower, rest, is_source, upstream)?;
        let out = match spec.output {
            StageOutputRule::Fixed(kind) => kind,
            StageOutputRule::PreserveUpstream => upstream.unwrap_or(PipelineOutput::OtherObject),
            StageOutputRule::PreserveUpstreamIfPiped => {
                if stmt.has_pipe_in {
                    upstream.unwrap_or(PipelineOutput::OtherObject)
                } else {
                    PipelineOutput::Text
                }
            }
            StageOutputRule::SelectObject => {
                if upstream == Some(PipelineOutput::Text) && !validated.projected_properties {
                    PipelineOutput::Text
                } else if upstream == Some(PipelineOutput::FileObject)
                    && !validated.projected_properties
                {
                    PipelineOutput::FileObject
                } else {
                    PipelineOutput::OtherObject
                }
            }
            StageOutputRule::TextIfTextUpstream => {
                if upstream == Some(PipelineOutput::Text) {
                    PipelineOutput::Text
                } else {
                    PipelineOutput::OtherObject
                }
            }
        };
        return Some(out);
    }
    (is_source && is_read_only_native_cli(head_word, &lower, rest)).then_some(PipelineOutput::Text)
}

fn stage_head_and_args(stmt: &Statement) -> Option<(&PsWord, String, &[ArgGroup])> {
    let (head_group, rest) = stmt.args.split_first()?;
    if head_group.items.len() != 1 || head_group.items[0].has_unsafe || head_group.items[0].quoted {
        return None;
    }
    let head_word = &head_group.items[0];
    let head = head_word.literal.as_deref()?;
    Some((head_word, head.to_ascii_lowercase(), rest))
}

fn lookup_read_only_spec(lower: &str) -> Option<&'static ReadOnlySpec> {
    READ_ONLY_SPECS
        .iter()
        .find(|(names, _)| names.contains(&lower))
        .map(|(_, spec)| spec)
}

fn is_read_only_native_cli(head_word: &PsWord, lower: &str, args: &[ArgGroup]) -> bool {
    if head_word.quoted || head_word.has_unsafe || !matches!(lower, "git" | "git.exe") {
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

struct ValidatedReadOnlyArgs {
    projected_properties: bool,
}

fn validate_read_only_args(
    spec: &ReadOnlySpec,
    cmd_lower: &str,
    args: &[ArgGroup],
    is_source: bool,
    upstream: Option<PipelineOutput>,
) -> Option<ValidatedReadOnlyArgs> {
    let mut path_count = 0;
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut has_named_pattern = false;
    let mut projected_properties = false;
    let file_object_upstream = !is_source && upstream == Some(PipelineOutput::FileObject);
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if group
            .items
            .iter()
            .any(|w| w.has_unsafe || w.literal.is_none())
        {
            return None;
        }
        if let Some(flag_text) = group.items[0].normalized_flag() {
            if group.items[0].quoted {
                return None;
            }
            let step = consume_read_only_flag(
                spec,
                args,
                at,
                &flag_text,
                file_object_upstream,
                &mut path_count,
                &mut has_named_pattern,
                &mut projected_properties,
            )?;
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    if matches!(spec.kind, ReadOnlyKind::PropertyFilter) && !positionals.is_empty() {
        projected_properties = true;
    }
    if file_object_upstream && matches!(cmd_lower, "format-list" | "fl") && !projected_properties {
        return None;
    }
    finalize_read_only_positionals(
        spec,
        &positionals,
        &mut path_count,
        has_named_pattern,
        is_source,
        file_object_upstream,
    )?;
    Some(ValidatedReadOnlyArgs {
        projected_properties,
    })
}

#[allow(clippy::too_many_arguments)]
fn consume_read_only_flag(
    spec: &ReadOnlySpec,
    args: &[ArgGroup],
    at: usize,
    flag_text: &str,
    file_object_upstream: bool,
    path_count: &mut usize,
    has_named_pattern: &mut bool,
    projected_properties: &mut bool,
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
        if matches!(
            name.as_str(),
            "-property" | "-excludeproperty" | "-expandproperty"
        ) {
            if file_object_upstream && name == "-excludeproperty" {
                return None;
            }
            *projected_properties = true;
        }
        return consume_read_only_value_flag(spec, args, at, &name, inline, file_object_upstream);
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
    file_object_upstream: bool,
) -> Option<usize> {
    if let Some(val) = inline {
        return validate_value_str(spec, name, val, file_object_upstream).then_some(1);
    }
    if args[at].items.len() != 1 {
        return None;
    }
    let next = args.get(at + 1)?;
    for item in &next.items {
        validate_value_word(spec, name, item, file_object_upstream)?;
    }
    Some(2)
}

fn validate_value_str(
    spec: &ReadOnlySpec,
    name: &str,
    value: &str,
    file_object_upstream: bool,
) -> bool {
    !value.is_empty()
        && !value.starts_with('@')
        && check_property_value(spec, name, value, file_object_upstream)
}

fn validate_value_word(
    spec: &ReadOnlySpec,
    name: &str,
    item: &PsWord,
    file_object_upstream: bool,
) -> Option<()> {
    let lit = item.literal.as_deref()?;
    if item.has_unsafe || item.normalized_flag().is_some() {
        return None;
    }
    validate_value_str(spec, name, lit, file_object_upstream).then_some(())
}

fn is_safe_file_object_property(value: &str) -> bool {
    SAFE_FILE_OBJECT_PROPERTIES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(value))
}

fn check_property_value(
    spec: &ReadOnlySpec,
    flag_name: &str,
    value: &str,
    file_object_upstream: bool,
) -> bool {
    if matches!(spec.kind, ReadOnlyKind::PropertyFilter)
        && matches!(
            flag_name,
            "-name" | "-property" | "-excludeproperty" | "-expandproperty" | "-groupby"
        )
    {
        if file_object_upstream {
            return is_safe_file_object_property(value);
        }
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
    file_object_upstream: bool,
) -> Option<()> {
    match spec.kind {
        ReadOnlyKind::NoArgs => positionals.is_empty().then_some(()),
        ReadOnlyKind::ValueOnly => validate_non_path_positionals(positionals, false, true, false),
        ReadOnlyKind::PropertyFilter => {
            validate_non_path_positionals(positionals, true, true, file_object_upstream)
        }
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
        validate_non_path_positionals(&[pat_group], false, false, false)?;
    }
    finalize_path_positionals(&positionals[skip..], true, is_source, path_count)
}

fn validate_non_path_positionals(
    groups: &[&ArgGroup],
    ident_only: bool,
    reject_provider: bool,
    file_object_properties_only: bool,
) -> Option<()> {
    for group in groups {
        for item in &group.items {
            if !is_valid_non_path_word(
                item,
                ident_only,
                reject_provider,
                file_object_properties_only,
            ) {
                return None;
            }
        }
    }
    Some(())
}

fn is_valid_non_path_word(
    item: &PsWord,
    ident_only: bool,
    reject_provider: bool,
    file_object_properties_only: bool,
) -> bool {
    let Some(lit) = item.literal.as_deref() else {
        return false;
    };
    if lit.starts_with('@') || is_unc_path(lit) {
        return false;
    }
    if reject_provider && is_provider_or_ads_path(lit) {
        return false;
    }
    if file_object_properties_only {
        return is_safe_file_object_property(lit);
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

fn dotnet_read_prefix_len(text: &str) -> Option<usize> {
    if !text.as_bytes().starts_with(b"[") {
        return None;
    }
    const PREFIXES: &[&str] = &["[system.io.file]::readalltext(", "[io.file]::readalltext("];
    for prefix in PREFIXES {
        if text
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return Some(prefix.len());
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
    if rest
        .chars()
        .any(|c| is_ps_curly_quote(c) || matches!(c, '\r' | '\n'))
    {
        return None;
    }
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
    let Some(cut) = value.find(['*', '?', '[', ']']) else {
        return Some(normalize_ps_path(value));
    };
    if content_reader || value[cut..].contains(['/', '\\']) {
        return None;
    }
    Some(normalize_ps_path(&wildcard_parent(value)))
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

fn is_absolute_or_home_ps_path(normalized: &str) -> bool {
    normalized.starts_with('/')
        || normalized == "~"
        || normalized.starts_with("~/")
        || is_windows_drive_path(normalized)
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

#[derive(Clone, Debug)]
enum TargetValue {
    Literal { value: String, literal_path: bool },
    Unresolved,
}

fn extract_redirects(
    redirects: &[RedirectTarget],
    tracker: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for target in redirects {
        match target {
            RedirectTarget::Literal(raw) => {
                emit_write_target(
                    program,
                    &TargetValue::Literal {
                        value: raw.clone(),
                        literal_path: true,
                    },
                    tracker,
                    home,
                )?;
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
    PushLocation,
    PopLocation,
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
            "clear-item",
            "remove-itemproperty",
            "clear-itemproperty",
        ],
        WriteCmdlet::AllWrite,
    ),
    (&["copy-item", "cpi", "copy", "cp"], WriteCmdlet::Copy),
    (&["move-item", "mi", "move", "mv"], WriteCmdlet::Move),
    (
        &[
            "set-content",
            "sc",
            "add-content",
            "ac",
            "set-item",
            "si",
            "set-itemproperty",
            "new-itemproperty",
            "export-csv",
            "export-clixml",
            "set-acl",
        ],
        WriteCmdlet::ContentWrite,
    ),
    (&["out-file"], WriteCmdlet::OutFile),
    (&["tee-object", "tee"], WriteCmdlet::TeeObject),
    (&["new-item", "ni"], WriteCmdlet::NewItem),
    (
        &["rename-item", "rni", "ren", "rename-itemproperty"],
        WriteCmdlet::RenameItem,
    ),
    (
        &["set-location", "sl", "cd", "chdir"],
        WriteCmdlet::SetLocation,
    ),
    (&["push-location", "pushd"], WriteCmdlet::PushLocation),
    (&["pop-location", "popd"], WriteCmdlet::PopLocation),
];

fn lookup_write_cmdlet(bare_lower: &str) -> Option<WriteCmdlet> {
    WRITE_CMDS
        .iter()
        .find(|(names, _)| names.contains(&bare_lower))
        .map(|(_, kind)| *kind)
}

fn is_git_basename(lower: &str) -> bool {
    let base = basename_any(lower);
    matches!(base, "git" | "git.exe")
}

/// Returns `true` when the statement was handled as a PowerShell cmdlet or git invocation
/// and does not need POSIX fallback re-parsing.
fn extract_statement_paths(
    stmt: &Statement,
    head: &str,
    upstream: Option<PipelineOutput>,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<bool, ToolError> {
    if let Some(path) = dotnet_read_all_text_path(&stmt.raw) {
        emit_read_path(program, &path, tracker, home)?;
        return Ok(true);
    }
    if dotnet_read_prefix_len(stmt.raw.trim()).is_some()
        || stmt.raw.to_ascii_lowercase().contains("::readalltext(")
    {
        program.unresolved_read = true;
    }
    let lower = head.to_ascii_lowercase();
    let bare = strip_ps_module_prefix(&lower);
    let args = &stmt.args[1..];
    if let Some(kind) = lookup_write_cmdlet(bare) {
        dispatch_write_cmdlet(kind, stmt, args, tracker, home, program)?;
        return Ok(true);
    }
    if is_git_basename(&lower) {
        extract_git_paths(args, tracker, home, program)?;
        return Ok(true);
    }
    if extract_read_cmdlet_paths(stmt, bare, args, upstream, tracker, home, program)? {
        return Ok(true);
    }
    Ok(KNOWN_PS_CMDLETS.contains(&bare) || is_pascal_case_ps_cmdlet(basename_any(head)))
}

fn dispatch_write_cmdlet(
    kind: WriteCmdlet,
    stmt: &Statement,
    args: &[ArgGroup],
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    match kind {
        WriteCmdlet::AllWrite => extract_all_write_paths(args, tracker, home, program),
        WriteCmdlet::Copy => extract_copy_or_move(args, "read", tracker, home, program),
        WriteCmdlet::Move => extract_copy_or_move(args, "write", tracker, home, program),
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
                "-name",
                "-aclobject",
                "-propertytype",
                "-depth",
                "-usequotes",
                "-inputobject",
            ],
            &[
                "-force",
                "-passthru",
                "-nonewline",
                "-asbytestream",
                "-raw",
                "-notypeinformation",
                "-append",
            ],
            false,
            tracker,
            home,
            program,
        ),
        WriteCmdlet::OutFile => extract_single_target_write(
            args,
            FILE_PATH_FLAGS,
            &["-encoding", "-width", "-inputobject"],
            &["-append", "-force", "-noclobber", "-nonewline"],
            false,
            tracker,
            home,
            program,
        ),
        WriteCmdlet::TeeObject => extract_single_target_write(
            args,
            FILE_PATH_FLAGS,
            &["-variable", "-inputobject"],
            &["-append"],
            true,
            tracker,
            home,
            program,
        ),
        WriteCmdlet::NewItem => extract_new_item(stmt, args, tracker, home, program),
        WriteCmdlet::RenameItem => extract_rename_item(args, tracker, home, program),
        WriteCmdlet::SetLocation => extract_location_change(
            LocationOp::Set,
            stmt.in_uncertain_flow,
            args,
            tracker,
            home,
            program,
        ),
        WriteCmdlet::PushLocation => extract_location_change(
            LocationOp::Push,
            stmt.in_uncertain_flow,
            args,
            tracker,
            home,
            program,
        ),
        WriteCmdlet::PopLocation => {
            extract_pop_location(stmt.in_uncertain_flow, args, tracker);
            Ok(())
        }
    }
}

fn has_splatting_arg(args: &[ArgGroup]) -> bool {
    args.iter()
        .flat_map(|g| g.items.iter())
        .any(PsWord::is_splat)
}

fn flag_name_lower(flag_text: &str) -> String {
    flag_text
        .split_once(':')
        .map_or(flag_text, |(n, _)| n)
        .to_ascii_lowercase()
}

fn is_recurse_flag(flag_name: &str) -> bool {
    flag_name == "-r" || flag_matches(flag_name, "-recurse")
}

fn is_filter_scope_flag(flag_name: &str) -> bool {
    flag_matches_any(flag_name, &["-filter", "-include", "-exclude"])
}

fn extract_all_write_paths(
    args: &[ArgGroup],
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_splatting_arg(args) {
        program.unresolved_write = true;
    }
    let skip_flags = &["-filter", "-include", "-exclude", "-stream", "-name"];
    let switch_flags = &["-force", "-recurse", "-r", "-passthru", "-noclobber"];
    let mut targets = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if is_recurse_flag(&name) || is_filter_scope_flag(&name) {
                program.unresolved_write = true;
            }
            let (step, values, unknown) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                PATH_FLAGS,
                skip_flags,
                switch_flags,
            );
            if unknown {
                program.unresolved_write = true;
            }
            targets.extend(values);
            at += step;
        } else {
            targets.extend(group_to_targets(group, false));
            at += 1;
        }
    }
    if targets.is_empty() {
        program.unresolved_write = true;
    }
    for target in &targets {
        emit_write_target(program, target, tracker, home)?;
    }
    tracker.record_mutation();
    Ok(())
}

fn extract_copy_or_move(
    args: &[ArgGroup],
    source_dir: &'static str,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_splatting_arg(args) {
        program.unresolved_write = true;
    }
    let skip_flags = &[
        "-filter",
        "-include",
        "-exclude",
        "-fromsession",
        "-tosession",
    ];
    let switch_flags = &["-force", "-recurse", "-r", "-passthru", "-container"];
    let mut sources: Vec<TargetValue> = Vec::new();
    let mut dests: Vec<TargetValue> = Vec::new();
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if is_recurse_flag(&name)
                || is_filter_scope_flag(&name)
                || flag_matches_any(&name, &["-fromsession", "-tosession"])
            {
                program.unresolved_write = true;
            }
            let (step, src_vals, unknown_src) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                PATH_FLAGS,
                skip_flags,
                switch_flags,
            );
            if !src_vals.is_empty() {
                sources.extend(src_vals);
                at += step;
                continue;
            }
            let (dstep, dst_vals, unknown_dst) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                DEST_FLAGS,
                skip_flags,
                switch_flags,
            );
            if !dst_vals.is_empty() {
                dests.extend(dst_vals);
                at += dstep;
                continue;
            }
            if unknown_src && unknown_dst {
                program.unresolved_write = true;
            }
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    collect_copy_positionals(&positionals, &mut sources, &mut dests);
    emit_copy_or_move_targets(&sources, &dests, source_dir, tracker, home, program)
}

fn collect_copy_positionals(
    positionals: &[&ArgGroup],
    sources: &mut Vec<TargetValue>,
    dests: &mut Vec<TargetValue>,
) {
    if !dests.is_empty() && sources.is_empty() {
        for group in positionals {
            sources.extend(group_to_targets(group, false));
        }
        return;
    }
    if !sources.is_empty() || positionals.len() <= 1 {
        for group in positionals {
            dests.extend(group_to_targets(group, false));
        }
        return;
    }
    let last = positionals.len() - 1;
    for group in &positionals[..last] {
        sources.extend(group_to_targets(group, false));
    }
    dests.extend(group_to_targets(positionals[last], false));
}

struct CopySourceInfo {
    name: Option<String>,
    maybe_dir: bool,
}

fn emit_copy_or_move_targets(
    sources: &[TargetValue],
    dests: &[TargetValue],
    source_dir: &'static str,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if sources.is_empty() || dests.is_empty() || dests.len() > 1 {
        program.unresolved_write = true;
    }
    let mut source_infos: Vec<CopySourceInfo> = Vec::with_capacity(sources.len());
    for src in sources {
        let info = emit_copy_source(src, source_dir, tracker, home, program)?;
        source_infos.push(info);
    }
    let multi_source = sources.len() > 1;
    let is_move = source_dir == "write";
    for dst in dests {
        emit_copy_dest(
            dst,
            &source_infos,
            multi_source,
            is_move,
            tracker,
            home,
            program,
        )?;
    }
    Ok(())
}

fn emit_copy_source(
    src: &TargetValue,
    source_dir: &'static str,
    tracker: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<CopySourceInfo, ToolError> {
    let TargetValue::Literal {
        value,
        literal_path,
    } = src
    else {
        program.unresolved_write = true;
        return Ok(CopySourceInfo {
            name: None,
            maybe_dir: true,
        });
    };
    if value.is_empty()
        || value.contains(['\n', '\0'])
        || value.starts_with('@')
        || is_unc_path(value)
        || is_provider_or_ads_path(value)
    {
        program.unresolved_write = true;
        return Ok(CopySourceInfo {
            name: None,
            maybe_dir: true,
        });
    }
    if !*literal_path && has_wildcard(value) {
        program.unresolved_write = true;
        emit_read_path(program, &wildcard_parent(value), tracker, home)?;
        return Ok(CopySourceInfo {
            name: None,
            maybe_dir: true,
        });
    }
    if source_dir == "write" {
        emit_write_target(program, src, tracker, home)?;
    } else {
        emit_read_path(program, value, tracker, home)?;
    }
    let normalized = normalize_ps_path(value);
    let Some(base) = tracker.resolve_base(&normalized) else {
        return Ok(CopySourceInfo {
            name: None,
            maybe_dir: true,
        });
    };
    let lexical = Access::new(&normalized, base, home, None, source_dir)?.lexical;
    let known_dir = lexical.is_dir() || tracker.created_dirs.contains(&lexical);
    let maybe_dir = known_dir || !lexical.is_file();
    if source_dir == "write" && known_dir {
        program.unresolved_write = true;
    }
    Ok(CopySourceInfo {
        name: lexical
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned),
        maybe_dir,
    })
}

fn emit_copy_dest(
    dst: &TargetValue,
    sources: &[CopySourceInfo],
    multi_source: bool,
    is_move: bool,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    emit_write_target(program, dst, tracker, home)?;
    let TargetValue::Literal {
        value,
        literal_path,
    } = dst
    else {
        return Ok(());
    };
    if value.is_empty()
        || value.contains(['\n', '\0'])
        || value.starts_with('@')
        || is_unc_path(value)
        || is_provider_or_ads_path(value)
        || (!*literal_path && has_wildcard(value))
    {
        return Ok(());
    }
    let normalized = normalize_ps_path(value);
    let Some(base) = tracker.resolve_base(&normalized) else {
        return Ok(());
    };
    let lexical = Access::new(&normalized, base, home, None, "write")?.lexical;
    let is_dir_dest = multi_source
        || value.ends_with(['/', '\\'])
        || matches!(normalized.as_str(), "." | "..")
        || normalized.ends_with("/.")
        || normalized.ends_with("/..")
        || lexical.is_dir()
        || tracker.created_dirs.contains(&lexical);
    let any_src_maybe_dir = sources.iter().any(|src| src.maybe_dir);
    if is_move {
        tracker.record_mutation();
    }
    if !is_dir_dest {
        if any_src_maybe_dir {
            tracker.record_created_dir(&normalized, home)?;
        }
        return Ok(());
    }
    for src in sources {
        let Some(file_name) = &src.name else {
            program.unresolved_write = true;
            continue;
        };
        let joined = join_ps_dir(&normalized, file_name);
        emit_write_target(
            program,
            &TargetValue::Literal {
                value: joined.clone(),
                literal_path: true,
            },
            tracker,
            home,
        )?;
        if src.maybe_dir {
            tracker.record_created_dir(&joined, home)?;
        }
    }
    Ok(())
}

fn join_ps_dir(dir: &str, name: &str) -> String {
    let trimmed = dir.trim_end_matches('/');
    if trimmed.is_empty() {
        format!("/{name}")
    } else {
        format!("{trimmed}/{name}")
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_single_target_write(
    args: &[ArgGroup],
    target_flags: &[&str],
    skip_flags: &[&str],
    switch_flags: &[&str],
    allow_variable_only: bool,
    tracker: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_splatting_arg(args) {
        program.unresolved_write = true;
    }
    let mut targets: Vec<TargetValue> = Vec::new();
    let mut has_named_target = false;
    let mut has_variable_sink = false;
    let mut first_pos: Option<&ArgGroup> = None;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if is_filter_scope_flag(&name) {
                program.unresolved_write = true;
            }
            if allow_variable_only && flag_matches(&name, "-variable") {
                has_variable_sink = true;
            }
            let (step, values, unknown) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                target_flags,
                skip_flags,
                switch_flags,
            );
            if unknown {
                program.unresolved_write = true;
            }
            if !values.is_empty() {
                has_named_target = true;
                targets.extend(values);
            }
            at += step;
        } else {
            first_pos = first_pos.or(Some(group));
            at += 1;
        }
    }
    if !has_named_target && let Some(group) = first_pos {
        targets.extend(group_to_targets(group, false));
    }
    if targets.is_empty() && !(allow_variable_only && has_variable_sink) {
        program.unresolved_write = true;
    }
    for target in &targets {
        emit_write_target(program, target, tracker, home)?;
    }
    Ok(())
}

fn extract_new_item(
    stmt: &Statement,
    args: &[ArgGroup],
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_splatting_arg(args) {
        program.unresolved_write = true;
    }
    let skip_flags = &["-itemtype", "-type", "-value", "-target"];
    let switch_flags = &["-force"];
    let mut paths: Vec<TargetValue> = Vec::new();
    let mut names: Vec<TargetValue> = Vec::new();
    let mut first_pos: Option<&ArgGroup> = None;
    let mut creates_dir = false;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if flag_matches_any(&name, &["-itemtype", "-type"]) {
                let inline = flag_text.split_once(':').map(|(_, v)| v);
                let val =
                    inline.or_else(|| args.get(at + 1).and_then(|g| g.items[0].literal.as_deref()));
                if val.is_some_and(|v| {
                    v.eq_ignore_ascii_case("directory") || v.eq_ignore_ascii_case("dir")
                }) {
                    creates_dir = true;
                }
            }
            let (step, pvals, unknown_p) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                PATH_FLAGS,
                skip_flags,
                switch_flags,
            );
            if !pvals.is_empty() {
                paths.extend(pvals);
                at += step;
                continue;
            }
            let (nstep, nvals, unknown_n) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                &["-name"],
                skip_flags,
                switch_flags,
            );
            if !nvals.is_empty() {
                names.extend(nvals);
                at += nstep;
                continue;
            }
            if unknown_p && unknown_n {
                program.unresolved_write = true;
            }
            at += step;
        } else {
            if first_pos.is_none() {
                first_pos = Some(group);
            }
            at += 1;
        }
    }
    if paths.is_empty()
        && let Some(group) = first_pos
    {
        paths.extend(group_to_targets(group, false));
    }
    if (paths.is_empty() && names.is_empty()) || (paths.is_empty() && stmt.has_pipe_in) {
        program.unresolved_write = true;
    }
    emit_new_item_targets(&paths, &names, creates_dir, tracker, home, program)
}

fn emit_new_item_targets(
    paths: &[TargetValue],
    names: &[TargetValue],
    creates_dir: bool,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    for root in paths {
        emit_write_target(program, root, tracker, home)?;
        if creates_dir
            && names.is_empty()
            && let TargetValue::Literal { value, .. } = root
        {
            tracker.record_verified_created_dir(&normalize_ps_path(value), home)?;
        }
    }
    for name in names {
        emit_new_item_name(paths, name, creates_dir, tracker, home, program)?;
    }
    Ok(())
}

fn emit_new_item_name(
    roots: &[TargetValue],
    name: &TargetValue,
    creates_dir: bool,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let TargetValue::Literal {
        value: name_val, ..
    } = name
    else {
        program.unresolved_write = true;
        return Ok(());
    };
    if roots.is_empty() {
        emit_write_target(program, name, tracker, home)?;
        if creates_dir {
            tracker.record_verified_created_dir(&normalize_ps_path(name_val), home)?;
        }
        return Ok(());
    }
    for root in roots {
        let TargetValue::Literal {
            value: root_val,
            literal_path,
        } = root
        else {
            program.unresolved_write = true;
            continue;
        };
        if is_unc_path(root_val)
            || is_provider_or_ads_path(root_val)
            || (!*literal_path && has_wildcard(root_val))
        {
            program.unresolved_write = true;
            continue;
        }
        let joined = join_ps_dir(&normalize_ps_path(root_val), &normalize_ps_path(name_val));
        emit_write_target(
            program,
            &TargetValue::Literal {
                value: joined.clone(),
                literal_path: true,
            },
            tracker,
            home,
        )?;
        if creates_dir {
            tracker.record_verified_created_dir(&joined, home)?;
        }
    }
    Ok(())
}

fn extract_rename_item(
    args: &[ArgGroup],
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    if has_splatting_arg(args) {
        program.unresolved_write = true;
    }
    let switch_flags = &["-force", "-passthru"];
    let mut sources: Vec<TargetValue> = Vec::new();
    let mut new_names: Vec<TargetValue> = Vec::new();
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let (step, svals, unknown_s) =
                consume_named_flag_targets(args, at, &flag_text, PATH_FLAGS, &[], switch_flags);
            if !svals.is_empty() {
                sources.extend(svals);
                at += step;
                continue;
            }
            let (nstep, nvals, unknown_n) =
                consume_named_flag_targets(args, at, &flag_text, &["-newname"], &[], switch_flags);
            if !nvals.is_empty() {
                new_names.extend(nvals);
                at += nstep;
                continue;
            }
            if unknown_s && unknown_n {
                program.unresolved_write = true;
            }
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    let mut pos_iter = positionals.into_iter();
    if sources.is_empty()
        && let Some(group) = pos_iter.next()
    {
        sources.extend(group_to_targets(group, false));
    }
    if new_names.is_empty()
        && let Some(group) = pos_iter.next()
    {
        new_names.extend(group_to_targets(group, true));
    }
    if sources.is_empty() || new_names.is_empty() {
        program.unresolved_write = true;
    }
    let source_dir_flags: Vec<bool> = sources
        .iter()
        .map(|src| source_maybe_dir(src, tracker, home))
        .collect::<Result<_, _>>()?;
    tracker.record_mutation();
    for src in &sources {
        emit_write_target(program, src, tracker, home)?;
    }
    for name in &new_names {
        emit_renamed_targets(&sources, &source_dir_flags, name, tracker, home, program)?;
    }
    Ok(())
}

fn source_maybe_dir(
    src: &TargetValue,
    tracker: &DirTracker,
    home: &Path,
) -> Result<bool, ToolError> {
    let TargetValue::Literal { value, .. } = src else {
        return Ok(true);
    };
    let normalized = normalize_ps_path(value);
    let Some(base) = tracker.resolve_base(&normalized) else {
        return Ok(true);
    };
    let lexical = Access::new(&normalized, base, home, None, "write")?.lexical;
    Ok(lexical.is_dir() || tracker.created_dirs.contains(&lexical) || !lexical.is_file())
}

fn emit_renamed_targets(
    sources: &[TargetValue],
    source_dir_flags: &[bool],
    new_name: &TargetValue,
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let TargetValue::Literal { value: name, .. } = new_name else {
        program.unresolved_write = true;
        return Ok(());
    };
    if sources.is_empty() {
        emit_write_target(
            program,
            &TargetValue::Literal {
                value: name.clone(),
                literal_path: true,
            },
            tracker,
            home,
        )?;
        tracker.record_created_dir(&normalize_ps_path(name), home)?;
        return Ok(());
    }
    for (src, &maybe_dir) in sources.iter().zip(source_dir_flags.iter()) {
        let TargetValue::Literal { value: src_val, .. } = src else {
            program.unresolved_write = true;
            tracker.record_created_dir(&normalize_ps_path(name), home)?;
            continue;
        };
        let target_path = if !name.contains(['/', '\\'])
            && let Some((parent, _)) = normalize_ps_path(src_val).rsplit_once('/')
        {
            format!("{parent}/{name}")
        } else {
            normalize_ps_path(name)
        };
        emit_write_target(
            program,
            &TargetValue::Literal {
                value: target_path.clone(),
                literal_path: true,
            },
            tracker,
            home,
        )?;
        if maybe_dir {
            tracker.record_created_dir(&target_path, home)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocationOp {
    Set,
    Push,
}

enum LocationTarget {
    Missing,
    Known(String),
    Unknown,
}

fn extract_location_change(
    op: LocationOp,
    in_uncertain_flow: bool,
    args: &[ArgGroup],
    tracker: &mut DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let (target, named_stack) = parse_location_target(args);
    if in_uncertain_flow || named_stack || has_splatting_arg(args) {
        if let LocationTarget::Known(dir) = target {
            emit_read_path(program, &dir, tracker, home)?;
        }
        tracker.mark_unknown();
        return Ok(());
    }
    match (op, target) {
        (LocationOp::Push, LocationTarget::Missing) => {
            tracker.push_current();
        }
        (LocationOp::Push, LocationTarget::Known(dir)) => {
            tracker.push_location(&dir, home, program)?;
        }
        (LocationOp::Push, LocationTarget::Unknown) => {
            tracker.mark_unknown();
        }
        (LocationOp::Set, LocationTarget::Known(dir)) => {
            tracker.chdir(&dir, home, program, false)?;
        }
        (LocationOp::Set, LocationTarget::Missing | LocationTarget::Unknown) => {
            tracker.mark_unknown();
        }
    }
    Ok(())
}

fn extract_pop_location(in_uncertain_flow: bool, args: &[ArgGroup], tracker: &mut DirTracker) {
    if in_uncertain_flow || has_splatting_arg(args) {
        tracker.mark_unknown();
        return;
    }
    for group in args {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if flag_matches(&name, "-stackname") || !flag_matches_any(&name, &["-passthru"]) {
                tracker.mark_unknown();
                return;
            }
        } else {
            tracker.mark_unknown();
            return;
        }
    }
    tracker.pop();
}

fn parse_location_target(args: &[ArgGroup]) -> (LocationTarget, bool) {
    let mut named_stack = false;
    let mut target: Option<TargetValue> = None;
    let mut extra_unknown = false;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if flag_matches(&name, "-stackname") {
                named_stack = true;
                let has_inline = flag_text.contains(':');
                at += if has_inline || args.get(at + 1).is_none() {
                    1
                } else {
                    2
                };
                continue;
            }
            let (step, vals, unknown) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                PATH_FLAGS,
                &["-stackname"],
                &["-passthru"],
            );
            if unknown || vals.len() > 1 {
                extra_unknown = true;
            }
            if let Some(first) = vals.into_iter().next() {
                target = Some(first);
            }
            at += step;
        } else {
            if group.items.len() != 1 || target.is_some() {
                extra_unknown = true;
            }
            target = target.or_else(|| Some(word_to_target(&group.items[0], false)));
            at += 1;
        }
    }
    if extra_unknown {
        return (LocationTarget::Unknown, named_stack);
    }
    let resolved = match target {
        None => LocationTarget::Missing,
        Some(TargetValue::Unresolved) => LocationTarget::Unknown,
        Some(TargetValue::Literal {
            value,
            literal_path,
        }) => {
            if value.is_empty()
                || matches!(value.as_str(), "-" | "+")
                || value.starts_with('@')
                || is_unc_path(&value)
                || is_provider_or_ads_path(&value)
                || (!literal_path && has_wildcard(&value))
            {
                LocationTarget::Unknown
            } else {
                LocationTarget::Known(value)
            }
        }
    };
    (resolved, named_stack)
}

fn extract_git_paths(
    args: &[ArgGroup],
    tracker: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut git_cwd = DirTracker::from_optional(
        tracker.current.as_deref(),
        &tracker.possible_dirs,
        &tracker.base,
        tracker.path_tainted,
        tracker.has_prior_mutation,
    );
    git_cwd.created_dirs = tracker.created_dirs.clone();
    git_cwd.verified_created_dirs = tracker.verified_created_dirs.clone();
    let mut git_dir: Option<String> = None;
    let mut at = 0;
    let mut sub: Option<String> = None;
    while let Some(group) = args.get(at) {
        let Some(lit) = single_literal_word(group) else {
            at += 1;
            continue;
        };
        if let Some((step, dir)) = git_flag_value(args, at, Some('C'), Some("work-tree")) {
            match dir {
                Some(d) => git_cwd.chdir(d, home, program, true)?,
                None => git_cwd.mark_unknown(),
            }
            at += step;
        } else if let Some((step, dir)) = git_flag_value(args, at, None, Some("git-dir")) {
            if let Some(d) = dir {
                git_dir = Some(d.to_owned());
                emit_read_path(program, d, &git_cwd, home)?;
            }
            at += step;
        } else if matches!(lit, "-c" | "--namespace" | "--config-env") {
            at += 2;
        } else if lit.starts_with('-') {
            at += 1;
        } else {
            sub = Some(lit.to_owned());
            at += 1;
            break;
        }
    }
    let Some(sub) = sub else {
        return Ok(());
    };
    let rest = &args[at..];
    if sub == "config" {
        return extract_git_config_paths(rest, &git_cwd, git_dir.as_deref(), home, program);
    }
    extract_git_subcommand_paths(&sub, rest, &git_cwd, home, program)
}

fn extract_git_config_paths(
    args: &[ArgGroup],
    git_cwd: &DirTracker,
    git_dir: Option<&str>,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut has_local = false;
    let mut explicit_files: Vec<Option<&str>> = Vec::new();
    let mut read_action: Option<bool> = None; // Some(true) = list, Some(false) = get
    let mut unmodeled_scope = false;
    let mut saw_write_or_unknown_flag = false;
    let mut at = 0;
    let mut saw_ddash = false;
    while let Some(group) = args.get(at) {
        let Some(lit) = single_literal_word(group) else {
            unmodeled_scope = true;
            saw_write_or_unknown_flag = true;
            at += 1;
            continue;
        };
        if lit == "--" {
            saw_ddash = true;
            at += 1;
            break;
        }
        if !lit.starts_with('-') || lit == "-" {
            break;
        }
        if matches!(lit, "--list" | "-l") {
            if read_action.is_some() {
                saw_write_or_unknown_flag = true;
            }
            read_action = Some(true);
            at += 1;
        } else if matches!(
            lit,
            "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch"
        ) {
            if read_action.is_some() {
                saw_write_or_unknown_flag = true;
            }
            read_action = Some(false);
            at += 1;
        } else if lit == "--local" {
            has_local = true;
            at += 1;
        } else if let Some((step, path)) = git_flag_value(args, at, Some('f'), Some("file"))
            .or_else(|| git_prefix_flag_value(args, at, "file", 3))
        {
            if path.is_none_or(|p| p.is_empty() || p == "-") {
                unmodeled_scope = true;
            }
            explicit_files.push(path);
            at += step;
        } else if lit.strip_prefix("--").is_some_and(|name| {
            let name = name.split('=').next().unwrap_or(name);
            !name.is_empty()
                && ["global", "system", "worktree", "blob", "includes"]
                    .iter()
                    .any(|flag| flag.starts_with(name))
        }) {
            unmodeled_scope = true;
            at += 1;
        } else if matches!(lit, "--type" | "--default") {
            at += 2;
        } else if matches!(
            lit,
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
        ) || lit.starts_with("--type=")
            || lit.starts_with("--default=")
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
            .any(|g| single_literal_word(g).is_some_and(|v| v.starts_with('-')));
    let is_pure_read = !saw_write_or_unknown_flag
        && !pos_has_flag
        && match read_action {
            Some(true) => pos_count == 0,
            Some(false) => matches!(pos_count, 1..=2),
            None => false,
        };
    for path in explicit_files.iter().flatten() {
        emit_read_path(program, path, git_cwd, home)?;
        if !is_pure_read {
            emit_write_target(
                program,
                &TargetValue::Literal {
                    value: (*path).to_owned(),
                    literal_path: true,
                },
                git_cwd,
                home,
            )?;
        }
    }
    if has_local {
        let norm_git_dir = git_dir.map(normalize_ps_path);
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
            match crate::bash::resolve_git_local_config(dir, norm_git_dir.as_deref(), home) {
                Some(paths) => {
                    for path in paths {
                        let display = path.to_string_lossy();
                        push_access(program, &display, &git_cwd.base, home, "read")?;
                        if !is_pure_read {
                            push_access(program, &display, &git_cwd.base, home, "write")?;
                        }
                    }
                }
                None => unresolved_local = true,
            }
        }
        if unresolved_local {
            program.unresolved_read = true;
            if !is_pure_read {
                program.unresolved_write = true;
            }
        }
    }
    if unmodeled_scope || (!has_local && explicit_files.is_empty()) {
        program.unresolved_read = true;
        if !is_pure_read {
            program.unresolved_write = true;
        }
    }
    Ok(())
}

fn extract_git_subcommand_paths(
    sub: &str,
    args: &[ArgGroup],
    git_cwd: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    let mut at = 0;
    let mut after_ddash = false;
    let mut saw_no_index = false;
    let mut grep_has_pattern = false;
    let mut positionals: Vec<&str> = Vec::new();
    while let Some(group) = args.get(at) {
        let Some(lit) = single_literal_word(group) else {
            at += 1;
            continue;
        };
        if !after_ddash && lit == "--" {
            after_ddash = true;
            at += 1;
            continue;
        }
        if !after_ddash {
            let short_out = matches!(sub, "archive" | "format-patch").then_some('o');
            if let Some((step, path)) =
                git_flag_value(args, at, short_out, Some("output")).or_else(|| {
                    (sub == "format-patch")
                        .then(|| git_flag_value(args, at, None, Some("output-directory")))
                        .flatten()
                })
            {
                emit_git_write_opt(path, git_cwd, home, program)?;
                at += step;
                continue;
            }
            if let Some((step, path)) = git_flag_value(args, at, None, Some("pathspec-from-file")) {
                if let Some(p) = path {
                    emit_read_path(program, p, git_cwd, home)?;
                } else {
                    program.unresolved_read = true;
                }
                at += step;
                continue;
            }
            if let Some(step) = extract_git_subcommand_flag(
                sub,
                args,
                at,
                lit,
                &mut saw_no_index,
                &mut grep_has_pattern,
                git_cwd,
                home,
                program,
            )? {
                at += step;
                continue;
            }
            if lit.starts_with('-') {
                at += 1;
                continue;
            }
        }
        if after_ddash {
            if matches!(
                sub,
                "diff" | "log" | "show" | "shortlog" | "blame" | "status" | "ls-files" | "grep"
            ) {
                emit_read_path(program, lit, git_cwd, home)?;
            }
        } else {
            positionals.push(lit);
        }
        at += 1;
    }
    extract_git_positionals(
        sub,
        &positionals,
        saw_no_index,
        grep_has_pattern,
        git_cwd,
        home,
        program,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_git_subcommand_flag(
    sub: &str,
    args: &[ArgGroup],
    at: usize,
    lit: &str,
    saw_no_index: &mut bool,
    grep_has_pattern: &mut bool,
    git_cwd: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<Option<usize>, ToolError> {
    if sub == "diff" && git_long_prefix_matches(lit, "no-index", 6) {
        *saw_no_index = true;
        return Ok(Some(1));
    }
    if sub == "grep" {
        if let Some((step, _)) = git_flag_value(args, at, Some('e'), Some("regexp")) {
            *grep_has_pattern = true;
            return Ok(Some(step));
        }
        if let Some((step, path)) = git_flag_value(args, at, Some('f'), Some("file")) {
            *grep_has_pattern = true;
            if let Some(p) = path {
                emit_read_path(program, p, git_cwd, home)?;
            } else {
                program.unresolved_read = true;
            }
            return Ok(Some(step));
        }
    }
    let matched = match sub {
        "blame" => git_flag_value(args, at, None, Some("contents"))
            .or_else(|| git_flag_value(args, at, None, Some("ignore-revs-file"))),
        "ls-files" => git_flag_value(args, at, Some('X'), Some("exclude-from"))
            .or_else(|| git_flag_value(args, at, None, Some("exclude-per-directory"))),
        "diff" | "log" | "show" | "shortlog" => git_flag_value(args, at, Some('O'), None),
        _ => None,
    };
    if let Some((step, path)) = matched {
        if let Some(p) = path {
            emit_read_path(program, p, git_cwd, home)?;
        } else {
            program.unresolved_read = true;
        }
        return Ok(Some(step));
    }
    Ok(None)
}

fn extract_git_positionals(
    sub: &str,
    positionals: &[&str],
    saw_no_index: bool,
    grep_has_pattern: bool,
    git_cwd: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    match sub {
        "diff" if saw_no_index => {
            for p in positionals.iter().take(2) {
                emit_read_path(program, p, git_cwd, home)?;
            }
        }
        "grep" => {
            let skip = usize::from(!grep_has_pattern);
            for p in positionals.iter().skip(skip) {
                emit_read_path(program, p, git_cwd, home)?;
            }
        }
        "blame" | "ls-files" | "status" => {
            for p in positionals {
                emit_read_path(program, p, git_cwd, home)?;
            }
        }
        "diff" | "log" | "show" | "shortlog" => {
            for p in positionals {
                if looks_like_git_path_operand(p, git_cwd, home) {
                    emit_read_path(program, p, git_cwd, home)?;
                }
            }
        }
        "worktree" => {
            if positionals.first() == Some(&"add")
                && let Some(path) = positionals.get(1)
            {
                emit_git_write_opt(Some(path), git_cwd, home, program)?;
            }
        }
        "clone" => {
            if let Some(dir) = positionals.get(1) {
                emit_git_write_opt(Some(dir), git_cwd, home, program)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn looks_like_git_path_operand(value: &str, git_cwd: &DirTracker, home: &Path) -> bool {
    if value.contains(['/', '\\']) || value.starts_with(['.', '~']) {
        return true;
    }
    let Some(base) = git_cwd.resolve_base(value) else {
        return false;
    };
    let candidate = base.join(crate::policy::expand_home(value, home));
    candidate.symlink_metadata().is_ok()
}

fn emit_git_write_opt(
    path: Option<&str>,
    git_cwd: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<(), ToolError> {
    match path {
        Some(p) => emit_write_target(
            program,
            &TargetValue::Literal {
                value: p.to_owned(),
                literal_path: true,
            },
            git_cwd,
            home,
        ),
        None => {
            program.unresolved_write = true;
            Ok(())
        }
    }
}

fn single_literal_word(group: &ArgGroup) -> Option<&str> {
    let [word] = group.items.as_slice() else {
        return None;
    };
    (!word.is_splat()).then_some(word.literal.as_deref()?)
}

fn git_long_prefix_matches(token: &str, canonical: &str, min_len: usize) -> bool {
    token
        .strip_prefix("--")
        .is_some_and(|name| name.len() >= min_len && canonical.starts_with(name))
}

fn git_flag_value<'a>(
    args: &'a [ArgGroup],
    at: usize,
    short: Option<char>,
    long: Option<&str>,
) -> Option<(usize, Option<&'a str>)> {
    let token = single_literal_word(args.get(at)?)?;
    if let Some(long_name) = long
        && let Some(rest) = token.strip_prefix("--")
    {
        if rest == long_name {
            return Some((2, args.get(at + 1).and_then(single_literal_word)));
        }
        if let Some(val) = rest
            .strip_prefix(long_name)
            .and_then(|s| s.strip_prefix('='))
        {
            return Some((1, Some(val)));
        }
    }
    if let Some(ch) = short
        && !token.starts_with("--")
        && let Some(rest) = token.strip_prefix('-')
        && let Some(tail) = rest.strip_prefix(ch)
    {
        return if tail.is_empty() {
            Some((2, args.get(at + 1).and_then(single_literal_word)))
        } else {
            Some((1, Some(tail)))
        };
    }
    None
}

fn git_prefix_flag_value<'a>(
    args: &'a [ArgGroup],
    at: usize,
    canonical: &str,
    min_prefix: usize,
) -> Option<(usize, Option<&'a str>)> {
    let token = single_literal_word(args.get(at)?)?;
    let rest = token.strip_prefix("--")?;
    let (name, inline) = match rest.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (rest, None),
    };
    if name.len() < min_prefix || !canonical.starts_with(name) {
        return None;
    }
    match inline {
        Some(v) => Some((1, Some(v))),
        None => Some((2, args.get(at + 1).and_then(single_literal_word))),
    }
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
    stmt: &Statement,
    bare_lower: &str,
    args: &[ArgGroup],
    upstream: Option<PipelineOutput>,
    tracker: &DirTracker,
    home: &Path,
    program: &mut Program,
) -> Result<bool, ToolError> {
    let Some(spec) = lookup_read_only_spec(bare_lower) else {
        return Ok(false);
    };
    if matches!(spec.kind, ReadOnlyKind::PropertyFilter) {
        if stmt.has_pipe_in
            && upstream != Some(PipelineOutput::Text)
            && property_filter_may_read_file_object(bare_lower, spec, args)
        {
            program.unresolved_read = true;
        }
        return Ok(true);
    }
    if !is_path_read_spec(spec) {
        return Ok(true);
    }
    let is_listing = matches!(spec.kind, ReadOnlyKind::ListingReader { .. });
    let is_content = matches!(
        spec.kind,
        ReadOnlyKind::ContentReader | ReadOnlyKind::SelectString
    );
    if is_content && stmt.has_pipe_in && upstream != Some(PipelineOutput::Text) {
        program.unresolved_read = true;
    }
    if has_splatting_arg(args) {
        program.unresolved_read = true;
    }
    let mut has_pattern = false;
    let mut emitted_any = false;
    let mut positionals: Vec<&ArgGroup> = Vec::new();
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            has_pattern |= flag_matches(&name, "-pattern");
            if is_recurse_flag(&name)
                || flag_matches(&name, "-followsymlink")
                || (is_content && is_filter_scope_flag(&name))
            {
                program.unresolved_read = true;
            }
            let (step, vals, _) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                spec.path_flags,
                spec.value_flags,
                spec.switch_flags,
            );
            for target in &vals {
                match target {
                    TargetValue::Literal {
                        value,
                        literal_path,
                    } => {
                        emit_read_operand(
                            program,
                            value,
                            is_listing,
                            *literal_path,
                            tracker,
                            home,
                        )?;
                        emitted_any = true;
                    }
                    TargetValue::Unresolved => {
                        program.unresolved_read = true;
                        emitted_any = true;
                    }
                }
            }
            at += step;
        } else {
            positionals.push(group);
            at += 1;
        }
    }
    let skip = usize::from(matches!(spec.kind, ReadOnlyKind::SelectString) && !has_pattern);
    for group in positionals.into_iter().skip(skip) {
        for item in &group.items {
            if item.is_splat() {
                program.unresolved_read = true;
                emitted_any = true;
                continue;
            }
            if let Some(lit) = item.literal.as_deref() {
                emit_read_operand(program, lit, is_listing, false, tracker, home)?;
                emitted_any = true;
            } else {
                program.unresolved_read = true;
                emitted_any = true;
            }
        }
    }
    if !emitted_any
        && matches!(
            spec.kind,
            ReadOnlyKind::ListingReader {
                require_path: false
            }
        )
    {
        emit_read_path(program, ".", tracker, home)?;
    }
    Ok(true)
}

fn property_filter_may_read_file_object(
    bare_lower: &str,
    spec: &ReadOnlySpec,
    args: &[ArgGroup],
) -> bool {
    if has_splatting_arg(args) {
        return true;
    }
    let mut saw_property = false;
    let mut at = 0;
    while let Some(group) = args.get(at) {
        if let Some(flag_text) = group.items[0].normalized_flag() {
            let name = flag_name_lower(&flag_text);
            if flag_matches(&name, "-excludeproperty") {
                return true;
            }
            if flag_matches_any(&name, &["-property", "-expandproperty", "-groupby"]) {
                saw_property = true;
                let (step, vals, _) = consume_named_flag_targets(
                    args,
                    at,
                    &flag_text,
                    &["-property", "-expandproperty", "-groupby"],
                    spec.value_flags,
                    spec.switch_flags,
                );
                if vals.is_empty()
                    || vals.iter().any(|t| match t {
                        TargetValue::Literal { value, .. } => !is_safe_file_object_property(value),
                        TargetValue::Unresolved => true,
                    })
                {
                    return true;
                }
                at += step;
                continue;
            }
            let (step, _, unknown) = consume_named_flag_targets(
                args,
                at,
                &flag_text,
                &[],
                spec.value_flags,
                spec.switch_flags,
            );
            if unknown {
                return true;
            }
            at += step;
        } else {
            saw_property = true;
            for item in &group.items {
                if item
                    .literal
                    .as_deref()
                    .is_none_or(|lit| !is_safe_file_object_property(lit))
                {
                    return true;
                }
            }
            at += 1;
        }
    }
    matches!(bare_lower, "format-list" | "fl") && !saw_property
}

fn emit_read_operand(
    program: &mut Program,
    raw: &str,
    is_listing: bool,
    literal_path: bool,
    tracker: &DirTracker,
    home: &Path,
) -> Result<(), ToolError> {
    if !literal_path && let Some(cut) = raw.find(['*', '?', '[', ']']) {
        if !is_listing || raw[cut..].contains(['/', '\\']) {
            program.unresolved_read = true;
        }
        return emit_read_path(program, &wildcard_parent(raw), tracker, home);
    }
    emit_read_path(program, raw, tracker, home)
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
    ("-re", "-recurse"),
    ("-st", "-stackname"),
];

enum NamedFlagAction {
    Target { literal_path: bool },
    SkipValue,
    Switch,
    Unknown,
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

fn is_switch_flag_exact(name: &str, switch_flags: &[&str]) -> bool {
    switch_flags.contains(&name) || COMMON_SWITCH_FLAGS.contains(&name)
}

fn is_switch_flag_prefix(name: &str, switch_flags: &[&str]) -> bool {
    flag_matches_any(name, switch_flags) || flag_matches_any(name, COMMON_SWITCH_FLAGS)
}

fn classify_named_flag(
    name: &str,
    target_flags: &[&str],
    skip_flags: &[&str],
    switch_flags: &[&str],
) -> NamedFlagAction {
    let is_literal = || flag_matches_any(name, LITERAL_PATH_FLAGS);
    if target_flags.contains(&name) {
        NamedFlagAction::Target {
            literal_path: is_literal(),
        }
    } else if is_skip_flag_exact(name, skip_flags) {
        NamedFlagAction::SkipValue
    } else if is_switch_flag_exact(name, switch_flags) {
        NamedFlagAction::Switch
    } else if flag_matches_any(name, target_flags) {
        NamedFlagAction::Target {
            literal_path: is_literal(),
        }
    } else if is_skip_flag_prefix(name, skip_flags) {
        NamedFlagAction::SkipValue
    } else if is_switch_flag_prefix(name, switch_flags) {
        NamedFlagAction::Switch
    } else {
        NamedFlagAction::Unknown
    }
}

fn consume_named_flag_targets(
    args: &[ArgGroup],
    at: usize,
    flag_text: &str,
    target_flags: &[&str],
    skip_flags: &[&str],
    switch_flags: &[&str],
) -> (usize, Vec<TargetValue>, bool) {
    let (name, inline) = match flag_text.split_once(':') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (flag_text.to_ascii_lowercase(), None),
    };
    match classify_named_flag(&name, target_flags, skip_flags, switch_flags) {
        NamedFlagAction::Target { literal_path } => {
            let (step, vals) = extract_flag_targets(args, at, inline, literal_path);
            (step, vals, false)
        }
        NamedFlagAction::SkipValue => {
            if inline.is_some_and(|v| !v.is_empty()) {
                (1, Vec::new(), false)
            } else if args.get(at + 1).is_some() {
                (2, Vec::new(), false)
            } else {
                (1, Vec::new(), true)
            }
        }
        NamedFlagAction::Switch => {
            if inline == Some("") && args.get(at + 1).is_some() {
                (2, Vec::new(), false)
            } else {
                (1, Vec::new(), false)
            }
        }
        NamedFlagAction::Unknown => (1, Vec::new(), true),
    }
}

fn extract_flag_targets(
    args: &[ArgGroup],
    at: usize,
    inline: Option<&str>,
    literal_path: bool,
) -> (usize, Vec<TargetValue>) {
    let mut vals = Vec::new();
    if let Some(first) = inline
        && (!first.is_empty() || args[at].items.len() > 1)
    {
        let head = &args[at].items[0];
        if first.is_empty() || head.is_splat() || head.literal.is_none() {
            vals.push(TargetValue::Unresolved);
        } else {
            vals.push(TargetValue::Literal {
                value: first.to_owned(),
                literal_path,
            });
        }
        for item in &args[at].items[1..] {
            vals.push(word_to_target(item, literal_path));
        }
        return (1, vals);
    }
    if let Some(next) = args.get(at + 1) {
        if next.items[0].normalized_flag().is_some() {
            return (1, vec![TargetValue::Unresolved]);
        }
        vals.extend(group_to_targets(next, literal_path));
        return (2, vals);
    }
    (1, vec![TargetValue::Unresolved])
}

fn group_to_targets(group: &ArgGroup, literal_path: bool) -> Vec<TargetValue> {
    group
        .items
        .iter()
        .map(|w| word_to_target(w, literal_path))
        .collect()
}

fn word_to_target(word: &PsWord, literal_path: bool) -> TargetValue {
    if word.is_splat() {
        return TargetValue::Unresolved;
    }
    let Some(lit) = &word.literal else {
        return TargetValue::Unresolved;
    };
    if lit.is_empty() || lit.starts_with('@') {
        return TargetValue::Unresolved;
    }
    TargetValue::Literal {
        value: lit.clone(),
        literal_path,
    }
}

fn emit_write_target(
    program: &mut Program,
    target: &TargetValue,
    tracker: &DirTracker,
    home: &Path,
) -> Result<(), ToolError> {
    let TargetValue::Literal {
        value,
        literal_path,
    } = target
    else {
        program.unresolved_write = true;
        return Ok(());
    };
    if value.is_empty()
        || value.contains(['\n', '\0'])
        || value.starts_with('@')
        || is_unc_path(value)
        || is_provider_or_ads_path(value)
    {
        program.unresolved_write = true;
        return Ok(());
    }
    if !*literal_path && has_wildcard(value) {
        program.unresolved_write = true;
        let parent = normalize_ps_path(&wildcard_parent(value));
        if let Some(base) = tracker.resolve_base(&parent) {
            push_access(program, &parent, base, home, "write")?;
        } else {
            for candidate in &tracker.possible_dirs {
                push_access(program, &parent, candidate, home, "write")?;
            }
        }
        return Ok(());
    }
    let normalized = normalize_ps_path(value);
    let Some(base) = tracker.resolve_base(&normalized) else {
        program.unresolved_write = true;
        for candidate in &tracker.possible_dirs {
            push_access(program, &normalized, candidate, home, "write")?;
        }
        return Ok(());
    };
    push_access(program, &normalized, base, home, "write")
}

fn emit_read_path(
    program: &mut Program,
    raw: &str,
    tracker: &DirTracker,
    home: &Path,
) -> Result<(), ToolError> {
    if raw.is_empty()
        || raw.contains(['\n', '\0'])
        || raw.eq_ignore_ascii_case("nul")
        || raw.eq_ignore_ascii_case("/dev/null")
    {
        return Ok(());
    }
    if raw.starts_with('@') || is_unc_path(raw) || is_provider_or_ads_path(raw) {
        program.unresolved_read = true;
        return Ok(());
    }
    let normalized = normalize_ps_path(raw);
    let Some(base) = tracker.resolve_base(&normalized) else {
        program.unresolved_read = true;
        for candidate in &tracker.possible_dirs {
            push_access(program, &normalized, candidate, home, "read")?;
        }
        return Ok(());
    };
    push_access(program, &normalized, base, home, "read")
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn standalone_powershell_parser_distinguishes_safe_and_unsafe_pipelines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cancel = CancellationToken::new();

        for safe in [
            "Get-Content README.md",
            r#"Get-Content README.md | Select-String "TODO""#,
            "Get-ChildItem src | Measure-Object",
            "Get-ChildItem src | Sort-Object Name | Select-Object -First 5 Name",
            "[System.IO.File]::ReadAllText('README.md')",
            "Get-Location",
            "git status",
        ] {
            let mut program = Program::default();
            let outcome = inspect_standalone(safe, &root, &root, &cancel, &mut program, 0).unwrap();
            assert!(outcome.read_only, "expected read_only for: {safe}");
        }

        for unsafe_cmd in [
            "Get-ChildItem -Recurse",
            "Get-ChildItem -FollowSymlink",
            r#"Get-ChildItem | Select-String "secret""#,
            r#"Get-Item .env | Select-String "secret""#,
            r#"Resolve-Path .env | Select-String "secret""#,
            r#"Get-ChildItem | Sort-Object Name | Select-String "secret""#,
            r#"Get-ChildItem | Select-Object -First 5 | Select-String "secret""#,
            "Get-ChildItem | Get-Content",
            "./git.exe status",
            r"C:\tmp\git.exe status",
            "git config --list --global",
            "git config --list --system",
            "git config --list",
            "git config --get user.name",
            "Get-ChildItem src\\*\\*.rs",
            "Get-ChildItem | Select-Object VersionInfo",
            "Get-ChildItem | Select-Object -First 5 | Select-Object VersionInfo",
            "Get-ChildItem | Select-Object -ExcludeProperty Name",
            "Get-ChildItem | Format-List",
            "[System.IO.File]::ReadAllText('README.md\u{2019} + \u{2018}.env')",
            "[System.IO.File]::ReadAllText(\u{201C}README.md\u{201D})",
        ] {
            let mut program = Program::default();
            let outcome =
                inspect_standalone(unsafe_cmd, &root, &root, &cancel, &mut program, 0).unwrap();
            assert!(
                !outcome.read_only,
                "expected non-read-only for: {unsafe_cmd}"
            );
        }
    }

    #[test]
    fn dotnet_prefix_scan_is_linear_and_honors_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        let many_short_tokens = "a ".repeat(100_000);
        assert!(many_short_tokens.len() < 256 * 1024);
        let many_unclosed_dotnet = "[System.IO.File]::ReadAllText( ".repeat(5_000);
        assert!(many_unclosed_dotnet.len() < 256 * 1024);
        let many_unclosed_quoted = "[System.IO.File]::ReadAllText('x ".repeat(5_000);
        assert!(many_unclosed_quoted.len() < 256 * 1024);
        let single_unclosed_long =
            format!("[System.IO.File]::ReadAllText('{}", "a".repeat(200_000));
        assert!(single_unclosed_long.len() < 256 * 1024);

        let cancel = CancellationToken::new();
        for (label, payload) in [
            ("100k short tokens", many_short_tokens.as_str()),
            ("5k unclosed dotnet", many_unclosed_dotnet.as_str()),
            ("5k unclosed quoted dotnet", many_unclosed_quoted.as_str()),
            ("single 200k unclosed dotnet", single_unclosed_long.as_str()),
        ] {
            let start = std::time::Instant::now();
            let mut program = Program::default();
            let outcome =
                inspect_standalone(payload, &root, &root, &cancel, &mut program, 0).unwrap();
            assert!(!outcome.read_only, "{label}");
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "{label} took {:?}",
                start.elapsed()
            );
        }

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        for payload in [many_short_tokens.as_str(), single_unclosed_long.as_str()] {
            let mut program = Program::default();
            assert!(
                inspect_standalone(payload, &root, &root, &cancelled, &mut program, 0).is_err()
            );
        }
    }

    #[test]
    fn module_qualified_and_unmodeled_writes_emit_access_or_unresolved_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cancel = CancellationToken::new();

        let mut p_mod = Program::default();
        inspect_standalone(
            r"Microsoft.PowerShell.Management\Remove-Item .env",
            &root,
            &root,
            &cancel,
            &mut p_mod,
            0,
        )
        .unwrap();
        assert!(
            p_mod
                .paths
                .iter()
                .any(|a| a.direction == "write" && a.lexical.ends_with(".env"))
        );

        for unresolved_cmd in [
            "Remove-Item $target",
            "Remove-Item a.txt, $target",
            r"Remove-Item \\server\share\file.txt",
            r"Remove-Item FileSystem::.env",
            "Remove-Item @params",
            "Remove-Item *.env",
            "Get-ChildItem | Remove-Item",
            "Copy-Item -Recurse src dst",
            "Push-Location $dyn; Remove-Item file.txt",
            "Pop-Location; Remove-Item file.txt",
        ] {
            let mut program = Program::default();
            inspect_standalone(unresolved_cmd, &root, &root, &cancel, &mut program, 0).unwrap();
            assert!(
                program.unresolved_write,
                "expected unresolved_write for: {unresolved_cmd}"
            );
        }
    }
}
