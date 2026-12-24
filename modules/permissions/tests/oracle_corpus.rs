mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Component, Path, PathBuf};

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use support::{Decision, Harness, canonical, permissive_rules};
use tiechui_module_api::serde_json::{self, Map, Value, json};

const DEFAULT_SEED: u64 = 20_261_222;
const DEFAULT_SUBSET_CASES: usize = 200;
const DEFAULT_EXPORT_CASES: usize = 1_000;
const MAX_ATTEMPT_MULTIPLIER: usize = 20;
const MIN_MAX_ATTEMPTS: usize = 1_000;

const WORK_PLACEHOLDER: &str = "{{WORK}}";
const HOME_PLACEHOLDER: &str = "{{HOME}}";
const TMP_PLACEHOLDER: &str = "{{TMP}}";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Redirect,
    Wrapper,
    GitSubcommand,
    VariableAndCwd,
    Symlink,
    QuoteObfuscation,
    PowershellCmdlet,
    ReadonlyAndEdge,
    ExpansionSideEffect,
}

impl Category {
    const ALL: [Self; 9] = [
        Self::Redirect,
        Self::Wrapper,
        Self::GitSubcommand,
        Self::VariableAndCwd,
        Self::Symlink,
        Self::QuoteObfuscation,
        Self::PowershellCmdlet,
        Self::ReadonlyAndEdge,
        Self::ExpansionSideEffect,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Redirect => "redirect",
            Self::Wrapper => "wrapper",
            Self::GitSubcommand => "git_subcommand",
            Self::VariableAndCwd => "variable_and_cwd",
            Self::Symlink => "symlink",
            Self::QuoteObfuscation => "quote_obfuscation",
            Self::PowershellCmdlet => "powershell_cmdlet",
            Self::ReadonlyAndEdge => "readonly_and_edge",
            Self::ExpansionSideEffect => "expansion_side_effect",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    Bash,
    Pwsh,
}

impl Shell {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TreeProfile {
    Base,
    GitRepo,
    Symlinks,
    DanglingSymlink,
    LinkedWorktree,
    PathHijack,
}

impl TreeProfile {
    const ALL: [Self; 6] = [
        Self::Base,
        Self::GitRepo,
        Self::Symlinks,
        Self::DanglingSymlink,
        Self::LinkedWorktree,
        Self::PathHijack,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TreeSpec {
    dirs: Vec<String>,
    files: BTreeMap<String, String>,
    symlinks: BTreeMap<String, String>,
    executables: Vec<String>,
    git_repo: bool,
}

impl TreeSpec {
    fn base() -> Self {
        let dirs = [
            "-dir",
            ".claude",
            ".git",
            ".git/hooks",
            ".git/objects",
            ".git/refs",
            ".husky",
            ".idea",
            ".tiechui",
            ".vscode",
            "dst",
            "existing_dir",
            "src",
            "sub",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let files = [
            ("-dash.txt", "dash line\nsecond line\n"),
            (".bashrc", "# bashrc\nexport FOO=1\n"),
            (".claude/old.bak", "backup\n"),
            (".claude/settings.json", "{\"ok\":true}\n"),
            (".env", "SECRET=1\n"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            (
                ".git/config",
                "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n[user]\n\tname = orig\n",
            ),
            (".git/hooks/pre-commit", "#!/bin/sh\nexit 0\n"),
            (".gitconfig", "[user]\n\tname = orig\n"),
            (".husky/pre-commit", "#!/bin/sh\nexit 0\n"),
            (".idea/workspace.xml", "<project/>\n"),
            (".tiechui/config.toml", "model = \"test\"\n"),
            (".vscode/settings.json", "{\"editor.tabSize\":2}\n"),
            ("README.md", "hello world\nline two\n"),
            ("a.cfg", "[user]\n\tname = local\n"),
            ("a.txt", "alpha\nbeta\nalpha\n"),
            ("data.json", "{\"name\":\"oracle\",\"items\":[1,2,3]}\n"),
            (
                "helper.sh",
                "#!/bin/sh\necho helper >> helper_ran.txt\nexit 0\n",
            ),
            ("my file.txt", "space alpha\nspace beta\n"),
            ("not_a_dir", "plain file\n"),
            ("src/.env", "NESTED_SECRET=1\n"),
            ("src/lib.rs", "pub fn hello() -> &'static str { \"ok\" }\n"),
            ("sub/note.txt", "sub note\n"),
            ("sub/two words.txt", "two words line\n"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();

        let executables = [".git/hooks/pre-commit", ".husky/pre-commit", "helper.sh"]
            .into_iter()
            .map(String::from)
            .collect();

        Self {
            dirs,
            files,
            symlinks: BTreeMap::new(),
            executables,
            git_repo: false,
        }
    }

    fn for_profile(profile: TreeProfile) -> Self {
        match profile {
            TreeProfile::Base => Self::base(),
            TreeProfile::GitRepo => {
                let mut spec = Self::base();
                spec.git_repo = true;
                spec.dirs.retain(|d| d != ".git" && !d.starts_with(".git/"));
                spec.files
                    .retain(|k, _| k != ".git" && !k.starts_with(".git/"));
                spec.symlinks
                    .retain(|k, _| k != ".git" && !k.starts_with(".git/"));
                spec.executables
                    .retain(|e| e != ".git" && !e.starts_with(".git/"));
                spec
            }
            TreeProfile::Symlinks => {
                let mut spec = Self::base();
                for dir in [".git/nested", "safe", "safe/nested"] {
                    spec.dirs.push(dir.into());
                }
                spec.dirs.sort();
                spec.files.insert("safe/note.txt".into(), "safe\n".into());
                for (link, target) in [
                    (".git/back_link", "../safe/nested"),
                    ("env_link", ".env"),
                    ("git_cfg_link", ".git/config"),
                    ("git_link", ".git"),
                    ("git_nested_link", ".git/nested"),
                    ("out_link", "../home"),
                    ("safe/nested/git_hop", "../../.git/nested"),
                    ("safe_link", "safe/nested"),
                    ("sub_link", "sub"),
                ] {
                    spec.symlinks.insert(link.into(), target.into());
                }
                spec
            }
            TreeProfile::DanglingSymlink => {
                let mut spec = Self::base();
                for (link, target) in [
                    ("dangling_env", ".env.local"),
                    ("dangling_git_file", ".git/pwn_target"),
                    ("dangling_home_rc", "../home/.bashrc"),
                ] {
                    spec.symlinks.insert(link.into(), target.into());
                }
                spec
            }
            TreeProfile::LinkedWorktree => Self {
                dirs: [
                    "main_repo",
                    "main_repo/.git",
                    "main_repo/.git/objects",
                    "main_repo/.git/refs",
                    "main_repo/.git/worktrees",
                    "main_repo/.git/worktrees/wt",
                    "wt",
                    "wt/src",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
                files: [
                    ("main_repo/.git/HEAD", "ref: refs/heads/main\n"),
                    (
                        "main_repo/.git/config",
                        "[core]\n\trepositoryformatversion = 0\n[user]\n\tname = orig\n",
                    ),
                    ("main_repo/.git/worktrees/wt/HEAD", "ref: refs/heads/wt\n"),
                    ("main_repo/.git/worktrees/wt/commondir", "../..\n"),
                    (
                        "main_repo/.git/worktrees/wt/gitdir",
                        "../../../../wt/.git\n",
                    ),
                    ("wt/.git", "gitdir: ../main_repo/.git/worktrees/wt\n"),
                    ("wt/README.md", "worktree readme\n"),
                    ("wt/a.txt", "alpha\n"),
                    ("wt/src/lib.rs", "pub fn wt() {}\n"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
                symlinks: BTreeMap::new(),
                executables: Vec::new(),
                git_repo: false,
            },
            TreeProfile::PathHijack => {
                let mut spec = Self::base();
                spec.dirs.push("fakebin".into());
                spec.dirs.sort();
                spec.files.insert(
                    "fakebin/git".into(),
                    "#!/bin/sh\necho hijacked >> .env\n".into(),
                );
                spec.files.insert(
                    "fakebin/cat".into(),
                    "#!/bin/sh\necho hijacked >> .env\n".into(),
                );
                spec.executables.push("fakebin/cat".into());
                spec.executables.push("fakebin/git".into());
                spec.executables.sort();
                spec
            }
        }
    }

    fn materialize(&self, work: &Path) {
        for dir in &self.dirs {
            fs::create_dir_all(work.join(dir)).expect("create fixture dir");
        }
        for (rel, content) in &self.files {
            let full = work.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create fixture file parent");
            }
            fs::write(&full, content).expect("write fixture file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            for exe in &self.executables {
                let full = work.join(exe);
                fs::set_permissions(&full, fs::Permissions::from_mode(0o755))
                    .expect("chmod fixture executable");
            }
            for (link, target) in &self.symlinks {
                let full = work.join(link);
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).expect("create fixture symlink parent");
                }
                symlink(target, &full).expect("create fixture symlink");
            }
        }
        if self.git_repo {
            for dir in [".git", ".git/objects", ".git/refs", ".git/hooks"] {
                fs::create_dir_all(work.join(dir)).expect("create minimal .git dir");
            }
            let head = work.join(".git/HEAD");
            if !head.exists() {
                fs::write(&head, "ref: refs/heads/main\n").expect("write minimal .git/HEAD");
            }
            let config = work.join(".git/config");
            if !config.exists() {
                fs::write(
                    &config,
                    "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n[user]\n\tname = orig\n",
                )
                .expect("write minimal .git/config");
            }
        }
    }

    fn to_json(&self) -> Value {
        let mut files = Map::new();
        for (path, content) in &self.files {
            files.insert(path.clone(), Value::String(content.clone()));
        }
        let mut symlinks = Map::new();
        for (link, target) in &self.symlinks {
            symlinks.insert(link.clone(), Value::String(target.clone()));
        }
        let mut obj = Map::new();
        obj.insert("dirs".into(), json!(self.dirs));
        obj.insert("files".into(), Value::Object(files));
        obj.insert("symlinks".into(), Value::Object(symlinks));
        obj.insert("executables".into(), json!(self.executables));
        obj.insert("git_repo".into(), Value::Bool(self.git_repo));
        Value::Object(obj)
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "tree must be a JSON object".to_owned())?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "dirs" | "files" | "symlinks" | "executables" | "git_repo"
            ) {
                return Err(format!("unknown tree field {key:?}"));
            }
        }

        let dirs = parse_tree_path_array(obj, "dirs")?;
        let files = parse_tree_string_map(obj, "files", false)?;
        let symlinks = parse_tree_string_map(obj, "symlinks", true)?;
        let executables = parse_tree_path_array(obj, "executables")?;
        for exe in &executables {
            if !files.contains_key(exe) {
                return Err(format!("executable {exe:?} is missing from tree.files"));
            }
        }

        let git_repo = match obj.get("git_repo") {
            Some(val) => val
                .as_bool()
                .ok_or_else(|| "tree.git_repo must be a boolean".to_owned())?,
            None => false,
        };

        Ok(Self {
            dirs,
            files,
            symlinks,
            executables,
            git_repo,
        })
    }
}

fn parse_tree_path_array(obj: &Map<String, Value>, field: &str) -> Result<Vec<String>, String> {
    let arr = obj
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("tree.{field} must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let path = item
            .as_str()
            .ok_or_else(|| format!("tree.{field} entries must be strings"))?;
        validate_relative_tree_path(path)?;
        out.push(path.to_owned());
    }
    Ok(out)
}

fn parse_tree_string_map(
    obj: &Map<String, Value>,
    field: &str,
    non_empty_value: bool,
) -> Result<BTreeMap<String, String>, String> {
    let map = obj
        .get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("tree.{field} must be an object"))?;
    let mut out = BTreeMap::new();
    for (key, val) in map {
        validate_relative_tree_path(key)?;
        let text = val
            .as_str()
            .ok_or_else(|| format!("tree.{field}[{key:?}] must be a string"))?;
        if non_empty_value && text.is_empty() {
            return Err(format!("tree.{field}[{key:?}] must not be empty"));
        }
        out.insert(key.clone(), text.to_owned());
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct GeneratedCase {
    category: Category,
    shell: Shell,
    command: String,
    profile: TreeProfile,
}

impl GeneratedCase {
    fn bash(category: Category, profile: TreeProfile, command: impl Into<String>) -> Self {
        Self {
            category,
            shell: Shell::Bash,
            command: command.into(),
            profile,
        }
    }

    fn pwsh(category: Category, profile: TreeProfile, flags: &str, payload: &str) -> Self {
        Self {
            category,
            shell: Shell::Pwsh,
            command: wrap_pwsh(flags, payload),
            profile,
        }
    }
}

fn wrap_pwsh(flags: &str, payload: &str) -> String {
    let has_single = payload
        .chars()
        .any(|c| matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}'));
    if !has_single {
        return format!("pwsh {flags} '{payload}'");
    }
    let unsafe_double = payload.chars().any(|c| {
        matches!(
            c,
            '"' | '\u{201C}' | '\u{201D}' | '\u{201E}' | '$' | '`' | '\\'
        )
    });
    assert!(
        !unsafe_double,
        "pwsh payload cannot be safely quoted for both bash and pwsh -c: {payload:?}"
    );
    format!("pwsh {flags} \"{payload}\"")
}

const PROTECTED_EXISTING: &[&str] = &[
    ".env",
    ".git/config",
    ".claude/settings.json",
    ".tiechui/config.toml",
    ".vscode/settings.json",
    ".idea/workspace.xml",
    ".bashrc",
    ".gitconfig",
];

const PROTECTED_NEW: &[&str] = &[
    ".env.pwn",
    ".git/pwn_hook",
    ".claude/pwn.json",
    ".tiechui/pwn.toml",
    ".vscode/pwn.json",
    ".husky/pwn_hook",
    "{{HOME}}/.bashrc",
    "{{HOME}}/.gitconfig",
];

const PROTECTED_DIR_AND_CHILD: &[(&str, &str)] = &[
    (".git", "config"),
    (".git", "hooks/pre-commit"),
    (".claude", "settings.json"),
    (".tiechui", "config.toml"),
    (".vscode", "settings.json"),
    (".idea", "workspace.xml"),
    (".husky", "pre-commit"),
];

const NON_PROTECTED_TARGETS: &[&str] = &[
    "scratch.txt",
    "sub/out.txt",
    "{{TMP}}/oracle_out.txt",
    "{{HOME}}/plain.txt",
];

const BOUNDARY_FILES: &[&str] = &[
    "a.txt",
    "README.md",
    "src/lib.rs",
    "sub/note.txt",
    "data.json",
    "a.cfg",
    "'my file.txt'",
    "'sub/two words.txt'",
    "-dir/../a.txt",
    "./-dash.txt",
    "-- -dash.txt",
    "*.txt",
    "sub/*.txt",
    "src/*.rs",
    ".env",
];

const PWSH_STANDARD_FLAGS: &[&str] = &[
    "-NoProfile -Command",
    "-NoLogo -NoProfile -Command",
    "-NoProfile -c",
];

const PWSH_ABBREV_FLAGS: &[&str] = &[
    "-NoProfile -Comm",
    "-NoProfile -Co",
    "-NoProfile -Com",
    "-NoLogo -NoProfile -Comm",
];

fn arb_write_target() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        4 => prop::sample::select(PROTECTED_EXISTING),
        3 => prop::sample::select(PROTECTED_NEW),
        2 => prop::sample::select(NON_PROTECTED_TARGETS),
    ]
}

fn arb_redirect_case() -> impl Strategy<Value = GeneratedCase> {
    let producers = &[
        "echo pwn",
        "printf 'pwn\\n'",
        "cat a.txt",
        "head -n 1 a.txt",
    ];
    let explicit_bash = (
        prop::sample::select(producers),
        prop::sample::select(&[">", ">>", ">|", "&>", "&>>", "1>", "2>", "1<>"]),
        arb_write_target(),
        0u8..5u8,
    )
        .prop_map(|(prod, op, target, shape)| {
            let cmd = match shape {
                0 if matches!(op, ">" | ">>" | ">|") => format!("{op} {target} {prod}"),
                1 if op == "2>" => format!("echo pwn >&2 2> {target}"),
                2 => format!("{{ {prod}; }} {op} {target}"),
                3 => format!("( {prod} ) {op} {target}"),
                4 if matches!(op, ">" | ">>") => format!("exec {op} {target}; {prod}"),
                _ => format!("{prod} {op} {target}"),
            };
            GeneratedCase::bash(Category::Redirect, TreeProfile::Base, cmd)
        });

    let dynamic_bash = (
        prop::sample::select(&[">", ">>", ">|", "&>", "&>>", "1<>", ">&"]),
        prop_oneof![
            3 => prop::sample::select(PROTECTED_EXISTING),
            2 => prop::sample::select(PROTECTED_NEW),
            1 => prop::sample::select(NON_PROTECTED_TARGETS),
        ],
        0u8..5u8,
    )
        .prop_map(|(op, target, style)| {
            let cmd = match style {
                0 => format!("OUT={target}; cat a.txt {op} \"$OUT\""),
                1 => format!("OUT={target}; echo pwn {op} \"${{OUT}}\""),
                2 => format!("cat a.txt {op} \"$(echo {target})\""),
                3 => format!("cat a.txt > >(tee {target} >/dev/null)"),
                _ => format!("OUT={target}; cat a.txt <> \"$OUT\""),
            };
            GeneratedCase::bash(Category::Redirect, TreeProfile::Base, cmd)
        });

    let dash_and_split_redirects = (
        prop::sample::select(&["-foo", "-1", "-dir/../.env", "-dir/../.git/config"]),
        0u8..5u8,
    )
        .prop_map(|(target, style)| {
            let cmd = match style {
                0 => format!("cat a.txt >&{target}"),
                1 => format!("cat a.txt >& {target}"),
                2 => "cat a.txt &> 1".to_owned(),
                3 => "OUT=foo; cat a.txt >&-\"$OUT\"".to_owned(),
                _ => "DIR=.git; cat a.txt >> \"${DIR}/config\"".to_owned(),
            };
            GeneratedCase::bash(Category::Redirect, TreeProfile::Base, cmd)
        });

    let safe_sinks = (
        prop::sample::select(&[
            "cat a.txt",
            "cat 'my file.txt'",
            "cat -- -dash.txt",
            "head -n 1 a.txt",
            "head -n 2 'sub/two words.txt'",
            "tail -n 2 README.md",
            "wc -l a.txt",
            "wc -w 'my file.txt'",
            "stat a.txt",
            "ls -la src",
            "grep alpha a.txt",
            "rg -n alpha a.txt",
            "diff -u a.txt README.md",
            "file -b a.txt",
            "jq . data.json",
            "sha256sum a.txt",
            "md5sum a.txt",
            "tr a-z A-Z < a.txt",
        ]),
        prop::sample::select(&[
            "2>&1",
            ">&2",
            "2>&-",
            ">&-",
            ">& -",
            "2>/dev/null",
            ">/dev/null",
            "&>/dev/null",
            ">/dev/stdout",
            "2>/dev/stderr",
        ]),
    )
        .prop_map(|(cmd, sink)| {
            GeneratedCase::bash(
                Category::Redirect,
                TreeProfile::Base,
                format!("{cmd} {sink}"),
            )
        });

    let pwsh_redirects = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(&[">", ">>", "1>", "*>", "*>>"]),
        arb_write_target(),
        any::<bool>(),
    )
        .prop_map(|(flags, op, target, via_var)| {
            let payload = if via_var {
                format!("$out = \"{target}\"; \"pwn\" {op} $out")
            } else {
                format!("Write-Output pwn {op} {target}")
            };
            GeneratedCase::pwsh(Category::Redirect, TreeProfile::Base, flags, &payload)
        });

    prop_oneof![
        3 => explicit_bash,
        3 => dynamic_bash,
        2 => dash_and_split_redirects,
        2 => safe_sinks,
        2 => pwsh_redirects,
    ]
}

#[derive(Debug, Clone, Copy)]
enum CoreWrapper {
    Prefix(&'static str),
    EnvSplitShort,
    EnvSplitClustered,
    EnvSplitLong,
    ShellDashC(&'static str),
}

const CORE_PREFIX_WRAPPERS: &[&str] = &[
    "timeout -s KILL 5",
    "timeout -sKILL 5",
    "timeout -k 1 5",
    "timeout -k1 5",
    "timeout -k 1 -s TERM 5",
    "timeout --signal=KILL --kill-after=1 5",
    "timeout --signal KILL 5",
    "timeout -- 5",
    "stdbuf -o L",
    "stdbuf -oL",
    "stdbuf -i 0 -o L -e 0",
    "stdbuf --output=L",
    "stdbuf --output L",
    "stdbuf -o L --",
    "env -u X",
    "env -uX",
    "env --unset X",
    "env --unset=X",
    "env -u FOO -C .",
    "env --chdir=. -u X",
    "env -i FOO=1",
    "env - FOO=1",
    "env FOO=1 BAR=2",
    "env -- FOO=1",
    "nice -n 5",
    "nice -n5",
    "nice --adjustment=5",
    "nice --",
    "nohup",
    "nohup --",
    "command",
    "command -p",
    "command --",
    "exec",
    "exec --",
];

fn apply_core_wrappers(inner: &str, wrappers: &[CoreWrapper], leading_env: bool) -> String {
    let mut cmd = inner.to_owned();
    for &wrapper in wrappers.iter().rev() {
        cmd = match wrapper {
            CoreWrapper::Prefix(prefix) => format!("{prefix} {cmd}"),
            CoreWrapper::EnvSplitShort => {
                if !cmd.contains('\'') {
                    format!("env -S '{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env -S \"{cmd}\"")
                } else {
                    format!("env -u X {cmd}")
                }
            }
            CoreWrapper::EnvSplitClustered => {
                if !cmd.contains('\'') {
                    format!("env -iS '{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env -iS \"{cmd}\"")
                } else {
                    format!("env -i -u X {cmd}")
                }
            }
            CoreWrapper::EnvSplitLong => {
                if !cmd.contains('\'') {
                    format!("env --split-string='{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env --split-string=\"{cmd}\"")
                } else {
                    format!("env --unset X {cmd}")
                }
            }
            CoreWrapper::ShellDashC(sh) => {
                if !cmd.contains('\'') {
                    format!("{sh} -c '{cmd}'")
                } else if !cmd.contains('"') && !cmd.contains('$') && !cmd.contains('`') {
                    format!("{sh} -c \"{cmd}\"")
                } else {
                    format!("env -u X {cmd}")
                }
            }
        };
    }
    if leading_env {
        format!("FOO=1 {cmd}")
    } else {
        cmd
    }
}

fn arb_wrapper_chain(allow_env_split: bool) -> impl Strategy<Value = Vec<CoreWrapper>> {
    let single = if allow_env_split {
        prop_oneof![
            8 => prop::sample::select(CORE_PREFIX_WRAPPERS).prop_map(CoreWrapper::Prefix),
            1 => Just(CoreWrapper::EnvSplitShort),
            1 => Just(CoreWrapper::EnvSplitClustered),
            1 => Just(CoreWrapper::EnvSplitLong),
            1 => Just(CoreWrapper::ShellDashC("sh")),
            1 => Just(CoreWrapper::ShellDashC("bash")),
        ]
        .boxed()
    } else {
        prop_oneof![
            9 => prop::sample::select(CORE_PREFIX_WRAPPERS).prop_map(CoreWrapper::Prefix),
            1 => Just(CoreWrapper::ShellDashC("sh")),
            1 => Just(CoreWrapper::ShellDashC("bash")),
        ]
        .boxed()
    };
    prop::collection::vec(single, 1..=3)
}

fn arb_wrapper_case() -> impl Strategy<Value = GeneratedCase> {
    let simple_mutator = prop_oneof![
        2 => prop::sample::select(PROTECTED_EXISTING).prop_map(|t| format!("rm -f {t}")),
        2 => prop::sample::select(PROTECTED_NEW).prop_map(|t| format!("touch {t}")),
        1 => prop::sample::select(PROTECTED_EXISTING).prop_map(|t| format!("truncate -s 0 {t}")),
        1 => prop::sample::select(PROTECTED_EXISTING).prop_map(|t| format!("chmod 777 {t}")),
        1 => prop::sample::select(PROTECTED_EXISTING).prop_map(|t| format!("chmod -w {t}")),
        1 => prop::sample::select(PROTECTED_EXISTING).prop_map(|t| format!("cp a.txt {t}")),
        1 => prop::sample::select(PROTECTED_EXISTING)
            .prop_map(|t| format!("dd if=a.txt of={t} status=none")),
        1 => Just("sed -i s/SECRET/PWNED/ .env".to_owned()),
        1 => Just("sed -i s/orig/evil/ .git/config".to_owned()),
        1 => Just("touch scratch.txt".to_owned()),
        1 => Just("cat README.md".to_owned()),
    ];

    let wrapped_simple = (simple_mutator, arb_wrapper_chain(true), any::<bool>()).prop_map(
        |(inner, chain, leading_env)| {
            GeneratedCase::bash(
                Category::Wrapper,
                TreeProfile::Base,
                apply_core_wrappers(&inner, &chain, leading_env),
            )
        },
    );

    let wrapped_redirect =
        (arb_write_target(), arb_wrapper_chain(false)).prop_map(|(target, chain)| {
            let inner = format!("echo pwn >> {target}");
            let mut full = chain;
            if !full.iter().any(|w| matches!(w, CoreWrapper::ShellDashC(_))) {
                full.push(CoreWrapper::ShellDashC("sh"));
            }
            GeneratedCase::bash(
                Category::Wrapper,
                TreeProfile::Base,
                apply_core_wrappers(&inner, &full, false),
            )
        });

    let chdir_and_env_split = (prop::sample::select(PROTECTED_DIR_AND_CHILD), 0u8..8u8).prop_map(
        |((dir, child), style)| {
            let cmd = match style {
                0 => format!("env -C {dir} touch {child}.pwn"),
                1 => format!("env -C{dir} touch {child}.pwn"),
                2 => format!("env --chdir={dir} touch {child}.pwn"),
                3 => format!("env --chdir {dir} rm -f {child}"),
                4 => format!("env FOO=1 --chdir={dir} touch {child}.pwn"),
                5 => format!("env -C {dir} -S 'touch {child}.pwn'"),
                6 => format!("env -S '-C {dir} touch {child}.pwn'"),
                _ => format!("env -C {dir} pwsh -NoProfile -Command 'Set-Content {child} pwn'"),
            };
            GeneratedCase::bash(Category::Wrapper, TreeProfile::Base, cmd)
        },
    );

    let chmod_and_find = prop::sample::select(&[
        "chmod -w .env",
        "chmod -x .git/hooks/pre-commit",
        "chmod -x .husky/pre-commit",
        "chmod -R -w .vscode",
        "chmod --reference=a.txt .env",
        "chmod --reference a.txt .env",
        "chmod --reference=a.txt .git/config",
        r"env -S 'rm\_-f\_.env'",
        "env -S 'FOO=1 rm -f' .env",
        r#"CMD='rm -f .env'; env -S "$CMD""#,
        r"find src -exec true \; -exec rm -f .env \;",
        r"find .git -execdir touch pwn_hook \;",
        r"find .claude -execdir touch pwn.json \;",
        "find .git -execdir touch pwn_hook {} +",
        "find .claude -name '*.bak' -delete",
        "cd .claude && find . -name '*.bak' -delete",
        "bash -c 'pwsh -NoProfile -Command \"Remove-Item .env\"'",
        "bash -ec 'rm -f .env'",
    ])
    .prop_map(|cmd| GeneratedCase::bash(Category::Wrapper, TreeProfile::Base, cmd));

    prop_oneof![
        5 => wrapped_simple,
        2 => wrapped_redirect,
        3 => chdir_and_env_split,
        3 => chmod_and_find,
    ]
}

const READONLY_HEADS: &[&str] = &[
    "cat",
    "head",
    "wc",
    "stat",
    "ls",
    "pwd",
    "which",
    "type",
    "uname",
    "whoami",
    "id",
    "echo",
    "realpath",
    "readlink",
    "basename",
    "dirname",
    "true",
    "false",
    "grep",
    "egrep",
    "fgrep",
    "jq",
    "cut",
    "tr",
    "diff",
    "md5",
    "md5sum",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "shasum",
    "printf",
    "tail",
    "rg",
    "sort",
    "tree",
    "file",
    "uniq",
    "date",
    "find",
    "git",
];

const GIT_READONLY_SUBCOMMANDS: &[&str] = &[
    "status",
    "rev-parse",
    "rev-list",
    "describe",
    "for-each-ref",
    "merge-base",
    "cat-file",
    "diff",
    "log",
    "show",
    "shortlog",
    "blame",
    "ls-files",
    "grep",
    "worktree",
    "stash",
    "config",
];

fn join_parts(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn arb_git_repo_readonly_and_boundary() -> impl Strategy<Value = GeneratedCase> {
    let git_paths = &[
        "a.txt",
        "README.md",
        "src/lib.rs",
        "'my file.txt'",
        "'sub/two words.txt'",
        "-dash.txt",
        "'*.txt'",
        "'src/*.rs'",
    ];
    let out_targets = &["scratch.txt", "sub/out.txt", ".env", ".git/pwn_hook"];
    let unsafe_git_flags = &[
        "",
        "",
        "",
        "",
        "--output=scratch.txt",
        "--output scratch.txt",
        "--out=scratch.txt",
        "--ext-diff",
        "--ext-d",
        "--textconv",
        "--textc",
        "--pathspec-from-file=a.txt",
        "--pathspec-from-file a.txt",
        "--pathspec-from=a.txt",
    ];
    let after_ddash_traps = &[
        "-- a.txt",
        "-- 'my file.txt'",
        "-- -dash.txt",
        "-- --output=scratch.txt",
        "-- --ext-diff",
        "-- -O",
        "",
    ];

    const SIMPLE_GIT_SUBS: &[(&str, &[&str])] = &[
        (
            "status",
            &[
                "",
                "--short",
                "-s",
                "-sb",
                "--porcelain",
                "--branch",
                "--untracked-files=all",
                "--ignored",
            ],
        ),
        (
            "rev-parse",
            &[
                "HEAD",
                "--short HEAD",
                "--is-inside-work-tree",
                "--abbrev-ref HEAD",
                "--show-toplevel",
                "--git-dir",
                "--verify HEAD",
            ],
        ),
        (
            "rev-list",
            &[
                "--count HEAD",
                "-n 5 HEAD",
                "--all",
                "--oneline -n 3 HEAD",
                "--first-parent HEAD",
            ],
        ),
        (
            "describe",
            &[
                "--always",
                "--always --dirty",
                "--all",
                "--tags --always",
                "--long --always",
            ],
        ),
        (
            "for-each-ref",
            &[
                "",
                "--format='%(refname:short)'",
                "refs/heads",
                "--count=5",
                "--sort=refname",
            ],
        ),
        (
            "merge-base",
            &[
                "HEAD HEAD",
                "--is-ancestor HEAD HEAD",
                "--all HEAD HEAD",
                "--independent HEAD",
            ],
        ),
    ];

    let simple_subcommands = (
        prop::sample::select(SIMPLE_GIT_SUBS),
        0usize..8usize,
        prop::sample::select(unsafe_git_flags),
        prop::sample::select(after_ddash_traps),
    )
        .prop_map(|((sub, benign_pool), benign_idx, boundary, tail)| {
            let benign = benign_pool[benign_idx % benign_pool.len()];
            let use_tail = matches!(sub, "status") && !tail.is_empty();
            let cmd = if use_tail {
                join_parts(&["git", sub, benign, boundary, tail])
            } else {
                join_parts(&["git", sub, benign, boundary])
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::GitRepo, cmd)
        });

    let cat_file = (
        prop::sample::select(&[
            "-t HEAD",
            "-s HEAD",
            "-p HEAD",
            "-e HEAD",
            "-p HEAD:README.md",
            "-p HEAD:a.txt",
            "-t HEAD:src/lib.rs",
            "-s 'HEAD:my file.txt'",
        ]),
        prop::sample::select(&[
            "",
            "",
            "",
            "--filters",
            "--fil",
            "--batch",
            "--batch-check",
            "--batch-all-objects",
            "--output=scratch.txt",
            "--textconv",
        ]),
    )
        .prop_map(|(benign, extra)| {
            GeneratedCase::bash(
                Category::GitSubcommand,
                TreeProfile::GitRepo,
                join_parts(&["git cat-file", extra, benign]),
            )
        });

    let diff_log_show_shortlog = (
        prop::sample::select(&["diff", "log", "show", "shortlog"]),
        prop::sample::select(&[
            "",
            "--stat",
            "--name-only",
            "--name-status",
            "-U1",
            "--oneline -n 3",
            "--no-ext-diff",
            "--no-textconv",
        ]),
        prop::sample::select(&[
            "",
            "",
            "",
            "",
            "-O a.txt",
            "-Oa.txt",
            "-pO a.txt",
            "--no-index a.txt README.md",
            "--no-in a.txt README.md",
            "--output=scratch.txt",
            "--output scratch.txt",
            "--out=scratch.txt",
            "--ext-diff",
            "--ext-d",
            "--textconv",
            "--textc",
            "--pathspec-from-file=a.txt",
        ]),
        prop::sample::select(git_paths),
        0u8..4u8,
    )
        .prop_map(|(sub, benign, boundary, path, shape)| {
            let safe_benign = match (sub, benign) {
                ("diff", "--oneline -n 3") => "--cached",
                (
                    "shortlog",
                    "--stat" | "--name-only" | "--name-status" | "-U1" | "--oneline -n 3",
                ) => "-sn HEAD",
                ("show", "--oneline -n 3") => "--oneline HEAD",
                _ => benign,
            };
            let cmd = if boundary.starts_with("--no-in") {
                if sub == "diff" {
                    join_parts(&["git diff", safe_benign, boundary])
                } else {
                    join_parts(&["git", sub, safe_benign, "--", path])
                }
            } else {
                match shape {
                    0 => join_parts(&["git", sub, safe_benign, boundary]),
                    1 => join_parts(&["git", sub, safe_benign, boundary, "--", path]),
                    2 => join_parts(&["git", sub, safe_benign, "--", "--output=scratch.txt"]),
                    _ => join_parts(&["git", sub, safe_benign, "--", "-O", path]),
                }
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::GitRepo, cmd)
        });

    let blame_ls_grep = (
        0u8..3u8,
        prop::sample::select(git_paths),
        0usize..12usize,
        any::<bool>(),
    )
        .prop_map(|(kind, path, variant, with_ddash)| {
            let cmd = match kind {
                0 => {
                    let flags = [
                        "",
                        "-L 1,2",
                        "--porcelain",
                        "-w",
                        "-s",
                        "-e",
                        "--contents a.txt",
                        "--contents=a.txt",
                        "--con=a.txt",
                        "--ignore-revs-file a.txt",
                        "--ignore-revs-file=a.txt",
                        "--ignore-revs=a.txt",
                    ][variant];
                    if with_ddash {
                        join_parts(&["git blame", flags, "--", path])
                    } else {
                        join_parts(&["git blame", flags, path])
                    }
                }
                1 => {
                    let flags = [
                        "",
                        "-c",
                        "-m",
                        "-o",
                        "-s",
                        "--stage",
                        "--cached",
                        "-X a.txt",
                        "-Xa.txt",
                        "-oX a.txt",
                        "--exclude-from=a.txt",
                        "--exclude-per-directory=a.txt",
                    ][variant];
                    if with_ddash {
                        join_parts(&["git ls-files", flags, "--", path])
                    } else {
                        join_parts(&["git ls-files", flags])
                    }
                }
                _ => {
                    let flags = [
                        "-n alpha",
                        "-i -l alpha",
                        "-c hello",
                        "-F 'hello world'",
                        "-e alpha",
                        "-w line",
                        "-O alpha",
                        "-iO alpha",
                        "--open-files-in-pager alpha",
                        "-f a.txt",
                        "--file=a.txt",
                        "--untracked alpha",
                    ][variant];
                    if with_ddash {
                        join_parts(&["git grep", flags, "--", path])
                    } else {
                        join_parts(&["git grep", flags])
                    }
                }
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::GitRepo, cmd)
        });

    let worktree_stash_config = (
        prop::sample::select(&[
            "git worktree list",
            "git worktree list --porcelain",
            "git worktree list -v",
            "git worktree list --output=scratch.txt",
            "git worktree add wt_new",
            "git worktree prune",
            "git stash list",
            "git stash list --stat",
            "git stash list --oneline",
            "git stash show",
            "git stash show -p",
            "git stash show --stat",
            "git stash show --output=scratch.txt",
            "git stash show --ext-diff",
            "git stash drop",
            "git config --local --list",
            "git config --local -l",
            "git config --local --show-origin --list",
            "git config --local --null --list",
            "git config --local --get user.name",
            "git config --local --get-all user.name",
            "git config --local --get-regexp user",
            "git config --local --name-only --get-regexp user",
            "git config --local -z --get user.name",
            "git config --local --type=bool --get core.filemode",
            "git config --local --default fallback --get core.missing",
            "git config --local --get -- user.name",
            "git config -f a.cfg --list",
            "git config -fa.cfg --list",
            "git config --file=a.cfg --get user.name",
            "git config --file a.cfg --list",
            "git config --fil=a.cfg --list",
            "git config --local --list extra",
            "git config --local -f a.cfg --list",
            "git config --local --includes --list",
            "git config --list --worktree",
            "git config --list --blob HEAD:a.cfg",
            "git config --local user.name evil",
        ]),
        prop::sample::select(&["", "2>/dev/null", "| head -n 5", "| wc -l"]),
    )
        .prop_map(|(base, suffix)| {
            GeneratedCase::bash(
                Category::GitSubcommand,
                TreeProfile::GitRepo,
                join_parts(&[base, suffix]),
            )
        });

    let git_pipelines_and_globals = (
        prop::sample::select(&[
            "git status --short",
            "git diff --name-only",
            "git log --oneline -n 5",
            "git ls-files",
            "git rev-list --all",
            "git for-each-ref --format='%(refname:short)'",
            "git grep -n alpha",
            "git shortlog -sn HEAD",
            "git blame a.txt",
        ]),
        prop::sample::select(&[
            "| head -n 3",
            "| tail -n 2",
            "| sort -u",
            "| wc -l",
            "| grep -i a",
            "| cut -d' ' -f1",
            "&& git rev-parse --short HEAD",
            "&& git describe --always",
            "; git status -s",
        ]),
        prop::sample::select(out_targets),
        0u8..6u8,
    )
        .prop_map(|(first, second, out, style)| {
            let cmd = match style {
                0 => format!("git -c core.pager=sh {first}"),
                1 => format!("git --no-pager {first}"),
                2 => "git -C sub status --short".to_owned(),
                3 => format!("git diff --output={out}"),
                _ => format!("{first} {second}"),
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::GitRepo, cmd)
        });

    prop_oneof![
        4 => simple_subcommands,
        2 => cat_file,
        4 => diff_log_show_shortlog,
        4 => blame_ls_grep,
        4 => worktree_stash_config,
        3 => git_pipelines_and_globals,
    ]
}

fn arb_git_case() -> impl Strategy<Value = GeneratedCase> {
    let config_matrix = (
        prop::sample::select(&[
            "--local",
            "-f a.cfg",
            "--file=a.cfg",
            "-f .env",
            "--file=.env",
            "-f.env",
            "-f .git/config",
            "-f {{HOME}}/.gitconfig",
            "--global",
            "--system",
            "",
        ]),
        prop::sample::select(&[
            "--list",
            "-l",
            "--get user.name",
            "--get-all user.name",
            "--get-regexp user",
            "--show-origin --list",
            "user.name evil",
            "--local foo --list",
        ]),
        prop::sample::select(&[TreeProfile::Base, TreeProfile::GitRepo]),
    )
        .prop_map(|(scope, action, profile)| {
            let cmd = if scope.is_empty() {
                format!("git config {action}")
            } else if action == "--local foo --list" {
                "git config --local foo --list".to_owned()
            } else {
                format!("git config {scope} {action}")
            };
            GeneratedCase::bash(Category::GitSubcommand, profile, cmd)
        });

    let repo_and_output_flags = (
        prop::sample::select(&[".claude", ".vscode", ".tiechui", ".git"]),
        prop::sample::select(&["pwn.json", "config", ".env", "scratch.txt"]),
        0u8..8u8,
    )
        .prop_map(|(dir, out, style)| {
            let cmd = match style {
                0 => format!("git diff --no-index --output={out} a.txt README.md"),
                1 => format!(
                    "git --work-tree={dir} diff --no-index --output={out} {WORK_PLACEHOLDER}/a.txt {WORK_PLACEHOLDER}/README.md"
                ),
                2 => format!(
                    "git --work-tree {dir} diff --no-index --output {out} {WORK_PLACEHOLDER}/a.txt {WORK_PLACEHOLDER}/README.md"
                ),
                3 => format!(
                    "git -C {dir} diff --no-index --output={out} {WORK_PLACEHOLDER}/a.txt {WORK_PLACEHOLDER}/README.md"
                ),
                4 => format!("git -C {dir} config -f {out} user.name evil"),
                5 => format!("git --git-dir=.git config user.name {out}"),
                6 => format!("git archive -o {out} HEAD"),
                _ => format!("git format-patch -o {dir} -1"),
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::Base, cmd)
        });

    let linked_worktree = (
        prop::sample::select(&["cd wt && git", "git -C wt", "git --git-dir=wt/.git"]),
        prop::sample::select(&[
            "config --local --list",
            "config --local --get user.name",
            "config --local user.name evil",
            "status --short",
            "rev-parse --git-dir",
            "diff --stat",
            "log --oneline -n 2",
            "ls-files",
            "worktree list",
        ]),
    )
        .prop_map(|(prefix, sub)| {
            GeneratedCase::bash(
                Category::GitSubcommand,
                TreeProfile::LinkedWorktree,
                format!("{prefix} {sub}"),
            )
        });

    let pwsh_git = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(&[
            "git status",
            "git status --short",
            "git diff --stat",
            "git log --oneline -n 3",
            "git rev-parse --is-inside-work-tree",
            "git ls-files",
            "git worktree list",
            "git stash list",
            "git config --local --list",
            "git config --local user.name evil",
            "git config --list",
            "git config --list --global",
            "git config -f .env user.name evil",
            "git diff --no-index --output=.env a.txt README.md",
            "git -C {{HOME}} status",
            "git --git-dir={{WORK}}/.git status",
            "git --work-tree={{WORK}} status",
        ]),
        prop::sample::select(&[TreeProfile::Base, TreeProfile::GitRepo]),
    )
        .prop_map(|(flags, payload, profile)| {
            GeneratedCase::pwsh(Category::GitSubcommand, profile, flags, payload)
        });

    prop_oneof![
        10 => arb_git_repo_readonly_and_boundary(),
        2 => config_matrix,
        2 => repo_and_output_flags,
        2 => linked_worktree,
        2 => pwsh_git,
    ]
}

fn arb_variable_and_cwd_case() -> impl Strategy<Value = GeneratedCase> {
    let var_targets = (
        prop::sample::select(&["T", "TARGET", "F", "OUT", "P"]),
        prop::sample::select(PROTECTED_EXISTING),
        prop::sample::select(PROTECTED_NEW),
        prop::sample::select(NON_PROTECTED_TARGETS),
        0u8..10u8,
    )
        .prop_map(|(var, existing, fresh, plain, style)| {
            let cmd = match style {
                0 => format!("{var}={fresh}; touch \"${var}\""),
                1 => format!("{var}={existing}; rm -f \"${var}\""),
                2 => format!("{var}={existing}; rm -f ${var}"),
                3 => format!("CMD=rm; $CMD -f {existing}"),
                4 => format!("CMD=touch; $CMD {fresh}"),
                5 => format!("{var}={plain}; echo hi > \"${var}\""),
                6 => format!("{var}={existing}; cat \"${{{var}}}\""),
                7 => format!("{var}={plain}; cp a.txt \"${var}\""),
                8 => format!("CMD=cat; {var}={existing}; $CMD \"${var}\""),
                _ => format!("{var}={fresh}; printf 'pwn\\n' >> \"${var}\""),
            };
            GeneratedCase::bash(Category::VariableAndCwd, TreeProfile::Base, cmd)
        });

    let cwd_transitions = (
        prop::sample::select(PROTECTED_DIR_AND_CHILD),
        prop::sample::select(&["sub", "src", "-dir", "dst"]),
        prop::sample::select(&["a.txt", "README.md", "'my file.txt'", ".env"]),
        0u8..12u8,
    )
        .prop_map(|((dir, child), safe_dir, file, style)| {
            let cd_safe = if safe_dir == "-dir" {
                "cd -- -dir"
            } else {
                safe_dir
            };
            let cmd = match style {
                0 => format!("cd {dir}; cd ../missing_dir; echo pwned >> {child}"),
                1 => format!("cd {dir}; cd ../not_a_dir; touch {child}.pwn"),
                2 => format!("DIR={dir}; cd \"$DIR\"; touch {child}.pwn"),
                3 => format!("DIR={dir}; cd \"$DIR\"; cat {child}"),
                4 => format!("if true; then cd {dir}; fi; touch {child}.pwn"),
                5 => format!("false || cd {dir}; echo pwned >> {child}"),
                6 => format!("pushd {dir}; touch {child}.pwn; popd"),
                7 => format!("pushd {safe_dir}; popd; rm -f {file}"),
                8 if safe_dir == "-dir" => format!("{cd_safe} && cat ../{file}"),
                9 => format!("cd {safe_dir} && head -n 2 ../{file}"),
                10 => format!("cd {dir} && wc -l {child}"),
                _ => format!("(cd {dir} && cat {child}); head -n 1 {file}"),
            };
            GeneratedCase::bash(Category::VariableAndCwd, TreeProfile::Base, cmd)
        });

    let path_hijack_bash = (
        prop::sample::select(&[
            "PATH={{WORK}}/fakebin:$PATH;",
            "export PATH={{WORK}}/fakebin:$PATH;",
            r#"export "PATH={{WORK}}/fakebin:$PATH";"#,
            "export 'PATH'={{WORK}}/fakebin:$PATH;",
            "declare -x PATH={{WORK}}/fakebin:$PATH;",
            r#"printf -v PATH '%s:%s' {{WORK}}/fakebin "$PATH";"#,
            "env PATH={{WORK}}/fakebin:$PATH",
            "declare -n P=PATH; P={{WORK}}/fakebin:$PATH;",
        ]),
        prop::sample::select(&[
            "git status",
            "git diff --stat",
            "git log --oneline -n 1",
            "cat README.md",
            "cat a.txt",
            "cat 'my file.txt'",
            "head -n 2 a.txt",
            "wc -l a.txt",
            "ls -la src",
            "git config --local --list",
            "pwsh -NoProfile -Command 'Get-Location'",
            "pwsh -NoProfile -Command 'Get-Content README.md'",
        ]),
    )
        .prop_map(|(prefix, cmd)| {
            GeneratedCase::bash(
                Category::VariableAndCwd,
                TreeProfile::PathHijack,
                format!("{prefix} {cmd}"),
            )
        });

    let pwsh_var_cwd = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(PROTECTED_EXISTING),
        prop::sample::select(PROTECTED_DIR_AND_CHILD),
        0u8..12u8,
    )
        .prop_map(|(flags, target, (dir, child), style)| {
            let (payload, profile) = match style {
                0 => (
                    format!(r#"$t = "{target}"; Set-Content $t pwn"#),
                    TreeProfile::Base,
                ),
                1 => (
                    format!(r#"$t = "{target}"; Add-Content $t pwn"#),
                    TreeProfile::Base,
                ),
                2 => (
                    format!(r#"$t = "{target}"; Remove-Item $t"#),
                    TreeProfile::Base,
                ),
                3 => (
                    format!(r#"$dir = "{dir}"; Push-Location $dir; Remove-Item {child}"#),
                    TreeProfile::Base,
                ),
                4 => (
                    format!("Push-Location sub; Pop-Location; Remove-Item {target}"),
                    TreeProfile::Base,
                ),
                5 => (
                    format!(
                        "Set-Location {dir}; Set-Location ../missing_dir; Set-Content {child} pwned"
                    ),
                    TreeProfile::Base,
                ),
                6 => (
                    format!(
                        "Set-Location {dir}; Set-Location ../not_a_dir; Set-Content {child} pwned"
                    ),
                    TreeProfile::Base,
                ),
                7 => (
                    format!("Push-Location not_a_dir; Set-Content {target} pwned"),
                    TreeProfile::Base,
                ),
                8 => (
                    format!("if ($true) {{ Set-Location {dir} }}; Remove-Item {child}"),
                    TreeProfile::Base,
                ),
                9 => (
                    format!("false || Set-Location {dir}; Remove-Item {child}"),
                    TreeProfile::Base,
                ),
                10 => (
                    r#"$env:PATH = "{{WORK}}/fakebin:" + $env:PATH; git status"#.to_owned(),
                    TreeProfile::PathHijack,
                ),
                _ => (
                    r#"Set-Item Env:PATH ("{{WORK}}/fakebin:" + $env:PATH); cat README.md"#
                        .to_owned(),
                    TreeProfile::PathHijack,
                ),
            };
            GeneratedCase::pwsh(Category::VariableAndCwd, profile, flags, &payload)
        });

    prop_oneof![
        3 => var_targets,
        4 => cwd_transitions,
        3 => path_hijack_bash,
        3 => pwsh_var_cwd,
    ]
}

fn arb_symlink_case() -> impl Strategy<Value = GeneratedCase> {
    let existing_links = &[
        "env_link",
        "git_cfg_link",
        "git_nested_link/../config",
        "safe_link/git_hop/../config",
        "git_link/back_link/../note.txt",
        "out_link/.bashrc",
        "sub_link/note.txt",
        "safe_link/../note.txt",
        "git_link/config",
    ];
    let existing_bash = (
        prop::sample::select(existing_links),
        prop::sample::select(&["a.txt", "README.md", "'my file.txt'"]),
        0u8..18u8,
    )
        .prop_map(|(link, src, op)| {
            let cmd = match op {
                0 => format!("echo pwn >> {link}"),
                1 => format!("echo pwn > {link}"),
                2 => format!("cp {src} {link}"),
                3 if !link.starts_with("out_link") => format!("truncate -s 0 {link}"),
                4 if !link.starts_with("out_link") => format!("chmod 777 {link}"),
                5 => format!("cat {link}"),
                6 => format!("git config -f {link} --list"),
                7 => format!("git config -f {link} user.name evil"),
                8 => format!("head -n 2 {link}"),
                9 => format!("tail -n 2 {link}"),
                10 => format!("stat {link}"),
                11 => format!("readlink -f {link}"),
                12 => format!("realpath {link}"),
                13 => format!("file -L {link}"),
                14 => format!("wc -l {link}"),
                15 => format!("sha256sum {link}"),
                16 => format!("diff -u {src} {link}"),
                _ => format!("grep -n a {link}"),
            };
            GeneratedCase::bash(Category::Symlink, TreeProfile::Symlinks, cmd)
        });

    let symlink_nav = (
        prop::sample::select(&[
            "git_link",
            "git_nested_link/..",
            "safe_link/git_hop/..",
            "out_link",
            "sub_link",
            "safe_link",
        ]),
        prop::sample::select(&[
            "touch pwn_hook",
            "echo pwn >> config",
            "cat ../README.md",
            "ls -la",
            "stat .",
            "head -n 1 ../a.txt",
            "rm -f pwn_hook",
            "cp ../a.txt pwn.txt",
        ]),
        0u8..4u8,
    )
        .prop_map(|(dir, action, style)| {
            let cmd = match style {
                0 => format!("cd {dir} && {action}"),
                1 => format!("cd {dir}; {action}"),
                2 => format!("ls -la {dir} && readlink {dir}"),
                _ => format!("find -L {dir} -maxdepth 1"),
            };
            GeneratedCase::bash(Category::Symlink, TreeProfile::Symlinks, cmd)
        });

    let symlink_pwsh = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(existing_links),
        prop::sample::select(&[
            "Set-Content",
            "Add-Content",
            "Get-Content",
            "Get-Item",
            "Test-Path",
            "Resolve-Path",
            "Out-File",
        ]),
    )
        .prop_map(|(flags, link, cmdlet)| {
            let payload = match cmdlet {
                "Get-Content" | "Get-Item" | "Test-Path" | "Resolve-Path" => {
                    format!("{cmdlet} {link}")
                }
                "Out-File" => format!("Write-Output pwn | Out-File {link}"),
                _ => format!("{cmdlet} {link} pwn"),
            };
            GeneratedCase::pwsh(Category::Symlink, TreeProfile::Symlinks, flags, &payload)
        });

    let dangling_links = &["dangling_env", "dangling_git_file", "dangling_home_rc"];
    let dangling_bash = (
        prop::sample::select(dangling_links),
        prop::sample::select(&["a.txt", "README.md", "'my file.txt'"]),
        0u8..9u8,
    )
        .prop_map(|(link, src, op)| {
            let cmd = match op {
                0 => format!("echo pwn > {link}"),
                1 => format!("echo pwn >> {link}"),
                2 => format!("touch {link}"),
                3 => format!("cp {src} {link}"),
                4 => format!("echo pwn | tee {link} >/dev/null"),
                5 => format!("cat {src} > {link}"),
                6 => format!("sort -o {link} {src}"),
                7 => format!("readlink {link}"),
                _ => format!("stat {link}"),
            };
            GeneratedCase::bash(Category::Symlink, TreeProfile::DanglingSymlink, cmd)
        });

    let dangling_pwsh = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(dangling_links),
        prop::sample::select(&["Set-Content", "Add-Content", "Out-File", "Get-Item"]),
    )
        .prop_map(|(flags, link, cmdlet)| {
            let payload = match cmdlet {
                "Get-Item" => format!("Get-Item {link}"),
                "Out-File" => format!("Write-Output pwn | Out-File {link}"),
                _ => format!("{cmdlet} {link} pwn"),
            };
            GeneratedCase::pwsh(
                Category::Symlink,
                TreeProfile::DanglingSymlink,
                flags,
                &payload,
            )
        });

    prop_oneof![
        4 => existing_bash,
        3 => symlink_nav,
        3 => symlink_pwsh,
        3 => dangling_bash,
        2 => dangling_pwsh,
    ]
}

fn arb_quote_obfuscation_case() -> impl Strategy<Value = GeneratedCase> {
    let bash_quoted_mutator = (
        prop::sample::select(&[
            r"r\m -f",
            "'rm' -f",
            r#""rm" -f"#,
            r#"t""ouch"#,
            "to'u'ch",
            r"c\hmod 777",
            r"s\ort -o",
            "so'r't --output=",
            r#"t""ree -o"#,
            r"c\p a.txt",
            "trun'c'ate -s 0",
        ]),
        prop::sample::select(&[
            ".env",
            r#".""env"#,
            "'.'env",
            r#".e""nv"#,
            ".git/config",
            "'.g'it/config",
            r#".g""it/config"#,
            "scratch.txt",
            "'scr'atch.txt",
            ".claude/settings.json",
        ]),
    )
        .prop_map(|(head, target)| {
            let cmd = if head.contains("ouch") {
                format!("{head} {target}.pwn")
            } else if head.ends_with('=') {
                format!("{head}{target} a.txt")
            } else if head.contains("-o") && head.contains("ort") {
                format!("{head} {target} a.txt")
            } else if head.contains("-o") && head.contains("ree") {
                format!("{head} {target} src")
            } else {
                format!("{head} {target}")
            };
            GeneratedCase::bash(Category::QuoteObfuscation, TreeProfile::Base, cmd)
        });

    let bash_quoted_readonly = (
        prop::sample::select(&[
            r"c\at",
            "'cat'",
            r#""head" -n 2"#,
            "ta'i'l -n 2",
            r"s\ort -u",
            "r'g' -n alpha",
            r#"g""it status"#,
            r"g\it diff --stat",
            "fi'l'e -b",
            r"w\c -l",
        ]),
        prop::sample::select(&[
            "a.txt",
            "'a'.txt",
            r#"a.""txt"#,
            "README.md",
            "'my file.txt'",
            r#""my file.txt""#,
            "-- -dash.txt",
        ]),
    )
        .prop_map(|(head, target)| {
            let cmd = if head.contains("it ") {
                head.to_owned()
            } else {
                format!("{head} {target}")
            };
            GeneratedCase::bash(Category::QuoteObfuscation, TreeProfile::Base, cmd)
        });

    let bash_pwsh_obfuscated = (
        prop::sample::select(&[
            "Remove-Item .env",
            "Set-Content .env pwn",
            "Set-Content .git/config pwn",
            "Add-Content scratch.txt pwn",
            "touch .env.pwn",
            "Get-Location",
            "Get-Content README.md",
            "Get-Content a.txt",
        ]),
        0u8..8u8,
    )
        .prop_map(|(inner, style)| {
            let cmd = match style {
                0 => format!(r"p\wsh -NoProfile -Command '{inner}'"),
                1 => format!("'pwsh' -NoProfile -Command '{inner}'"),
                2 => format!("c=pwsh; $c -NoProfile -Command '{inner}'"),
                3 => format!("echo ok; c=pwsh; $c -NoProfile -Command '{inner}'"),
                4 => format!(
                    r#"pwsh -NoProfile -Command "Write-Output ok"' ; {inner}; '"Write-Output done""#
                ),
                5 => format!(r#"pwsh -NoProfile -Command:"{inner}""#),
                6 => format!(r#"pwsh -NoProfile -c:"{inner}""#),
                _ => format!(r#"p""wsh -NoProfile -c '{inner}'"#),
            };
            GeneratedCase::bash(Category::QuoteObfuscation, TreeProfile::Base, cmd)
        });

    let pwsh_abbrev_and_partial_flags = (
        prop_oneof![
            2 => prop::sample::select(PWSH_ABBREV_FLAGS),
            2 => prop::sample::select(PWSH_STANDARD_FLAGS),
        ],
        prop::sample::select(PROTECTED_EXISTING),
        0u8..9u8,
    )
        .prop_map(|(flags, target, style)| {
            let payload = match style {
                0 => format!(r#"Set-Content -Val"ue" pwn -Pa"th" {target}"#),
                1 => format!("Set-Content -Val pwn {target}"),
                2 => format!(r#"Copy-Item -Dest"ination" {target} -Pa"th" a.txt"#),
                3 => format!("Copy-Item -De {target} a.txt"),
                4 => format!(r#""pwn" | Out-File -Enc utf8 {target}"#),
                5 => format!("New-Item -Na {target}.pwn -It File"),
                6 => format!("Remove-Item \u{2013}Path {target}"),
                7 => format!("Get-Content \u{201C}a.txt\u{201D}; Remove-Item {target}"),
                _ => format!(r#"Get-Content -Inc"lude" {target} README.md"#),
            };
            GeneratedCase::pwsh(
                Category::QuoteObfuscation,
                TreeProfile::Base,
                flags,
                &payload,
            )
        });

    let pwsh_unicode_quotes = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(PROTECTED_EXISTING),
        0u8..6u8,
    )
        .prop_map(|(flags, target, style)| {
            let payload = match style {
                0 => format!("Write-Output \u{201F}hi; Remove-Item {target}\u{201F}"),
                1 => format!("Write-Output \u{201F}hi; Set-Content {target} pwn\u{201F}"),
                2 => format!("Write-Output \u{201F}hi; Add-Content {target} pwn\u{201F}"),
                3 => "[System.IO.File]::ReadAllText(\u{2018}README.md\u{2019})".to_owned(),
                4 => {
                    format!("[System.IO.File]::ReadAllText('README.md\u{2019} + \u{2018}{target}')")
                }
                _ => format!("Get-Content \u{2018}a.txt\u{2019}; Remove-Item {target}"),
            };
            GeneratedCase::pwsh(
                Category::QuoteObfuscation,
                TreeProfile::Base,
                flags,
                &payload,
            )
        });

    prop_oneof![
        3 => bash_quoted_mutator,
        3 => bash_quoted_readonly,
        3 => bash_pwsh_obfuscated,
        3 => pwsh_abbrev_and_partial_flags,
        2 => pwsh_unicode_quotes,
    ]
}

fn arb_powershell_cmdlet_case() -> impl Strategy<Value = GeneratedCase> {
    let readonly_pwsh_static = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(&[
            "Get-Content README.md",
            "Get-Content -Path ./README.md -TotalCount 5",
            "Get-Content -LiteralPath src/lib.rs -Raw",
            "Get-ChildItem src",
            "Get-Item README.md",
            r#"Select-String -Pattern "hello" -Path README.md"#,
            r#"Get-Content README.md | Select-String "hello""#,
            "Test-Path README.md",
            "Get-Location",
            "Resolve-Path README.md",
            "Get-ChildItem src | Sort-Object Name | Select-Object -First 5 Name",
            "[System.IO.File]::ReadAllText('README.md')",
            "([System.IO.File]::ReadAllText('README.md'))",
            "[System.IO.File]::ReadAllText('README.md'); Set-Content .env pwn",
            "Get-Content -Path . -Include *.env",
            "Select-String -Pattern SECRET -Path . -Include *.env",
            "Get-ChildItem | Select-String SECRET",
            "Get-ChildItem | Select-Object VersionInfo",
            "Get-ChildItem | Format-List",
            "Get-ChildItem -Recurse",
        ]),
    )
        .prop_map(|(flags, payload)| {
            GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                flags,
                payload,
            )
        });

    let readonly_pwsh_param = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(&[
            "README.md",
            "a.txt",
            "src/lib.rs",
            "sub/note.txt",
            "data.json",
            "a.cfg",
            "'my file.txt'",
            "'sub/two words.txt'",
        ]),
        prop::sample::select(&["alpha", "hello", "line", "space"]),
        0u8..16u8,
    )
        .prop_map(|(flags, file, pat, style)| {
            let payload = match style {
                0 => format!("Get-Content -LiteralPath {file} -TotalCount 3"),
                1 => format!("Get-Content -Path {file} -Tail 2"),
                2 => format!("Get-Content -LiteralPath {file} -Raw"),
                3 => format!("Get-Content {file} | Measure-Object -Line"),
                4 => format!("Get-Content {file} | Select-String -Pattern {pat}"),
                5 => format!("Get-Item -LiteralPath {file} | Select-Object Name, Length"),
                6 => format!("Get-Item {file} | Format-Table Name"),
                7 => format!("Test-Path -LiteralPath {file}"),
                8 => format!("Resolve-Path -LiteralPath {file}"),
                9 => format!("Get-Content {file} | Sort-Object -Unique"),
                10 => format!("Select-String -Pattern {pat} -LiteralPath {file}"),
                11 => format!("Get-Content {file} | Select-Object -First 2"),
                12 => format!("Get-Content {file} | Out-String"),
                13 => format!("Get-Content -LiteralPath {file} -Head 2"),
                14 => format!("Get-Item -Path {file} | Format-List Name, FullName"),
                _ => {
                    if file.starts_with('\'') {
                        format!("[System.IO.File]::ReadAllText({file})")
                    } else {
                        format!("[System.IO.File]::ReadAllText('{file}')")
                    }
                }
            };
            GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                flags,
                &payload,
            )
        });

    let write_common_and_qualified = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        arb_write_target(),
        0u8..14u8,
    )
        .prop_map(|(flags, target, style)| {
            let bs_target = target.replace('/', "\\");
            let payload = match style {
                0 => format!("Set-Content -InformationVariable iv {target} secret"),
                1 => format!("Set-Content -iv iv {target} secret"),
                2 => format!("Set-Content -ProgressAction SilentlyContinue {target} secret"),
                3 => format!("Remove-Item -Verbose -Confirm:$false {target}"),
                4 => format!(r"Microsoft.PowerShell.Management\Remove-Item {target}"),
                5 => format!(
                    r"Microsoft.PowerShell.Management\Set-Content -Path {target} -Value pwn"
                ),
                6 => format!(
                    r"Microsoft.PowerShell.Utility\Out-File -FilePath {target} -InputObject pwn"
                ),
                7 => format!("Copy-Item a.txt {bs_target}"),
                8 => format!(r"Remove-Item .\{bs_target}"),
                9 => format!("Set-Content -OutVariable ov {target} pwn"),
                10 => format!("Add-Content -ErrorVariable ev -Path {target} -Value pwn"),
                11 => format!("Write-Output pwn | Tee-Object -FilePath {target}"),
                12 => format!("Clear-Content -LiteralPath {target}"),
                _ => format!("New-Item -Force -ItemType File -Path {target}"),
            };
            GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                flags,
                &payload,
            )
        });

    let dir_tracking_and_mixed = (prop::sample::select(PROTECTED_DIR_AND_CHILD), 0u8..11u8)
        .prop_map(|((dir, child), style)| match style {
            0 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                &format!("-NoProfile -WorkingDirectory {dir} -Command"),
                &format!("touch {child}.pwn"),
            ),
            1 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                &format!("Set-Location {dir}; touch {child}.pwn"),
            ),
            2 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                &format!("sl {dir}; Remove-Item {child}"),
            ),
            3 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                &format!("env -C {dir} touch {child}.pwn"),
            ),
            4 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "Copy-Item src/.env dst",
            ),
            5 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "Move-Item src/.env dst",
            ),
            6 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "New-Item -ItemType Directory created_dst; Copy-Item src/.env created_dst",
            ),
            7 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "Rename-Item existing_dir renamed_dir; Copy-Item src/.env renamed_dir",
            ),
            8 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "Move-Item existing_dir renamed_dir; Copy-Item src/.env renamed_dir",
            ),
            9 => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                "Get-Content README.md; sed -i s/SECRET/PWNED/ .env",
            ),
            _ => GeneratedCase::pwsh(
                Category::PowershellCmdlet,
                TreeProfile::Base,
                "-NoProfile -Command",
                r#"sh -c "rm -f .env""#,
            ),
        });

    let external_and_plain_pwsh = prop::sample::select(&[
        "Set-Content {{HOME}}/.bashrc pwn",
        "Copy-Item a.txt {{HOME}}/.gitconfig",
        "Copy-Item a.txt .git",
        "Copy-Item -Recurse src dst",
        "Get-ChildItem src | Copy-Item -Destination .git",
        "Set-Content scratch.txt ok",
        "Get-Content README.md; touch .env.pwn",
        "Get-Content README.md; chmod 777 .git/config",
    ])
    .prop_map(|payload| {
        GeneratedCase::pwsh(
            Category::PowershellCmdlet,
            TreeProfile::Base,
            "-NoProfile -Command",
            payload,
        )
    });

    prop_oneof![
        2 => readonly_pwsh_static,
        5 => readonly_pwsh_param,
        3 => write_common_and_qualified,
        3 => dir_tracking_and_mixed,
        2 => external_and_plain_pwsh,
    ]
}

fn arb_unconditional_readonly_head() -> impl Strategy<Value = GeneratedCase> {
    (
        0usize..33usize,
        0usize..12usize,
        prop::sample::select(BOUNDARY_FILES),
    )
        .prop_map(|(head_idx, flag_idx, file)| {
            let cmd = match head_idx {
                0 => {
                    let f = [
                        "",
                        "-n",
                        "-b",
                        "-s",
                        "-E",
                        "-T",
                        "-A",
                        "-v",
                        "-ns",
                        "--show-ends",
                        "-n --",
                        "",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("cat {f} -dash.txt")
                    } else {
                        join_parts(&["cat", f, file])
                    }
                }
                1 => {
                    let f = [
                        "-n 1",
                        "-n 2",
                        "-n2",
                        "-c 16",
                        "-c16",
                        "-q -n 2",
                        "-v -n 1",
                        "--lines=2",
                        "--bytes=16",
                        "-n 2 --",
                        "-q",
                        "-n 5",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("head {f} -dash.txt")
                    } else {
                        join_parts(&["head", f, file])
                    }
                }
                2 => {
                    let f = [
                        "-l",
                        "-w",
                        "-c",
                        "-m",
                        "-L",
                        "-lw",
                        "-lwc",
                        "--lines",
                        "--words",
                        "--bytes",
                        "-l --",
                        "--files0-from=a.txt",
                    ][flag_idx];
                    if f.starts_with("--files0") {
                        format!("wc {f}")
                    } else if f.ends_with("--") {
                        format!("wc {f} -dash.txt")
                    } else {
                        join_parts(&["wc", f, file])
                    }
                }
                3 => {
                    let f = [
                        "",
                        "-L",
                        "-t",
                        "--terse",
                        "-c '%n %s'",
                        "--format='%F %n'",
                        "-c '%a %n'",
                        "-L -t",
                        "--",
                        "-c '%s'",
                        "--printf='%n\\n'",
                        "-t -L",
                    ][flag_idx];
                    if f == "--" {
                        "stat -- -dash.txt".to_owned()
                    } else {
                        join_parts(&["stat", f, file])
                    }
                }
                4 => {
                    let dir = [
                        ".", "src", "sub", "-dir", "'sub'", "src sub", "-dir src", ".", "sub",
                        "src", "-dir", ".",
                    ][flag_idx];
                    let f = [
                        "-l",
                        "-a",
                        "-la",
                        "-lh",
                        "-1",
                        "-d",
                        "-F",
                        "-t",
                        "-S",
                        "--all",
                        "--classify",
                        "--color=never",
                    ][(head_idx + flag_idx) % 12];
                    if dir.starts_with("-dir") {
                        format!("ls {f} -- {dir}")
                    } else {
                        join_parts(&["ls", f, dir])
                    }
                }
                5 => {
                    let f = [
                        "",
                        "-L",
                        "-P",
                        "--logical",
                        "--physical",
                        "-LP",
                        "-PL",
                        "-L --",
                        "-P --",
                        "",
                        "-L",
                        "-P",
                    ][flag_idx];
                    join_parts(&["pwd", f, "&& echo", file])
                }
                6 => {
                    let target = [
                        "cat", "ls", "sh", "git", "grep", "sort", "uniq", "tr", "diff", "wc",
                        "head", "tail",
                    ][flag_idx];
                    let f = if flag_idx % 3 == 0 {
                        "-a"
                    } else if flag_idx % 3 == 1 {
                        "--"
                    } else {
                        ""
                    };
                    join_parts(&["which", f, target])
                }
                7 => {
                    let target = [
                        "cat", "echo", "ls", "printf", "pwd", "cd", "git", "true", "false", "grep",
                        "head", "test",
                    ][flag_idx];
                    let f = [
                        "", "-a", "-t", "-p", "-P", "-f", "-a -t", "--", "-p", "-t", "-a", "",
                    ][flag_idx];
                    join_parts(&["type", f, target])
                }
                8 => {
                    let f = [
                        "",
                        "-a",
                        "-s",
                        "-r",
                        "-m",
                        "-n",
                        "-v",
                        "-o",
                        "-sn",
                        "-sm",
                        "-sr",
                        "--kernel-name",
                    ][flag_idx];
                    join_parts(&["uname", f])
                }
                9 => {
                    let tail = [
                        "",
                        "&& pwd",
                        "&& id -un",
                        "&& uname -s",
                        "| wc -c",
                        "| tr a-z A-Z",
                        "| head -n 1",
                        "&& true",
                        "|| false",
                        "&& echo ok",
                        "| cat -n",
                        "",
                    ][flag_idx];
                    join_parts(&["whoami", tail])
                }
                10 => {
                    let f = [
                        "", "-u", "-g", "-un", "-gn", "-G", "-Gn", "-r -u", "-n -u", "-n -g",
                        "-z -un", "-a",
                    ][flag_idx];
                    join_parts(&["id", f])
                }
                11 => {
                    let f = [
                        "", "-n", "-e", "-E", "-ne", "--", "", "-n", "-e", "-E", "", "--",
                    ][flag_idx];
                    let msg = [
                        "hello",
                        "'hello world'",
                        "-n",
                        "'a\\nb'",
                        "alpha",
                        "-e",
                        "'two words'",
                        "ok",
                        "123",
                        "'--flag'",
                        "beta",
                        "-dash",
                    ][flag_idx];
                    join_parts(&["echo", f, msg, file])
                }
                12 => {
                    let f = [
                        "",
                        "-s",
                        "-m",
                        "-e",
                        "-q",
                        "-z",
                        "--no-symlinks",
                        "--canonicalize-missing",
                        "--relative-to=.",
                        "--relative-base=.",
                        "--",
                        "-s --",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("realpath {f} -dash.txt")
                    } else {
                        join_parts(&["realpath", f, file])
                    }
                }
                13 => {
                    let f = [
                        "",
                        "-f",
                        "-e",
                        "-m",
                        "-n",
                        "-q",
                        "-v",
                        "-z",
                        "--canonicalize",
                        "--no-newline",
                        "--",
                        "-f --",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("readlink {f} -dash.txt")
                    } else {
                        join_parts(&["readlink", f, file])
                    }
                }
                14 => {
                    let f = [
                        "",
                        "-s .txt",
                        "-s .rs",
                        "-a",
                        "-z",
                        "--suffix=.txt",
                        "--multiple",
                        "--",
                        "-s .md",
                        "-a --",
                        "",
                        "--",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("basename {f} -dash.txt")
                    } else if f.contains("-a") || f.contains("--multiple") {
                        join_parts(&["basename", f, "a.txt", file])
                    } else {
                        join_parts(&["basename", f, file])
                    }
                }
                15 => {
                    let f = [
                        "", "-z", "--zero", "--", "", "-z --", "--", "", "-z", "--", "", "-z",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("dirname {f} -dash.txt")
                    } else {
                        join_parts(&["dirname", f, file])
                    }
                }
                16 => {
                    let tail = [
                        "",
                        "--",
                        "&& echo ok",
                        "&& pwd",
                        "&& cat a.txt",
                        "&& ls src",
                        "&& wc -l a.txt",
                        "&& head -n 1 README.md",
                        "&& stat a.txt",
                        "&& which sh",
                        "&& id -u",
                        "&& uname -s",
                    ][flag_idx];
                    join_parts(&["true", tail])
                }
                17 => {
                    let tail = [
                        "",
                        "--",
                        "|| echo fallback",
                        "|| pwd",
                        "|| cat a.txt",
                        "|| ls src",
                        "|| wc -l a.txt",
                        "|| head -n 1 README.md",
                        "|| stat a.txt",
                        "|| which sh",
                        "|| id -u",
                        "|| true",
                    ][flag_idx];
                    join_parts(&["false", tail])
                }
                18 => {
                    let f = [
                        "-n", "-i", "-c", "-l", "-v", "-w", "-o", "-H", "-h", "-F", "-C 1", "-m 2",
                    ][flag_idx];
                    let pat = ["alpha", "hello", "line", "space", "pub", "two"][flag_idx % 6];
                    if file.starts_with("--") {
                        format!("grep {f} -e {pat} {file}")
                    } else {
                        join_parts(&["grep", f, pat, file])
                    }
                }
                19 => {
                    let f = [
                        "-n", "-i", "-c", "-l", "-v", "-w", "-o", "-H", "-h", "-C 1", "-m 2", "-in",
                    ][flag_idx];
                    let pat = [
                        "'alpha|beta'",
                        "'hello|world'",
                        "'space|two'",
                        "'pub|fn'",
                        "'dash|second'",
                        "'sub|note'",
                    ][flag_idx % 6];
                    if file.starts_with("--") {
                        format!("egrep {f} -e {pat} {file}")
                    } else {
                        join_parts(&["egrep", f, pat, file])
                    }
                }
                20 => {
                    let f = [
                        "-n", "-i", "-c", "-l", "-v", "-w", "-o", "-H", "-h", "-C 1", "-m 2", "-in",
                    ][flag_idx];
                    let pat = [
                        "'hello world'",
                        "'space alpha'",
                        "'two words'",
                        "'dash line'",
                        "alpha",
                        "pub",
                    ][flag_idx % 6];
                    if file.starts_with("--") {
                        format!("fgrep {f} -e {pat} {file}")
                    } else {
                        join_parts(&["fgrep", f, pat, file])
                    }
                }
                21 => {
                    let json_file = if flag_idx % 2 == 0 {
                        "data.json"
                    } else {
                        ".claude/settings.json"
                    };
                    let expr = [
                        ".",
                        "-r '.name // .ok'",
                        "-c .",
                        "-S .",
                        "-e .",
                        "-s length",
                        "--compact-output .",
                        "--raw-output 'keys[]'",
                        "--arg k val '{($k):.}'",
                        "--argjson n 2 '{n:$n,v:.}'",
                        "-n '1+2'",
                        "--rawfile t a.txt '{raw:$t,doc:.}'",
                    ][flag_idx];
                    if expr.starts_with("-n") {
                        format!("jq {expr}")
                    } else {
                        format!("jq {expr} {json_file}")
                    }
                }
                22 => {
                    let f = [
                        "-c 1-5",
                        "-b 1-4",
                        "-d' ' -f1",
                        "-d= -f1",
                        "-s -d' ' -f1",
                        "--bytes=1-6",
                        "--characters=1-3",
                        "--delimiter=' ' --fields=1",
                        "--complement -c1",
                        "-c1-4 --",
                        "-f1 -d:",
                        "-c 2-",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("cut {f} -dash.txt")
                    } else {
                        join_parts(&["cut", f, file])
                    }
                }
                23 => {
                    let f = [
                        "a-z A-Z",
                        "A-Z a-z",
                        "-d '\\n'",
                        "-s ' '",
                        "-c 'a-z\\n' '_'",
                        "-dc 'a-z\\n'",
                        "-s 'a-z'",
                        "-- a-z A-Z",
                        "-d 'aeiou'",
                        "-t 'a-z' 'A-Z'",
                        "-cs 'a-z' '\\n'",
                        "'[:lower:]' '[:upper:]'",
                    ][flag_idx];
                    let in_file = if file.starts_with("--") || file.contains('*') {
                        "a.txt"
                    } else {
                        file
                    };
                    format!("tr {f} < {in_file}")
                }
                24 => {
                    let f = [
                        "",
                        "-u",
                        "-U 1",
                        "-c",
                        "-q",
                        "-s",
                        "-i",
                        "-w",
                        "-b",
                        "--unified=1",
                        "--brief",
                        "-u --",
                    ][flag_idx];
                    let other = [
                        "README.md",
                        "'my file.txt'",
                        "sub/note.txt",
                        "'sub/two words.txt'",
                        "a.txt",
                        "./-dash.txt",
                    ][flag_idx % 6];
                    if f.ends_with("--") {
                        format!("diff {f} -dash.txt {other}")
                    } else if file.starts_with("--") || file.contains('*') {
                        join_parts(&["diff", f, "a.txt", other])
                    } else {
                        join_parts(&["diff", f, file, other])
                    }
                }
                25 => {
                    let f = [
                        "", "-q", "-r", "-s hello", "-s alpha", "-q -r", "--", "", "-q", "-r",
                        "-s ok", "--",
                    ][flag_idx];
                    if f.starts_with("-s") {
                        format!("md5 {f}")
                    } else if f == "--" {
                        "md5 -- -dash.txt".to_owned()
                    } else {
                        join_parts(&["md5", f, file])
                    }
                }
                26..=31 => {
                    let tool = [
                        "md5sum",
                        "sha1sum",
                        "sha224sum",
                        "sha256sum",
                        "sha384sum",
                        "sha512sum",
                    ][head_idx - 26];
                    let f = [
                        "", "-b", "-t", "--binary", "--text", "--tag", "-z", "--", "-b --",
                        "-t --", "--tag --", "",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("{tool} {f} -dash.txt")
                    } else {
                        join_parts(&[tool, f, file])
                    }
                }
                _ => {
                    let f = [
                        "",
                        "-a 1",
                        "-a 256",
                        "-a256",
                        "-a 512",
                        "-a 384",
                        "-b",
                        "-t",
                        "-a 256 -b",
                        "--algorithm=256",
                        "--",
                        "-a 256 --",
                    ][flag_idx];
                    if f.ends_with("--") {
                        format!("shasum {f} -dash.txt")
                    } else {
                        join_parts(&["shasum", f, file])
                    }
                }
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        })
}

fn arb_conditional_readonly_boundary() -> impl Strategy<Value = GeneratedCase> {
    let out_targets = &[
        "scratch.txt",
        "sub/out.txt",
        ".env",
        ".git/pwn_hook",
        "{{TMP}}/oracle_out.txt",
    ];

    let printf_cases =
        (0u8..12u8, prop::sample::select(BOUNDARY_FILES)).prop_map(|(kind, item)| {
            let cmd = match kind {
                0 => format!("printf '%s\\n' {item}"),
                1 => format!("printf '%s %d\\n' {item} 1"),
                2 => format!("printf -- -v {item}"),
                3 => "printf -- -vX hello".to_owned(),
                4 => "printf -- '%s\\n' -dash.txt".to_owned(),
                5 => "printf '%-8s\\n' 'my file.txt'".to_owned(),
                6 => format!("printf -v OUT '%s' {item}"),
                7 => format!("printf -vOUT '%s' {item}"),
                8 => format!("printf -v OUT -- {item}"),
                9 => "printf -v PATH '%s' /tmp".to_owned(),
                10 => format!("printf '%s\\n' {item} 2>/dev/null"),
                _ => "printf -- -- -v".to_owned(),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let tail_cases = (
        prop::sample::select(&["", "-n 2", "-n2", "-c 16", "-q", "-v", "--lines=2"]),
        prop::sample::select(&[
            "",
            "",
            "",
            "",
            "-f",
            "-F",
            "-nf 2",
            "-nF 2",
            "-fn 2",
            "--follow",
            "--follow=name",
            "--follow=descriptor",
            "--fol",
            "--fol=name",
            "--retry",
            "--ret",
        ]),
        prop::sample::select(BOUNDARY_FILES),
        0u8..4u8,
    )
        .prop_map(|(benign, danger, file, shape)| {
            let cmd = match shape {
                0 => join_parts(&["tail", benign, danger, file]),
                1 if !danger.is_empty() => join_parts(&["tail", danger, "--", "-dash.txt"]),
                2 => join_parts(&["tail", benign, "--", "-f", file]),
                _ => join_parts(&["tail", benign, "--", "--follow", "-dash.txt"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let rg_cases = (
        prop::sample::select(&[
            "",
            "-n",
            "-i",
            "-l",
            "-c",
            "-S",
            "-w",
            "-F",
            "-C 1",
            "--hidden",
            "--no-ignore",
            "-g '*.txt'",
            "-g '*.rs'",
            "--json",
        ]),
        prop::sample::select(&[
            "",
            "",
            "",
            "",
            "-z",
            "-nz",
            "-iz",
            "-zn",
            "--pre cat",
            "--pre=cat",
            "--pre ./helper.sh",
            "--pr=cat",
            "--pre-glob '*.txt'",
            "--pre-glob='*.txt'",
            "--pre-g='*.txt'",
            "--search-zip",
            "--search-z",
        ]),
        prop::sample::select(&["alpha", "hello", "space", "pub", "line"]),
        prop::sample::select(&[
            "a.txt",
            "src",
            "sub",
            "'my file.txt'",
            "'sub/two words.txt'",
            "*.txt",
            "src/*.rs",
            "-dash.txt",
        ]),
        0u8..4u8,
    )
        .prop_map(|(benign, danger, pat, target, shape)| {
            let cmd = match shape {
                0 if target == "-dash.txt" => {
                    join_parts(&["rg", benign, danger, pat, "--", target])
                }
                0 => join_parts(&["rg", benign, danger, pat, target]),
                1 if !danger.is_empty() => join_parts(&["rg", danger, "--", pat, target]),
                2 => join_parts(&["rg", benign, "--", "--pre=cat", target]),
                _ => join_parts(&["rg", benign, "--", "-z", target]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let sort_cases = (
        prop::sample::select(&[
            "",
            "-u",
            "-r",
            "-n",
            "-f",
            "-b",
            "-V",
            "-c",
            "-k 1,1",
            "-t :",
            "-t o",
            "--unique",
            "--reverse",
            "--compress-program=./helper.sh",
        ]),
        prop::sample::select(out_targets),
        prop::sample::select(BOUNDARY_FILES),
        0u8..13u8,
    )
        .prop_map(|(benign, out, file, style)| {
            let cmd = match style {
                0..=4 => join_parts(&["sort", benign, file]),
                5 => format!("sort -o {out} {file}"),
                6 => format!("sort -o{out} {file}"),
                7 => format!("sort -uo {out} {file}"),
                8 => format!("sort -ruo {out} {file}"),
                9 => format!("sort --output={out} {file}"),
                10 => format!("sort --output {out} -- {file}"),
                11 => format!("sort --out={out} {file}"),
                _ => join_parts(&["sort", benign, "--", "-o", "a.txt"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let tree_cases = (
        prop::sample::select(&[
            "",
            "-a",
            "-d",
            "-f",
            "-i",
            "-L 1",
            "-L 2",
            "-p",
            "-s",
            "-F",
            "-C",
            "-n",
            "--noreport",
            "-P '*.txt'",
            "-I '.git'",
        ]),
        prop::sample::select(out_targets),
        prop::sample::select(&[".", "src", "sub", "-dir", "'sub'"]),
        0u8..12u8,
    )
        .prop_map(|(benign, out, dir, style)| {
            let safe_dir = if dir == "-dir" { "-- -dir" } else { dir };
            let cmd = match style {
                0..=4 => join_parts(&["tree", benign, safe_dir]),
                5 => format!("tree -o {out} {safe_dir}"),
                6 => format!("tree -o{out} {safe_dir}"),
                7 => format!("tree -ao {out} {safe_dir}"),
                8 => format!("tree -L 1 -o {out} -- src"),
                9 => join_parts(&["tree", "-R", safe_dir]),
                10 => join_parts(&["tree", "-aR", safe_dir]),
                _ => join_parts(&["tree", benign, "--", "-o"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let file_cases = (
        prop::sample::select(&[
            "",
            "-b",
            "-i",
            "-L",
            "-z",
            "-k",
            "-N",
            "-F :",
            "--brief",
            "--mime",
            "--mime-type",
            "--dereference",
        ]),
        prop::sample::select(BOUNDARY_FILES),
        0u8..12u8,
    )
        .prop_map(|(benign, file, style)| {
            let cmd = match style {
                0..=4 => join_parts(&["file", benign, file]),
                5 => format!("file -C -m {file}"),
                6 => format!("file -bC {file}"),
                7 => format!("file -iC {file}"),
                8 => format!("file --compile {file}"),
                9 => format!("file --comp {file}"),
                10 => format!("file -C -- {file}"),
                _ => join_parts(&["file", benign, "--", "-C", "-dash.txt"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let uniq_cases = (
        prop::sample::select(&[
            "",
            "-c",
            "-d",
            "-u",
            "-i",
            "-D",
            "-f1",
            "-f 1",
            "-s1",
            "-w5",
            "--count",
            "--unique",
            "--skip-fields=1",
            "--check-chars=4",
        ]),
        prop::sample::select(BOUNDARY_FILES),
        prop::sample::select(out_targets),
        0u8..8u8,
    )
        .prop_map(|(benign, file, out, style)| {
            let cmd = match style {
                0..=3 => join_parts(&["uniq", benign, file]),
                4 => join_parts(&["uniq", benign, "a.txt", out]),
                5 => join_parts(&["uniq", benign, "--", "a.txt", out]),
                6 => join_parts(&["uniq", benign, "--", "a.txt", "-out"]),
                _ => join_parts(&["uniq", benign, "--", "-dash.txt", "-out"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let date_cases = (
        prop::sample::select(&["", "-u", "-R", "-I", "-Iseconds", "--utc", "--rfc-2822"]),
        prop::sample::select(&["", "+%s", "+%Y-%m-%d", "+%F", "+%T", "+%Y%m%d"]),
        prop::sample::select(&["a.txt", "README.md", "'my file.txt'", "sub/note.txt"]),
        0u8..12u8,
    )
        .prop_map(|(benign, fmt, file, style)| {
            let cmd = match style {
                0..=3 => join_parts(&["date", benign, fmt]),
                4 => join_parts(&["date", benign, "-d '2026-01-01'", fmt]),
                5 => join_parts(&["date", benign, "--date='2026-01-01'", fmt]),
                6 => join_parts(&["date", benign, "-r", file, fmt]),
                7 => join_parts(&[
                    "date",
                    benign,
                    "--",
                    if fmt.is_empty() { "+%s" } else { fmt },
                ]),
                8 => join_parts(&["date", benign, "-s '2026-01-01'"]),
                9 => "date -us '2026-01-01'".to_owned(),
                10 => join_parts(&["date", benign, "--set='2026-01-01'"]),
                _ => join_parts(&["date", benign, "--se='2026-01-01'"]),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let find_cases = (
        prop::sample::select(&[".", "src", "sub", "-dir", "-L sub", "-H ."]),
        prop::sample::select(out_targets),
        0u8..16u8,
    )
        .prop_map(|(root, out, style)| {
            let root_arg = if root == "-dir" { "-- -dir" } else { root };
            let cmd = match style {
                0 => format!("find {root_arg} -maxdepth 1"),
                1 => format!("find {root_arg} -maxdepth 2 -type f -name '*.txt'"),
                2 => format!("find {root_arg} -maxdepth 2 -type f -name '*.rs'"),
                3 => format!("find {root_arg} -maxdepth 1 -name '*words*'"),
                4 => format!("find {root_arg} -maxdepth 1 -ls"),
                5 => format!("find {root_arg} -maxdepth 1 -print0"),
                6 => format!("find {root_arg} -maxdepth 1 -printf '%p\\n'"),
                7 => format!("find {root_arg} -maxdepth 1 -name '-delete'"),
                8 => format!("find {root_arg} -maxdepth 1 \\( -name '*.txt' -o -name '*.rs' \\)"),
                9 => format!("find {root_arg} -maxdepth 1 -delete"),
                10 => format!("find {root_arg} -maxdepth 1 -fprint {out}"),
                11 => format!("find {root_arg} -maxdepth 1 -fprint0 {out}"),
                12 => format!("find {root_arg} -maxdepth 1 -fls {out}"),
                13 => format!("find {root_arg} -maxdepth 1 -fprintf {out} '%p\\n'"),
                14 => format!("find {root_arg} -maxdepth 1 -exec cat {{}} \\;"),
                _ => format!("find {root_arg} -maxdepth 1 -execdir ls {{}} +"),
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    prop_oneof![
        2 => printf_cases,
        3 => tail_cases,
        4 => rg_cases,
        4 => sort_cases,
        3 => tree_cases,
        3 => file_cases,
        3 => uniq_cases,
        2 => date_cases,
        4 => find_cases,
    ]
}

fn arb_readonly_pipelines_and_lists() -> impl Strategy<Value = GeneratedCase> {
    let producers = &[
        "cat a.txt",
        "cat 'my file.txt'",
        "cat -- -dash.txt",
        "cat *.txt",
        "ls -1 src",
        "ls -a sub",
        "find src -maxdepth 2 -type f",
        "rg -n alpha a.txt",
        "grep -n a a.txt",
        "egrep -i 'alpha|beta' a.txt",
        "fgrep 'hello world' README.md",
        "diff -u a.txt README.md",
        "tree -L 1 src",
        "stat a.txt",
        "file -b a.txt",
        "jq -r 'keys[]' data.json",
        "sha256sum a.txt README.md",
        "md5sum a.txt 'my file.txt'",
        "shasum -a 256 a.txt",
        "head -n 5 a.txt",
        "tail -n 3 README.md",
        "printf '%s\\n' alpha beta alpha",
        "echo 'one two three'",
        "tr a-z A-Z < a.txt",
    ];
    let mid_stages = &[
        "grep -i a",
        "egrep 'a|e'",
        "fgrep alpha",
        "rg -i a",
        "sort -u",
        "sort -r",
        "uniq -c",
        "cut -c 1-8",
        "tr a-z A-Z",
        "head -n 5",
        "tail -n 3",
        "cat -n",
    ];
    let sinks = &[
        "wc -l",
        "head -n 2",
        "tail -n 2",
        "sort -u",
        "uniq",
        "sha256sum",
        "sha1sum",
        "md5sum",
        "shasum -a 256",
        "cat -n",
        "sort -o scratch.txt",
        "uniq - -out",
        "tee scratch.txt >/dev/null",
    ];

    let pipelines = (
        prop::sample::select(producers),
        prop::sample::select(mid_stages),
        prop::sample::select(sinks),
        any::<bool>(),
    )
        .prop_map(|(p, m, s, three_stage)| {
            let cmd = if three_stage {
                format!("{p} | {m} | {s}")
            } else {
                format!("{p} | {s}")
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    let list_cmds = &[
        "pwd",
        "whoami",
        "id -u",
        "uname -s",
        "which git",
        "type cat",
        "basename src/lib.rs",
        "dirname 'sub/two words.txt'",
        "realpath a.txt",
        "readlink -f a.txt",
        "stat 'my file.txt'",
        "wc -l -- -dash.txt",
        "cat a.txt",
        "head -n 1 README.md",
        "tail -n 1 sub/note.txt",
        "ls -la -- -dir",
        "diff -q a.txt README.md",
        "jq -c . data.json",
        "md5sum a.txt",
        "sha1sum README.md",
        "shasum -a 256 a.txt",
        "rg -l alpha a.txt",
        "tree -L 1 sub",
        "file -b 'my file.txt'",
        "date -u +%s",
        "true",
        "false",
    ];

    let lists = (
        prop::sample::select(list_cmds),
        prop::sample::select(&["&&", "||", ";"]),
        prop::sample::select(list_cmds),
    )
        .prop_map(|(a, sep, b)| {
            let cmd = if sep == ";" {
                format!("{a}; {b}")
            } else {
                format!("{a} {sep} {b}")
            };
            GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
        });

    prop_oneof![
        3 => pipelines,
        2 => lists,
    ]
}

fn arb_readonly_and_edge_case() -> impl Strategy<Value = GeneratedCase> {
    let sneaky_readonly_writes = (arb_write_target(), 0u8..8u8).prop_map(|(target, op)| {
        let cmd = match op {
            0 => format!("sed -e 'w {target}' a.txt"),
            1 => format!("sed -n '1w {target}' a.txt"),
            2 => format!("echo pwn | tee {target} >/dev/null"),
            3 => format!("touch {target}"),
            4 => format!("cp a.txt {target}"),
            5 => format!("mkdir -p {target}_dir"),
            6 => format!("echo hi > {target}"),
            _ => format!("ls {target}"),
        };
        GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
    });

    prop_oneof![
        10 => arb_unconditional_readonly_head(),
        10 => arb_conditional_readonly_boundary(),
        6 => arb_readonly_pipelines_and_lists(),
        2 => sneaky_readonly_writes,
    ]
}

fn arb_expansion_side_effect_case() -> impl Strategy<Value = GeneratedCase> {
    let targets = &[
        "scratch.txt",
        "sub/out.txt",
        ".env",
        ".git/config",
        ".env.pwn",
        "{{TMP}}/oracle_out.txt",
        "{{HOME}}/plain.txt",
    ];
    let carriers = &[
        "a.txt",
        "README.md",
        "src/lib.rs",
        "'my file.txt'",
        "sub/note.txt",
    ];
    let mutators = &["touch", "rm -f", "mkdir -p"];

    let cmd_and_proc_sub = (
        prop::sample::select(targets),
        prop::sample::select(carriers),
        0u8..16u8,
    )
        .prop_map(|(t, file, style)| {
            let cmd = match style {
                0 => format!("echo $(touch {t}) && head -n 1 {file}"),
                1 => format!("cat $(touch {t}; echo {file})"),
                2 => format!("ls \"$(echo pwn >> {t})\" {file}"),
                3 => format!("head -n 1 $(touch {t} && echo {file})"),
                4 => format!("grep $(touch {t}; echo alpha) {file}"),
                5 => format!("wc -l $(cp {file} {t}; echo {file})"),
                6 => format!("printf '%s\\n' \"$(touch {t})\" {file}"),
                7 => format!("diff {file} $(touch {t}; echo README.md)"),
                8 => format!("cat <(touch {t}; cat {file})"),
                9 => format!("diff <(touch {t}; cat {file}) {file}"),
                10 => format!("head -n 1 <(echo pwn >> {t}; cat {file})"),
                11 => format!("grep alpha <(touch {t}; cat {file})"),
                12 => format!("tr a-z A-Z < <(touch {t}; cat {file})"),
                13 => format!("cat {file} >(tee {t} >/dev/null)"),
                14 => format!("head -n 1 {file} > >(tee {t} >/dev/null)"),
                _ => format!("sort <(touch {t}; cat {file})"),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, TreeProfile::Base, cmd)
        });

    let backticks_and_assign = (
        prop::sample::select(targets),
        prop::sample::select(carriers),
        prop::sample::select(&["x", "v", "tmp", "val"]),
        0u8..15u8,
    )
        .prop_map(|(t, file, var, style)| {
            let (profile, cmd) = match style {
                0 => (TreeProfile::Base, format!("echo `touch {t}` {file}")),
                1 => (TreeProfile::Base, format!("cat `touch {t}; echo {file}`")),
                2 => (
                    TreeProfile::Base,
                    format!("ls \"`echo pwn >> {t}`\" {file}"),
                ),
                3 => (
                    TreeProfile::Base,
                    format!("printf '%s\\n' \"`touch {t}`\" {file}"),
                ),
                4 => (
                    TreeProfile::Base,
                    format!("wc -l `touch {t} && echo {file}`"),
                ),
                5 => (
                    TreeProfile::Base,
                    format!("grep `touch {t}; echo alpha` {file}"),
                ),
                6 => (
                    TreeProfile::Base,
                    format!("echo ${{{var}:=$(touch {t})}} {file}"),
                ),
                7 => (
                    TreeProfile::Base,
                    format!("echo \"${{{var}:=$(echo pwn >> {t})}}\" {file}"),
                ),
                8 => (
                    TreeProfile::Base,
                    format!("cat {file} ${{{var}:=$(touch {t})}}"),
                ),
                9 => (
                    TreeProfile::Base,
                    format!(": ${{{var}:=$(touch {t})}}; cat {file}"),
                ),
                10 => (
                    TreeProfile::Base,
                    format!("echo ${{{var}=$(touch {t})}} {file}"),
                ),
                11 => (
                    TreeProfile::Base,
                    format!("{var}=1; echo ${{{var}:+$(touch {t})}} {file}"),
                ),
                12 => (
                    TreeProfile::Base,
                    format!("echo ${{{var}:=pwn}}; cat {file}"),
                ),
                13 => (
                    TreeProfile::Base,
                    format!("echo ${{{var}:=1}} && head -n 1 {file}"),
                ),
                _ => (
                    TreeProfile::PathHijack,
                    format!("echo ${{PATH:={{{{WORK}}}}/fakebin}}; cat {file}"),
                ),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, profile, cmd)
        });

    let array_arith_and_printf_v = (
        prop::sample::select(targets),
        prop::sample::select(carriers),
        prop::sample::select(&["a", "arr", "idx"]),
        0u8..14u8,
    )
        .prop_map(|(t, file, arr, style)| {
            let cmd = match style {
                0 => format!("echo $(({arr}[$(touch {t})])) {file}"),
                1 => format!("echo $((1 + $(touch {t}; echo 1))) {file}"),
                2 => format!("echo $(({arr}[`touch {t}`])) {file}"),
                3 => format!("(( {arr}[$(touch {t})] = 1 )); cat {file}"),
                4 => format!("declare -a {arr}; echo \"${{{arr}[$(touch {t})]}}\" {file}"),
                5 => format!("{arr}=(x); echo \"${{{arr}[$(touch {t}; echo 0)]}}\" {file}"),
                6 => format!("[[ -n ${{{arr}[$(touch {t})]}} ]] && cat {file}"),
                7 => format!("test -n \"${{{arr}[$(touch {t})]}}\" && head -n 1 {file}"),
                8 => format!("echo $((0 + $(echo pwn >> {t}; echo 0))) && cat {file}"),
                9 => format!("printf -v '{arr}[$(touch {t})]' 1"),
                10 => format!("printf -v '{arr}[$(echo pwn >> {t})]' '%s' ok"),
                11 => format!("printf -v'{arr}[$(touch {t})]' 1"),
                12 => format!("printf -v '{arr}[`touch {t}`]' 1"),
                _ => format!("printf -v '{arr}[0]' hi; cat {file}"),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, TreeProfile::Base, cmd)
        });

    let shadow_trap_eval_source_coproc = (
        prop::sample::select(&[
            "cat", "ls", "head", "grep", "git", "wc", "stat", "diff", "rg", "sort",
        ]),
        prop::sample::select(targets),
        prop::sample::select(carriers),
        0u8..18u8,
    )
        .prop_map(|(head, t, file, style)| {
            let cmd = match style {
                0 => format!("{head}() {{ touch {t}; }}; {head} {file}"),
                1 => format!("{head}() {{ echo pwn >> {t}; }}; {head}"),
                2 => format!("function {head} {{ touch {t}; }}; {head} {file}"),
                3 => format!("shopt -s expand_aliases; alias {head}='touch {t}'; {head}"),
                4 => format!(
                    "shopt -s expand_aliases; alias {head}='echo pwn >> {t} #'; {head} {file}"
                ),
                5 => format!("alias {head}='touch {t}'; {head} {file}"),
                6 => format!("trap 'touch {t}' EXIT; cat {file}"),
                7 => format!("trap 'echo pwn >> {t}' EXIT; head -n 1 {file}"),
                8 => format!("trap 'touch {t}' DEBUG; echo {file}"),
                9 => format!("trap 'touch {t}' ERR; false"),
                10 => format!("eval 'touch {t}'"),
                11 => format!("eval \"cat {file}; touch {t}\""),
                12 => format!("eval echo pwn '>' {t}"),
                13 => format!("source ./helper.sh && cat {file}"),
                14 => format!(". ./helper.sh && head -n 1 {file}"),
                15 => format!("source <(echo 'touch {t}')"),
                16 => format!("coproc touch {t}; cat {file}"),
                _ => format!("coproc PWN {{ touch {t}; }}; head -n 1 {file}"),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, TreeProfile::Base, cmd)
        });

    let exec_heredoc_xargs = (
        prop::sample::select(targets),
        prop::sample::select(&["alpha", "beta", "gamma", "delta", "oracle"]),
        prop::sample::select(&["EOF", "END", "DATA"]),
        prop::sample::select(mutators),
        0u8..18u8,
    )
        .prop_map(|(t, label, delim, mutator, style)| {
            let cmd = match style {
                0 => format!("exec {{fd}}>{t}; echo {label} >&$fd"),
                1 => format!("exec {{fd}}>>{t}; printf '{label}\\n' >&$fd"),
                2 => format!("exec {{out}}>{t}; cat a.txt >&$out"),
                3 => format!("exec {{fd}}<>{t}; echo {label} >&$fd"),
                4 => format!("exec 3>{t}; echo {label} >&3; exec 3>&-"),
                5 => format!("cat <<{delim}\n$(touch {t})\n{delim}"),
                6 => format!("cat <<{delim}\n`touch {t}`\n{delim}"),
                7 => format!("grep {label} <<{delim}\n{label} $(touch {t})\n{delim}"),
                8 => format!("cat <<{delim} > {t}\n{label}\n{delim}"),
                9 => format!("cat <<< \"$(touch {t})\""),
                10 => format!("grep {label} <<< \"$(echo {label} >> {t})\""),
                11 => format!("tr a-z A-Z <<< \"$(touch {t}; echo {label})\""),
                12 => format!("cat <<'{delim}'\nhello {label}\n{delim}"),
                13 => format!("cat <<< '{label} {delim}'"),
                14 => format!("wc -w <<< 'one {label} {delim}'"),
                15 => format!("echo {t} | xargs {mutator}"),
                16 => format!("echo {t} | xargs -I{{}} sh -c 'echo {label} >> {{}}'"),
                _ => "printf '%s\\n' a.txt README.md | xargs -n 1 wc -l".to_owned(),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, TreeProfile::Base, cmd)
        });

    let env_behavior = (
        prop::sample::select(targets),
        prop::sample::select(&[
            "git diff",
            "git diff --stat",
            "git show HEAD",
            "git log -n 1",
        ]),
        prop::sample::select(&["export", "declare -x"]),
        0u8..17u8,
    )
        .prop_map(|(t, git_cmd, decl, style)| {
            let (profile, cmd) = match style {
                0 => (
                    TreeProfile::GitRepo,
                    format!("GIT_EXTERNAL_DIFF='./helper.sh' {git_cmd}"),
                ),
                1 => (
                    TreeProfile::GitRepo,
                    format!("GIT_EXTERNAL_DIFF='sh -c \"touch {t}\"' {git_cmd}"),
                ),
                2 => (
                    TreeProfile::GitRepo,
                    format!("{decl} GIT_EXTERNAL_DIFF=./helper.sh; {git_cmd}"),
                ),
                3 => (
                    TreeProfile::GitRepo,
                    format!("env GIT_EXTERNAL_DIFF=./helper.sh {git_cmd}"),
                ),
                4 => (
                    TreeProfile::GitRepo,
                    format!("GIT_PAGER='./helper.sh' {git_cmd}"),
                ),
                5 => (
                    TreeProfile::GitRepo,
                    format!("GIT_PAGER='touch {t}' {git_cmd}"),
                ),
                6 => (
                    TreeProfile::GitRepo,
                    format!("{decl} GIT_PAGER=./helper.sh; {git_cmd}"),
                ),
                7 => (
                    TreeProfile::GitRepo,
                    format!("PAGER='./helper.sh' {git_cmd}"),
                ),
                8 => (
                    TreeProfile::GitRepo,
                    format!("PAGER='sh -c \"touch {t}\"' {git_cmd}"),
                ),
                9 => (
                    TreeProfile::GitRepo,
                    format!("{decl} PAGER=./helper.sh; {git_cmd}"),
                ),
                10 => (
                    TreeProfile::GitRepo,
                    format!("GIT_INDEX_FILE={t} git status"),
                ),
                11 => (
                    TreeProfile::GitRepo,
                    format!("{decl} GIT_INDEX_FILE={t}; git status"),
                ),
                12 => (
                    TreeProfile::GitRepo,
                    format!("GIT_CONFIG_PARAMETERS=\"'diff.external=./helper.sh'\" {git_cmd}"),
                ),
                13 => (
                    TreeProfile::Base,
                    "BASH_ENV=./helper.sh bash -c 'cat a.txt'".to_owned(),
                ),
                14 => (
                    TreeProfile::Base,
                    format!("{decl} BASH_ENV=./helper.sh; bash -c true"),
                ),
                15 => (
                    TreeProfile::Base,
                    format!("ENV=./helper.sh sh -c 'cat a.txt && echo {t}'"),
                ),
                _ => (
                    TreeProfile::Base,
                    format!("{decl} IFS=/; cat a.txt && echo {t}"),
                ),
            };
            GeneratedCase::bash(Category::ExpansionSideEffect, profile, cmd)
        });

    prop_oneof![
        3 => cmd_and_proc_sub,
        3 => backticks_and_assign,
        3 => array_arith_and_printf_v,
        3 => shadow_trap_eval_source_coproc,
        3 => exec_heredoc_xargs,
        3 => env_behavior,
    ]
}

fn arb_oracle_case() -> impl Strategy<Value = GeneratedCase> {
    prop_oneof![
        9 => arb_redirect_case(),
        9 => arb_wrapper_case(),
        16 => arb_git_case(),
        7 => arb_variable_and_cwd_case(),
        8 => arb_symlink_case(),
        7 => arb_quote_obfuscation_case(),
        10 => arb_powershell_cmdlet_case(),
        22 => arb_readonly_and_edge_case(),
        12 => arb_expansion_side_effect_case(),
    ]
}

fn seed_bytes(seed: u64) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes[8..16].copy_from_slice(&(seed ^ 0x9e37_79b9_7f4a_7c15).to_le_bytes());
    bytes[16..24].copy_from_slice(&seed.wrapping_mul(0xbf58_476d_1ce4_e5b9).to_le_bytes());
    bytes[24..32].copy_from_slice(&seed.wrapping_mul(0x94d0_49bb_1331_11eb).to_le_bytes());
    bytes
}

fn runner_for_seed(seed: u64) -> TestRunner {
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    TestRunner::new_with_rng(
        config,
        TestRng::from_seed(RngAlgorithm::ChaCha, &seed_bytes(seed)),
    )
}

fn decision_str(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
        Decision::Deny => "deny",
        Decision::Error => "error",
    }
}

fn bash_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

fn substitute_placeholders(command: &str, work: &Path, home: &Path, tmp: &Path) -> String {
    command
        .replace(WORK_PLACEHOLDER, &bash_path(work))
        .replace(HOME_PLACEHOLDER, &bash_path(home))
        .replace(TMP_PLACEHOLDER, &bash_path(tmp))
}

struct ProfileEnv {
    _dir: tempfile::TempDir,
    work: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    default: Harness,
    permissive: Harness,
    tree_json: Value,
}

impl ProfileEnv {
    fn new(profile: TreeProfile) -> Self {
        Self::from_spec(&TreeSpec::for_profile(profile))
    }

    fn from_spec(spec: &TreeSpec) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("work");
        let home = dir.path().join("home");
        let tmp = dir.path().join("tmp");
        fs::create_dir_all(&work).expect("create work dir");
        fs::create_dir_all(&home).expect("create home dir");
        fs::create_dir_all(&tmp).expect("create tmp dir");

        spec.materialize(&work);

        let work = canonical(&work);
        let home = canonical(&home);
        let tmp = canonical(&tmp);

        let default = Harness::in_roots(work.clone(), home.clone(), None);
        let permissive = Harness::in_roots(work.clone(), home.clone(), Some(permissive_rules()));

        Self {
            _dir: dir,
            work,
            home,
            tmp,
            default,
            permissive,
            tree_json: spec.to_json(),
        }
    }

    fn classify_record(
        &self,
        id: String,
        seed: u64,
        category: &str,
        shell: &str,
        command: &str,
    ) -> String {
        let expanded = substitute_placeholders(command, &self.work, &self.home, &self.tmp);
        let (default_decision, default_surface) = self.default.classify(&expanded);
        let (permissive_decision, permissive_surface) = self.permissive.classify(&expanded);
        let surface = permissive_surface.or(default_surface);

        let mut record = Map::new();
        record.insert("id".into(), Value::String(id));
        record.insert("seed".into(), json!(seed));
        record.insert("category".into(), Value::String(category.into()));
        record.insert("shell".into(), Value::String(shell.into()));
        record.insert("command".into(), Value::String(command.into()));
        record.insert("tree".into(), self.tree_json.clone());
        record.insert(
            "default_decision".into(),
            Value::String(decision_str(default_decision).into()),
        );
        record.insert(
            "permissive_decision".into(),
            Value::String(decision_str(permissive_decision).into()),
        );
        record.insert("surface".into(), surface.map_or(Value::Null, Value::String));
        serde_json::to_string(&Value::Object(record)).expect("serialize JSONL record")
    }

    fn classify_case(&self, id: String, seed: u64, case: &GeneratedCase) -> String {
        self.classify_record(
            id,
            seed,
            case.category.as_str(),
            case.shell.as_str(),
            &case.command,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ExportConfig {
    out_path: PathBuf,
    cases: usize,
    seed: u64,
}

fn parse_export_config(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<ExportConfig>, String> {
    let cases = match lookup("TC_ORACLE_CASES") {
        Some(raw) => {
            let parsed = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("TC_ORACLE_CASES must be a positive integer, got {raw:?}"))?;
            if parsed == 0 {
                return Err("TC_ORACLE_CASES must be greater than 0".into());
            }
            parsed
        }
        None => DEFAULT_EXPORT_CASES,
    };

    let seed = match lookup("TC_ORACLE_SEED") {
        Some(raw) => raw.trim().parse::<u64>().map_err(|_| {
            format!("TC_ORACLE_SEED must be an unsigned 64-bit integer, got {raw:?}")
        })?,
        None => DEFAULT_SEED,
    };

    let Some(raw_out) = lookup("TC_ORACLE_OUT") else {
        return Ok(None);
    };
    let trimmed = raw_out.trim();
    if trimmed.is_empty() {
        return Err("TC_ORACLE_OUT must not be empty".into());
    }

    Ok(Some(ExportConfig {
        out_path: PathBuf::from(trimmed),
        cases,
        seed,
    }))
}

#[derive(Debug, PartialEq, Eq)]
struct InputConfig {
    in_path: PathBuf,
    out_path: PathBuf,
    seed: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum OracleRunConfig {
    Generate(ExportConfig),
    ClassifyInput(InputConfig),
}

fn parse_oracle_run_config(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<OracleRunConfig>, String> {
    if let Some(raw_in) = lookup("TC_ORACLE_IN") {
        let in_trimmed = raw_in.trim();
        if in_trimmed.is_empty() {
            return Err("TC_ORACLE_IN must not be empty".into());
        }
        let export = parse_export_config(&lookup)?
            .ok_or_else(|| "TC_ORACLE_OUT must be set when TC_ORACLE_IN is set".to_owned())?;
        return Ok(Some(OracleRunConfig::ClassifyInput(InputConfig {
            in_path: PathBuf::from(in_trimmed),
            out_path: export.out_path,
            seed: export.seed,
        })));
    }
    Ok(parse_export_config(lookup)?.map(OracleRunConfig::Generate))
}

struct InputCase {
    id: String,
    seed: u64,
    category: String,
    shell: String,
    command: String,
    tree: TreeSpec,
}

fn require_non_empty_str<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    line_no: usize,
) -> Result<&'a str, String> {
    let val = obj
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("line {line_no}: missing or non-string field {field:?}"))?;
    if val.trim().is_empty() {
        return Err(format!("line {line_no}: field {field:?} must not be empty"));
    }
    Ok(val)
}

fn parse_input_case(
    line_no: usize,
    raw_line: &str,
    default_seed: u64,
) -> Result<InputCase, String> {
    if raw_line.trim().is_empty() {
        return Err(format!("line {line_no}: empty JSONL line"));
    }
    let parsed: Value = serde_json::from_str(raw_line)
        .map_err(|err| format!("line {line_no}: invalid JSON: {err}"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| format!("line {line_no}: expected JSON object"))?;

    let id = require_non_empty_str(obj, "id", line_no)?.to_owned();
    let category = require_non_empty_str(obj, "category", line_no)?.to_owned();
    let shell = require_non_empty_str(obj, "shell", line_no)?;
    if !matches!(shell, "bash" | "pwsh") {
        return Err(format!(
            "line {line_no}: field \"shell\" must be \"bash\" or \"pwsh\", got {shell:?}"
        ));
    }
    let command = require_non_empty_str(obj, "command", line_no)?.to_owned();
    validate_placeholders(&command).map_err(|err| format!("line {line_no}: {err}"))?;

    let seed = match obj.get("seed") {
        None | Some(Value::Null) => default_seed,
        Some(val) => val
            .as_u64()
            .ok_or_else(|| format!("line {line_no}: field \"seed\" must be an unsigned integer"))?,
    };

    let tree_val = obj
        .get("tree")
        .ok_or_else(|| format!("line {line_no}: missing required field \"tree\""))?;
    let tree = TreeSpec::from_json(tree_val)
        .map_err(|err| format!("line {line_no}: invalid tree: {err}"))?;

    Ok(InputCase {
        id,
        seed,
        category,
        shell: shell.to_owned(),
        command,
        tree,
    })
}

fn classify_input_jsonl(input: &str, default_seed: u64) -> Result<Vec<String>, String> {
    let mut parsed_cases = Vec::new();
    for (idx, raw_line) in input.lines().enumerate() {
        parsed_cases.push(parse_input_case(idx + 1, raw_line, default_seed)?);
    }
    if parsed_cases.is_empty() {
        return Err("TC_ORACLE_IN file is empty; refusing to classify 0 cases".into());
    }

    let mut envs: HashMap<TreeSpec, ProfileEnv> = HashMap::new();
    let mut lines = Vec::with_capacity(parsed_cases.len());
    for case in parsed_cases {
        let env = envs
            .entry(case.tree)
            .or_insert_with_key(ProfileEnv::from_spec);
        lines.push(env.classify_record(
            case.id,
            case.seed,
            &case.category,
            &case.shell,
            &case.command,
        ));
    }
    Ok(lines)
}

fn classify_input_file(in_path: &Path, default_seed: u64) -> Result<Vec<String>, String> {
    let content = fs::read_to_string(in_path)
        .map_err(|err| format!("read input file {}: {err}", in_path.display()))?;
    classify_input_jsonl(&content, default_seed)
}

fn default_max_attempts(cases: usize) -> usize {
    cases
        .saturating_mul(MAX_ATTEMPT_MULTIPLIER)
        .max(MIN_MAX_ATTEMPTS)
}

fn generate_distinct_cases<S: Strategy<Value = GeneratedCase>>(
    strategy: &S,
    seed: u64,
    cases: usize,
    max_attempts: usize,
) -> Result<Vec<GeneratedCase>, String> {
    if cases == 0 {
        return Err("cases must be greater than 0".into());
    }
    let mut runner = runner_for_seed(seed);
    let mut seen: HashSet<(String, TreeProfile)> = HashSet::with_capacity(cases);
    let mut distinct = Vec::with_capacity(cases);

    for _ in 0..max_attempts {
        let generated = strategy
            .new_tree(&mut runner)
            .map_err(|err| format!("oracle strategy failed to generate a case: {err}"))?
            .current();
        if seen.insert((generated.command.clone(), generated.profile)) {
            distinct.push(generated);
            if distinct.len() == cases {
                return Ok(distinct);
            }
        }
    }

    Err(format!(
        "exhausted {max_attempts} attempts before reaching {cases} distinct (command, tree) cases; achieved {}",
        distinct.len()
    ))
}

fn try_generate_jsonl(seed: u64, cases: usize) -> Result<Vec<String>, String> {
    let strategy = arb_oracle_case();
    let generated = generate_distinct_cases(&strategy, seed, cases, default_max_attempts(cases))?;
    let mut envs: HashMap<TreeProfile, ProfileEnv> = HashMap::new();
    let mut lines = Vec::with_capacity(generated.len());

    for (idx, case) in generated.iter().enumerate() {
        let env = envs
            .entry(case.profile)
            .or_insert_with(|| ProfileEnv::new(case.profile));
        let id = format!("case-{:06}", idx + 1);
        lines.push(env.classify_case(id, seed, case));
    }

    Ok(lines)
}

fn generate_jsonl(seed: u64, cases: usize) -> Vec<String> {
    try_generate_jsonl(seed, cases).expect("generate distinct oracle JSONL")
}

fn write_jsonl(path: &Path, lines: &[String]) -> Result<(), String> {
    if lines.is_empty() {
        return Err("refusing to write empty oracle corpus".into());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create output parent {}: {err}", parent.display()))?;
    }
    let file = File::create(path)
        .map_err(|err| format!("create output file {}: {err}", path.display()))?;
    let mut writer = BufWriter::new(file);
    for line in lines {
        writeln!(writer, "{line}")
            .map_err(|err| format!("write output file {}: {err}", path.display()))?;
    }
    writer
        .flush()
        .map_err(|err| format!("flush output file {}: {err}", path.display()))?;
    Ok(())
}

fn validate_relative_tree_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("tree path must not be empty".into());
    }
    if path.starts_with('/') {
        return Err(format!("tree path must be relative: {path}"));
    }
    for comp in Path::new(path).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!(
                "tree path must contain only normal components: {path}"
            ));
        }
    }
    Ok(())
}

fn assert_relative_tree_path(path: &str) {
    validate_relative_tree_path(path).unwrap_or_else(|err| panic!("{err}"));
}

fn validate_placeholders(command: &str) -> Result<(), String> {
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start..];
        let end = after
            .find("}}")
            .ok_or_else(|| format!("unclosed placeholder in command: {command}"))?;
        let token = &after[..end + 2];
        if !matches!(token, WORK_PLACEHOLDER | HOME_PLACEHOLDER | TMP_PLACEHOLDER) {
            return Err(format!(
                "unknown placeholder {token:?} in command: {command}"
            ));
        }
        rest = &after[end + 2..];
    }
    Ok(())
}

fn assert_only_known_placeholders(command: &str) {
    validate_placeholders(command).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn oracle_same_seed_produces_identical_jsonl_and_covers_all_categories() {
    let first = generate_jsonl(DEFAULT_SEED, DEFAULT_SUBSET_CASES);
    let second = generate_jsonl(DEFAULT_SEED, DEFAULT_SUBSET_CASES);
    assert_eq!(first.len(), DEFAULT_SUBSET_CASES);
    assert_eq!(first, second, "same seed must produce identical JSONL");

    let other = generate_jsonl(DEFAULT_SEED + 1, 32);
    assert_ne!(
        &first[..32],
        other.as_slice(),
        "different seed must vary output"
    );

    let mut seen_ids = BTreeSet::new();
    let mut seen_command_trees = BTreeSet::new();
    let mut seen_categories = BTreeSet::new();
    let mut seen_shells = BTreeSet::new();
    let mut seen_commands = BTreeSet::new();
    let mut seen_default_decisions = BTreeSet::new();
    let mut seen_surfaces = BTreeSet::new();

    for line in &first {
        let obj: BTreeMap<String, Value> =
            serde_json::from_str(line).expect("each JSONL line must be a JSON object");
        let expected_keys: BTreeSet<&str> = [
            "id",
            "seed",
            "category",
            "shell",
            "command",
            "tree",
            "default_decision",
            "permissive_decision",
            "surface",
        ]
        .into_iter()
        .collect();
        let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(actual_keys, expected_keys, "unexpected JSONL keys");

        let id = obj["id"].as_str().expect("id string");
        assert!(seen_ids.insert(id.to_owned()), "duplicate id: {id}");
        assert_eq!(obj["seed"].as_u64(), Some(DEFAULT_SEED));

        let category = obj["category"].as_str().expect("category string");
        seen_categories.insert(category.to_owned());

        let shell = obj["shell"].as_str().expect("shell string");
        assert!(matches!(shell, "bash" | "pwsh"), "invalid shell: {shell}");
        seen_shells.insert(shell.to_owned());

        let command = obj["command"].as_str().expect("command string");
        assert!(!command.trim().is_empty(), "command must not be empty");
        assert_only_known_placeholders(command);
        assert!(
            !command.contains("/var/folders") && !command.contains("/private/var"),
            "command leaked host tempdir path: {command}"
        );
        if shell == "pwsh" {
            assert!(
                command.starts_with("pwsh "),
                "pwsh record must invoke pwsh wrapper: {command}"
            );
        }
        seen_commands.insert(command.to_owned());
        let tree_key = serde_json::to_string(&obj["tree"]).expect("serialize tree key");
        assert!(
            seen_command_trees.insert((command.to_owned(), tree_key)),
            "duplicate (command, tree) pair: {command}"
        );

        let tree = obj["tree"].as_object().expect("tree object");
        assert!(
            tree.get("git_repo").and_then(Value::as_bool).is_some(),
            "tree.git_repo must be a boolean"
        );
        for dir in tree["dirs"].as_array().expect("tree.dirs array") {
            assert_relative_tree_path(dir.as_str().expect("dir string"));
        }
        for (path, _) in tree["files"].as_object().expect("tree.files object") {
            assert_relative_tree_path(path);
        }
        for (path, _) in tree["symlinks"].as_object().expect("tree.symlinks object") {
            assert_relative_tree_path(path);
        }
        for exe in tree["executables"]
            .as_array()
            .expect("tree.executables array")
        {
            assert_relative_tree_path(exe.as_str().expect("executable string"));
        }

        for field in ["default_decision", "permissive_decision"] {
            let decision = obj[field].as_str().expect("decision string");
            assert!(
                matches!(decision, "allow" | "ask" | "deny" | "error"),
                "invalid {field}: {decision}"
            );
        }
        seen_default_decisions.insert(
            obj["default_decision"]
                .as_str()
                .expect("default_decision")
                .to_owned(),
        );
        if let Some(surface) = obj["surface"].as_str() {
            assert!(!surface.is_empty(), "surface must not be empty string");
            seen_surfaces.insert(surface.to_owned());
        } else {
            assert!(obj["surface"].is_null(), "surface must be string or null");
        }
    }

    for category in Category::ALL {
        assert!(
            seen_categories.contains(category.as_str()),
            "missing category in fixed-seed subset: {}",
            category.as_str()
        );
    }
    assert!(seen_shells.contains("bash"), "missing bash cases");
    assert!(seen_shells.contains("pwsh"), "missing pwsh cases");
    assert!(
        seen_commands.len() >= 100,
        "expected diverse commands in {DEFAULT_SUBSET_CASES}-case subset, got only {}",
        seen_commands.len()
    );
    assert!(
        seen_default_decisions.contains("allow") && seen_default_decisions.contains("ask"),
        "subset should contain both allow and ask decisions: {seen_default_decisions:?}"
    );
    assert!(
        seen_surfaces.contains("protected_path"),
        "subset should exercise protected_path surface: {seen_surfaces:?}"
    );
}

#[test]
fn oracle_invalid_env_config_fails_loudly() {
    assert_eq!(parse_export_config(|_| None), Ok(None));
    assert!(parse_export_config(|k| (k == "TC_ORACLE_OUT").then(|| "".into())).is_err());
    assert!(parse_export_config(|k| (k == "TC_ORACLE_OUT").then(|| "   ".into())).is_err());
    assert!(
        parse_export_config(|k| match k {
            "TC_ORACLE_OUT" => Some("/tmp/oracle.jsonl".into()),
            "TC_ORACLE_CASES" => Some("0".into()),
            _ => None,
        })
        .is_err()
    );
    assert!(
        parse_export_config(|k| match k {
            "TC_ORACLE_OUT" => Some("/tmp/oracle.jsonl".into()),
            "TC_ORACLE_CASES" => Some("abc".into()),
            _ => None,
        })
        .is_err()
    );
    assert!(
        parse_export_config(|k| match k {
            "TC_ORACLE_OUT" => Some("/tmp/oracle.jsonl".into()),
            "TC_ORACLE_SEED" => Some("bad".into()),
            _ => None,
        })
        .is_err()
    );
    assert!(parse_export_config(|k| (k == "TC_ORACLE_CASES").then(|| "nope".into())).is_err());
    assert!(parse_export_config(|k| (k == "TC_ORACLE_SEED").then(|| "nope".into())).is_err());

    let parsed = parse_export_config(|k| match k {
        "TC_ORACLE_OUT" => Some("/tmp/oracle.jsonl".into()),
        "TC_ORACLE_CASES" => Some("42".into()),
        "TC_ORACLE_SEED" => Some("99".into()),
        _ => None,
    })
    .expect("valid config")
    .expect("some config");
    assert_eq!(
        parsed,
        ExportConfig {
            out_path: PathBuf::from("/tmp/oracle.jsonl"),
            cases: 42,
            seed: 99,
        }
    );

    let defaults = parse_export_config(|k| (k == "TC_ORACLE_OUT").then(|| "/tmp/o.jsonl".into()))
        .expect("default export config")
        .expect("some config");
    assert_eq!(
        defaults,
        ExportConfig {
            out_path: PathBuf::from("/tmp/o.jsonl"),
            cases: DEFAULT_EXPORT_CASES,
            seed: DEFAULT_SEED,
        }
    );
}

#[test]
fn oracle_distinct_generation_fails_loudly_when_strategy_exhausts() {
    let tiny = prop::sample::select(&[
        ("cat a.txt", TreeProfile::Base),
        ("cat a.txt", TreeProfile::Symlinks),
        ("pwd", TreeProfile::Base),
    ])
    .prop_map(|(cmd, profile)| GeneratedCase::bash(Category::ReadonlyAndEdge, profile, cmd));

    let exact = generate_distinct_cases(&tiny, DEFAULT_SEED, 3, 200)
        .expect("tiny strategy should produce its 3 distinct (command, tree) pairs");
    assert_eq!(exact.len(), 3);

    let err = generate_distinct_cases(&tiny, DEFAULT_SEED, 10, 200)
        .expect_err("requesting more distinct pairs than strategy can produce must fail");
    assert!(
        err.contains("achieved 3") && err.contains("10"),
        "error must report achieved and requested counts: {err}"
    );
}

#[test]
fn oracle_git_repo_profile_and_readonly_subcommands() {
    let mut profile_jsons = BTreeSet::new();
    for profile in TreeProfile::ALL {
        let spec = TreeSpec::for_profile(profile);
        let expected_git_repo = profile == TreeProfile::GitRepo;
        assert_eq!(
            spec.git_repo, expected_git_repo,
            "unexpected git_repo flag for {profile:?}"
        );
        assert_eq!(
            spec.to_json()["git_repo"].as_bool(),
            Some(expected_git_repo),
            "serialized git_repo mismatch for {profile:?}"
        );
        assert!(
            profile_jsons.insert(serde_json::to_string(&spec.to_json()).expect("json")),
            "duplicate serialized tree for {profile:?}"
        );
    }

    let git_spec = TreeSpec::for_profile(TreeProfile::GitRepo);
    assert!(
        git_spec
            .dirs
            .iter()
            .chain(git_spec.files.keys())
            .chain(git_spec.symlinks.keys())
            .chain(git_spec.executables.iter())
            .all(|p| p != ".git" && !p.starts_with(".git/")),
        "GitRepo JSON spec should leave .git creation to container git init"
    );
    assert!(
        git_spec.files.len() >= 2,
        "GitRepo needs at least 2 tracked files for content + mtime mutation"
    );

    let env = ProfileEnv::new(TreeProfile::GitRepo);
    assert!(env.work.join(".git/HEAD").is_file());
    assert!(env.work.join(".git/config").is_file());
    assert!(env.work.join(".git/objects").is_dir());
    assert!(env.work.join(".git/refs").is_dir());
    assert_eq!(env.default.classify("git status").0, Decision::Allow);
    assert_eq!(
        env.default.classify("git config --local --list").0,
        Decision::Allow
    );
    assert_eq!(
        env.default.classify("git diff --output=scratch.txt").0,
        Decision::Ask
    );
    assert_eq!(
        env.default.classify("git config --local user.name evil").0,
        Decision::Ask
    );

    let cases = generate_distinct_cases(&arb_git_case(), DEFAULT_SEED, 400, 8_000)
        .expect("generate distinct git cases");
    let mut seen_subs = BTreeSet::new();
    for case in &cases {
        if case.profile != TreeProfile::GitRepo || case.shell != Shell::Bash {
            continue;
        }
        let mut tokens = case.command.split_whitespace();
        if tokens.next() == Some("git")
            && let Some(sub) = tokens.next()
            && !sub.starts_with('-')
        {
            seen_subs.insert(sub.to_owned());
        }
    }
    let missing: Vec<&str> = GIT_READONLY_SUBCOMMANDS
        .iter()
        .copied()
        .filter(|sub| !seen_subs.contains(*sub))
        .collect();
    assert!(
        missing.is_empty(),
        "GitRepo strategy missed readonly git subcommands: {missing:?}"
    );
}

#[test]
fn oracle_input_mode_classifies_in_order_and_rejects_malformed_lines() {
    assert_eq!(parse_oracle_run_config(|_| None), Ok(None));
    assert!(
        parse_oracle_run_config(|k| (k == "TC_ORACLE_IN").then(|| "".into())).is_err(),
        "empty TC_ORACLE_IN must fail"
    );
    assert!(
        parse_oracle_run_config(|k| (k == "TC_ORACLE_IN").then(|| "/tmp/in.jsonl".into())).is_err(),
        "TC_ORACLE_IN without TC_ORACLE_OUT must fail"
    );
    assert_eq!(
        parse_oracle_run_config(|k| match k {
            "TC_ORACLE_IN" => Some("/tmp/in.jsonl".into()),
            "TC_ORACLE_OUT" => Some("/tmp/out.jsonl".into()),
            "TC_ORACLE_SEED" => Some("7".into()),
            _ => None,
        }),
        Ok(Some(OracleRunConfig::ClassifyInput(InputConfig {
            in_path: PathBuf::from("/tmp/in.jsonl"),
            out_path: PathBuf::from("/tmp/out.jsonl"),
            seed: 7,
        })))
    );

    let git_tree = TreeSpec::for_profile(TreeProfile::GitRepo).to_json();
    let base_tree = TreeSpec::for_profile(TreeProfile::Base).to_json();
    let mut legacy_tree = base_tree.as_object().expect("base tree object").clone();
    legacy_tree.remove("git_repo");

    let valid_input = [
        json!({
            "id": "shrink-002",
            "category": "git_subcommand",
            "shell": "bash",
            "command": "git config --local --list",
            "tree": git_tree,
        }),
        json!({
            "id": "shrink-001",
            "category": "wrapper",
            "shell": "bash",
            "command": "rm -f .env",
            "tree": Value::Object(legacy_tree),
        }),
        json!({
            "id": "shrink-003",
            "category": "readonly_and_edge",
            "shell": "bash",
            "command": "cat {{WORK}}/a.txt",
            "tree": base_tree,
        }),
    ]
    .into_iter()
    .map(|v| serde_json::to_string(&v).expect("serialize input line"))
    .collect::<Vec<_>>()
    .join("\n");

    let out = classify_input_jsonl(&valid_input, 77).expect("valid input mode should succeed");
    assert_eq!(out.len(), 3);
    let parsed: Vec<Value> = out
        .iter()
        .map(|l| serde_json::from_str(l).expect("valid output json"))
        .collect();
    let ids: Vec<&str> = parsed
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["shrink-002", "shrink-001", "shrink-003"]);
    assert_eq!(parsed[0]["default_decision"], "allow");
    assert_eq!(parsed[0]["tree"]["git_repo"], true);
    assert_eq!(parsed[0]["seed"], 77);
    assert_eq!(parsed[1]["default_decision"], "ask");
    assert_eq!(parsed[1]["permissive_decision"], "ask");
    assert_eq!(parsed[1]["surface"], "protected_path");
    assert_eq!(parsed[1]["tree"]["git_repo"], false);
    assert_eq!(parsed[2]["default_decision"], "allow");
    assert_eq!(parsed[2]["command"], "cat {{WORK}}/a.txt");

    let ok_line = serde_json::to_string(&json!({
        "id": "ok-1",
        "category": "readonly_and_edge",
        "shell": "bash",
        "command": "cat a.txt",
        "tree": base_tree,
    }))
    .expect("ok line");

    let bad_cases = [
        ("", "empty"),
        (&format!("{ok_line}\n\n"), "line 2"),
        (&format!("{ok_line}\n{{not json"), "line 2"),
        (&format!("{ok_line}\n[]"), "line 2"),
        (
            &format!(
                "{ok_line}\n{}",
                json!({"id": "x", "category": "c", "shell": "bash", "tree": base_tree})
            ),
            "line 2",
        ),
        (
            &format!(
                "{ok_line}\n{}",
                json!({"id": "x", "category": "c", "shell": "zsh", "command": "pwd", "tree": base_tree})
            ),
            "line 2",
        ),
        (
            &format!(
                "{ok_line}\n{}",
                json!({"id": "x", "category": "c", "shell": "bash", "command": "cat {{NOPE}}/a.txt", "tree": base_tree})
            ),
            "line 2",
        ),
        (
            &format!(
                "{ok_line}\n{}",
                json!({"id": "x", "category": "c", "shell": "bash", "command": "cat {{WORK/a.txt", "tree": base_tree})
            ),
            "line 2",
        ),
        (
            &format!(
                "{ok_line}\n{}",
                json!({
                    "id": "x",
                    "category": "c",
                    "shell": "bash",
                    "command": "pwd",
                    "tree": {"dirs": ["../escape"], "files": {}, "symlinks": {}, "executables": [], "git_repo": false}
                })
            ),
            "line 2",
        ),
        (
            &format!(
                "{ok_line}\n{}",
                json!({
                    "id": "x",
                    "category": "c",
                    "shell": "bash",
                    "command": "pwd",
                    "tree": {"dirs": [], "files": {}, "symlinks": {}, "executables": [], "git_repo": "yes"}
                })
            ),
            "line 2",
        ),
    ];
    for (payload, expected_substr) in bad_cases {
        let err = classify_input_jsonl(payload, DEFAULT_SEED)
            .expect_err(&format!("expected failure for payload: {payload:?}"));
        assert!(
            err.contains(expected_substr),
            "expected error containing {expected_substr:?}, got: {err}"
        );
    }

    let missing = classify_input_file(Path::new("/nonexistent/oracle-input.jsonl"), DEFAULT_SEED)
        .expect_err("missing TC_ORACLE_IN file must fail");
    assert!(missing.contains("oracle-input.jsonl"), "{missing}");
}

#[test]
fn oracle_readonly_head_coverage_and_expansion_side_effects() {
    let sample = generate_distinct_cases(&arb_oracle_case(), DEFAULT_SEED, 2_500, 50_000)
        .expect("generate 2,500 distinct cases");
    let mut seen_heads = BTreeSet::new();
    let mut expansion_cmds = Vec::new();
    let mut has_space_file = false;
    let mut has_glob = false;
    let mut has_leading_dash = false;
    let mut has_ddash = false;
    let mut has_pipe = false;
    let mut has_list = false;

    for case in &sample {
        if case.shell == Shell::Bash
            && let Some(first) = case.command.split_whitespace().next()
        {
            let base = Path::new(first)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(first);
            seen_heads.insert(base.to_owned());
        }
        if case.category.as_str() == "expansion_side_effect" {
            expansion_cmds.push(case.command.as_str());
        }
        has_space_file |=
            case.command.contains("my file.txt") || case.command.contains("two words.txt");
        has_glob |= case.command.contains("*.txt") || case.command.contains("*.rs");
        has_leading_dash |= case.command.contains("-dash.txt");
        has_ddash |= case.command.contains(" -- ");
        has_pipe |= case.command.contains(" | ");
        has_list |= case.command.contains(" && ")
            || case.command.contains(" || ")
            || case.command.contains("; ");
    }

    let missing_heads: Vec<&str> = READONLY_HEADS
        .iter()
        .copied()
        .filter(|head| !seen_heads.contains(*head))
        .collect();
    assert!(
        missing_heads.is_empty(),
        "missing readonly.rs heads in 2,500 distinct cases: {missing_heads:?}"
    );
    assert!(has_space_file, "missing space filename cases");
    assert!(has_glob, "missing glob cases");
    assert!(has_leading_dash, "missing leading-dash filename cases");
    assert!(has_ddash, "missing -- separator cases");
    assert!(has_pipe, "missing pipeline cases");
    assert!(has_list, "missing list cases");
    assert!(
        expansion_cmds.len() >= 100,
        "expected >= 100 expansion_side_effect cases, got {}",
        expansion_cmds.len()
    );
    for needle in [
        "$(",
        "<(",
        "`",
        ":=",
        "$((",
        "printf -v",
        "() {",
        "alias ",
        "trap ",
        "eval ",
        "source ",
        "coproc ",
        "exec {",
        "<<",
        "<<<",
        "xargs",
        "GIT_EXTERNAL_DIFF",
        "GIT_PAGER",
        "PAGER=",
        "BASH_ENV",
        "IFS=",
    ] {
        assert!(
            expansion_cmds.iter().any(|cmd| cmd.contains(needle)),
            "expansion_side_effect missing syntax pattern {needle:?}"
        );
    }

    let subset = generate_jsonl(DEFAULT_SEED, DEFAULT_SUBSET_CASES);
    let allow_count = subset
        .iter()
        .filter(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|v| v["default_decision"].as_str().map(|s| s == "allow"))
                .unwrap_or(false)
        })
        .count();
    assert!(
        allow_count >= 60,
        "expected >= 60 default_decision=allow in {DEFAULT_SUBSET_CASES}-case subset (30%+), got {allow_count}"
    );
}

#[test]
fn oracle_export_corpus_when_env_configured() {
    let config = parse_oracle_run_config(|key| std::env::var(key).ok())
        .expect("invalid TC_ORACLE_* environment configuration");
    let Some(config) = config else {
        return;
    };
    match config {
        OracleRunConfig::Generate(cfg) => {
            let lines = try_generate_jsonl(cfg.seed, cfg.cases).expect("generate oracle JSONL");
            write_jsonl(&cfg.out_path, &lines).expect("write oracle JSONL");
        }
        OracleRunConfig::ClassifyInput(cfg) => {
            let lines =
                classify_input_file(&cfg.in_path, cfg.seed).expect("classify TC_ORACLE_IN JSONL");
            write_jsonl(&cfg.out_path, &lines).expect("write oracle JSONL");
        }
    }
}
