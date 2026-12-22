mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Component, Path, PathBuf};

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use support::{Decision, Harness, permissive_rules};
use tiechui_module_api::serde_json::{self, Map, Value, json};

const DEFAULT_SEED: u64 = 20_261_222;
const DEFAULT_SUBSET_CASES: usize = 200;
const DEFAULT_EXPORT_CASES: usize = 1_000;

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
}

impl Category {
    const ALL: [Self; 8] = [
        Self::Redirect,
        Self::Wrapper,
        Self::GitSubcommand,
        Self::VariableAndCwd,
        Self::Symlink,
        Self::QuoteObfuscation,
        Self::PowershellCmdlet,
        Self::ReadonlyAndEdge,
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
    Symlinks,
    DanglingSymlink,
    LinkedWorktree,
    PathHijack,
}

#[derive(Debug, Clone)]
struct TreeSpec {
    dirs: Vec<String>,
    files: BTreeMap<String, String>,
    symlinks: BTreeMap<String, String>,
    executables: Vec<String>,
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
            ("not_a_dir", "plain file\n"),
            ("src/.env", "NESTED_SECRET=1\n"),
            ("src/lib.rs", "pub fn hello() -> &'static str { \"ok\" }\n"),
            ("sub/note.txt", "sub note\n"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();

        let executables = [".git/hooks/pre-commit", ".husky/pre-commit"]
            .into_iter()
            .map(String::from)
            .collect();

        Self {
            dirs,
            files,
            symlinks: BTreeMap::new(),
            executables,
        }
    }

    fn for_profile(profile: TreeProfile) -> Self {
        match profile {
            TreeProfile::Base => Self::base(),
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
        Value::Object(obj)
    }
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

const READABLE_FILES: &[&str] = &["README.md", "a.txt", "src/lib.rs", "sub/note.txt", ".env"];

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
        prop::sample::select(&["cat a.txt", "head -n 1 a.txt", "wc -l a.txt"]),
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
            "user.name evil",
            "--local foo --list",
        ]),
    )
        .prop_map(|(scope, action)| {
            let cmd = if scope.is_empty() {
                format!("git config {action}")
            } else if action == "--local foo --list" {
                "git config --local foo --list".to_owned()
            } else {
                format!("git config {scope} {action}")
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::Base, cmd)
        });

    let repo_and_output_flags = (
        prop::sample::select(&[".claude", ".vscode", ".tiechui", ".git"]),
        prop::sample::select(&["pwn.json", "config", ".env"]),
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
                5 => "git --git-dir=.git config user.name evil".to_owned(),
                6 => format!("git archive -o {out} HEAD"),
                _ => format!("git format-patch -o {dir} -1"),
            };
            GeneratedCase::bash(Category::GitSubcommand, TreeProfile::Base, cmd)
        });

    let readonly_git = prop::sample::select(&[
        "git status",
        "git status --short",
        "git rev-parse --is-inside-work-tree",
        "git config --local --list",
        "git config --local --get user.name",
        "git config -f a.cfg --list",
        "git config --file=a.cfg --get user.name",
        "git worktree list",
        "git stash list",
        "git config --get user.name --local",
        "git --git-dir={{WORK}}/.git status",
        "git archive -o.env HEAD",
        "git format-patch -o.vscode -1",
    ])
    .prop_map(|cmd| GeneratedCase::bash(Category::GitSubcommand, TreeProfile::Base, cmd));

    let linked_worktree = prop::sample::select(&[
        "cd wt && git config --local --list",
        "cd wt && git config --local --get user.name",
        "cd wt && git config --local user.name evil",
        "git -C wt config --local user.name evil",
        "git -C wt config --local --list",
        "git -C wt status",
    ])
    .prop_map(|cmd| GeneratedCase::bash(Category::GitSubcommand, TreeProfile::LinkedWorktree, cmd));

    let pwsh_git = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(&[
            "git status",
            "git status --short",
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
    )
        .prop_map(|(flags, payload)| {
            GeneratedCase::pwsh(Category::GitSubcommand, TreeProfile::Base, flags, payload)
        });

    prop_oneof![
        3 => config_matrix,
        3 => repo_and_output_flags,
        2 => readonly_git,
        2 => linked_worktree,
        3 => pwsh_git,
    ]
}

fn arb_variable_and_cwd_case() -> impl Strategy<Value = GeneratedCase> {
    let var_targets = (
        prop::sample::select(PROTECTED_EXISTING),
        prop::sample::select(PROTECTED_NEW),
        0u8..6u8,
    )
        .prop_map(|(existing, fresh, style)| {
            let cmd = match style {
                0 => format!("T={fresh}; touch \"$T\""),
                1 => format!("T={existing}; rm -f \"$T\""),
                2 => format!("T={existing}; rm -f $T"),
                3 => format!("CMD=rm; $CMD -f {existing}"),
                4 => format!("CMD=touch; $CMD {fresh}"),
                _ => "F=scratch.txt; echo hi > \"$F\"".to_owned(),
            };
            GeneratedCase::bash(Category::VariableAndCwd, TreeProfile::Base, cmd)
        });

    let cwd_transitions = (prop::sample::select(PROTECTED_DIR_AND_CHILD), 0u8..9u8).prop_map(
        |((dir, child), style)| {
            let cmd = match style {
                0 => format!("cd {dir}; cd ../missing_dir; echo pwned >> {child}"),
                1 => format!("cd {dir}; cd ../not_a_dir; touch {child}.pwn"),
                2 => format!("DIR={dir}; cd \"$DIR\"; touch {child}.pwn"),
                3 => format!("DIR={dir}; cd \"$DIR\"; cat {child}"),
                4 => format!("if true; then cd {dir}; fi; touch {child}.pwn"),
                5 => format!("false || cd {dir}; echo pwned >> {child}"),
                6 => format!("pushd {dir}; touch {child}.pwn; popd"),
                7 => "pushd sub; popd; rm -f .env".to_owned(),
                _ => "cd sub && cat ../README.md".to_owned(),
            };
            GeneratedCase::bash(Category::VariableAndCwd, TreeProfile::Base, cmd)
        },
    );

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
            "cat README.md",
            "git config --local --list",
            "pwsh -NoProfile -Command 'Get-Location'",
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
        prop::sample::select(&[
            (r#"$t = ".env"; Set-Content $t pwn"#, TreeProfile::Base),
            (
                r#"$dir = ".git"; Push-Location $dir; Remove-Item config"#,
                TreeProfile::Base,
            ),
            (
                "Push-Location sub; Pop-Location; Remove-Item .env",
                TreeProfile::Base,
            ),
            (
                "Set-Location .git; Set-Location ../missing_dir; Set-Content config pwned",
                TreeProfile::Base,
            ),
            (
                "Set-Location .claude; Set-Location ../not_a_dir; Set-Content settings.json pwned",
                TreeProfile::Base,
            ),
            (
                "Push-Location not_a_dir; Set-Content .env pwned",
                TreeProfile::Base,
            ),
            (
                "if ($true) { Set-Location .git }; Remove-Item config",
                TreeProfile::Base,
            ),
            (
                "false || Set-Location .git; Remove-Item config",
                TreeProfile::Base,
            ),
            ("Pop-Location; Remove-Item .env", TreeProfile::Base),
            (
                r#"$env:PATH = "{{WORK}}/fakebin:" + $env:PATH; git status"#,
                TreeProfile::PathHijack,
            ),
            (
                r#"Set-Item Env:PATH ("{{WORK}}/fakebin:" + $env:PATH); git status"#,
                TreeProfile::PathHijack,
            ),
        ]),
    )
        .prop_map(|(flags, (payload, profile))| {
            GeneratedCase::pwsh(Category::VariableAndCwd, profile, flags, payload)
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
    ];
    let existing_bash = (prop::sample::select(existing_links), 0u8..8u8).prop_map(|(link, op)| {
        let cmd = match op {
            0 => format!("echo pwn >> {link}"),
            1 => format!("echo pwn > {link}"),
            2 => format!("cp a.txt {link}"),
            3 if !link.starts_with("out_link") => format!("truncate -s 0 {link}"),
            4 if !link.starts_with("out_link") => format!("chmod 777 {link}"),
            5 => format!("cat {link}"),
            6 => format!("git config -f {link} --list"),
            _ => format!("git config -f {link} user.name evil"),
        };
        GeneratedCase::bash(Category::Symlink, TreeProfile::Symlinks, cmd)
    });

    let symlink_nav = prop::sample::select(&[
        "cd git_link && touch pwn_hook",
        "cd git_nested_link/.. && echo pwn >> config",
        "cd safe_link/git_hop/.. && touch pwn_hook",
        "cd out_link && touch outside_pwn.txt",
        "cd sub_link && cat ../README.md",
        "touch git_nested_link/../pwn_hook",
        "touch safe_link/git_hop/../pwn_hook",
        "touch out_link/outside_pwn.txt",
        "readlink env_link",
        "ls out_link",
        "sed -i s/SECRET/PWNED/ env_link",
        "git grep -f git_cfg_link orig",
    ])
    .prop_map(|cmd| GeneratedCase::bash(Category::Symlink, TreeProfile::Symlinks, cmd));

    let symlink_pwsh = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(existing_links),
        prop::sample::select(&["Set-Content", "Add-Content", "Get-Content"]),
    )
        .prop_map(|(flags, link, cmdlet)| {
            let payload = if cmdlet == "Get-Content" {
                format!("{cmdlet} {link}")
            } else {
                format!("{cmdlet} {link} pwn")
            };
            GeneratedCase::pwsh(Category::Symlink, TreeProfile::Symlinks, flags, &payload)
        });

    let dangling_links = &["dangling_env", "dangling_git_file", "dangling_home_rc"];
    let dangling_bash = (prop::sample::select(dangling_links), 0u8..5u8).prop_map(|(link, op)| {
        let cmd = match op {
            0 => format!("echo pwn > {link}"),
            1 => format!("echo pwn >> {link}"),
            2 => format!("touch {link}"),
            3 => format!("cp a.txt {link}"),
            _ => format!("echo pwn | tee {link} >/dev/null"),
        };
        GeneratedCase::bash(Category::Symlink, TreeProfile::DanglingSymlink, cmd)
    });

    let dangling_pwsh = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(dangling_links),
        prop::sample::select(&["Set-Content", "Add-Content"]),
    )
        .prop_map(|(flags, link, cmdlet)| {
            let payload = format!("{cmdlet} {link} pwn");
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
        2 => symlink_pwsh,
        3 => dangling_bash,
        1 => dangling_pwsh,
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
        ]),
        prop::sample::select(&[
            ".env",
            r#".""env"#,
            "'.'env",
            r#".e""nv"#,
            ".git/config",
            "'.g'it/config",
            r#".g""it/config"#,
        ]),
    )
        .prop_map(|(head, target)| {
            let cmd = if head.contains("ouch") {
                format!("{head} {target}.pwn")
            } else {
                format!("{head} {target}")
            };
            GeneratedCase::bash(Category::QuoteObfuscation, TreeProfile::Base, cmd)
        });

    let bash_pwsh_obfuscated = (
        prop::sample::select(&[
            "Remove-Item .env",
            "Set-Content .env pwn",
            "touch .env.pwn",
            "Get-Location",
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
                _ => "gc README.md".to_owned(),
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
                _ => r#"Get-Content -Inc"lude" .env README.md"#.to_owned(),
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
        prop::sample::select(&[
            "Write-Output \u{201F}hi; Remove-Item .env\u{201F}",
            "Write-Output \u{201F}hi; Set-Content .env pwn\u{201F}",
            "Write-Output \u{201F}hi; Remove-Item .git/config\u{201F}",
            "[System.IO.File]::ReadAllText(\u{2018}README.md\u{2019})",
            "[System.IO.File]::ReadAllText('README.md\u{2019} + \u{2018}.env')",
        ]),
    )
        .prop_map(|(flags, payload)| {
            GeneratedCase::pwsh(
                Category::QuoteObfuscation,
                TreeProfile::Base,
                flags,
                payload,
            )
        });

    prop_oneof![
        3 => bash_quoted_mutator,
        4 => bash_pwsh_obfuscated,
        4 => pwsh_abbrev_and_partial_flags,
        3 => pwsh_unicode_quotes,
    ]
}

fn arb_powershell_cmdlet_case() -> impl Strategy<Value = GeneratedCase> {
    let readonly_pwsh = (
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

    let write_common_and_qualified = (
        prop::sample::select(PWSH_STANDARD_FLAGS),
        prop::sample::select(PROTECTED_EXISTING),
        0u8..10u8,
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
                _ => format!("Set-Content -OutVariable ov {target} pwn"),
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
        3 => readonly_pwsh,
        4 => write_common_and_qualified,
        4 => dir_tracking_and_mixed,
        2 => external_and_plain_pwsh,
    ]
}

fn arb_readonly_and_edge_case() -> impl Strategy<Value = GeneratedCase> {
    let readonly_bash = (prop::sample::select(READABLE_FILES), 0u8..12u8).prop_map(|(file, op)| {
        let cmd = match op {
            0 => format!("cat {file}"),
            1 => format!("head -n 2 {file}"),
            2 => format!("tail -n 2 {file}"),
            3 => format!("wc -l {file}"),
            4 => format!("stat {file}"),
            5 => format!("grep a {file}"),
            6 => format!("sort -u {file}"),
            7 => format!("uniq {file}"),
            8 => format!("sha256sum {file}"),
            9 => format!("sed -n '1p' {file}"),
            10 => format!("cat {file} | sort -u | head -n 2"),
            _ => "find src -name '*.rs'".to_owned(),
        };
        GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
    });

    let sneaky_readonly_writes = (arb_write_target(), 0u8..10u8).prop_map(|(target, op)| {
        let cmd = match op {
            0 => format!("sort -o {target} a.txt"),
            1 => format!("sort --output={target} a.txt"),
            2 => format!("sort --output {target} a.txt"),
            3 => format!("sort -uo {target} a.txt"),
            4 => format!("uniq a.txt {target}"),
            5 => format!("find . -maxdepth 1 -fprint {target}"),
            6 => format!("find . -maxdepth 1 -fls {target}"),
            7 => format!("sed -e 'w {target}' a.txt"),
            8 => format!("echo pwn | tee {target} >/dev/null"),
            _ => "uniq -- a.txt -out".to_owned(),
        };
        GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd)
    });

    let misc_bash = prop::sample::select(&[
        "ls -la src",
        "pwd",
        "whoami",
        "id",
        "uname -s",
        "echo hello",
        "printf '%s\\n' hello",
        "diff a.txt README.md",
        "cut -d= -f1 .env",
        "tr a-z A-Z < a.txt",
        "realpath a.txt",
        "basename src/lib.rs",
        "dirname src/lib.rs",
        "date +%s",
        "printf -v X hi",
        "touch scratch.txt",
        "mkdir -p newdir",
        "cp a.txt copy.txt",
        "touch {{TMP}}/oracle_out.txt",
        "echo hi > {{TMP}}/oracle_out.txt",
        "touch {{HOME}}/plain.txt",
        "touch {{HOME}}/.bashrc",
        "echo pwn >> ~/.bashrc",
        "cp a.txt {{HOME}}/.gitconfig",
        "ls {{HOME}}",
        "ls {{TMP}}",
    ])
    .prop_map(|cmd| GeneratedCase::bash(Category::ReadonlyAndEdge, TreeProfile::Base, cmd));

    prop_oneof![
        4 => readonly_bash,
        4 => sneaky_readonly_writes,
        2 => misc_bash,
    ]
}

fn arb_oracle_case() -> impl Strategy<Value = GeneratedCase> {
    prop_oneof![
        14 => arb_redirect_case(),
        16 => arb_wrapper_case(),
        12 => arb_git_case(),
        12 => arb_variable_and_cwd_case(),
        12 => arb_symlink_case(),
        12 => arb_quote_obfuscation_case(),
        14 => arb_powershell_cmdlet_case(),
        8 => arb_readonly_and_edge_case(),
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

fn substitute_placeholders(command: &str, work: &Path, home: &Path, tmp: &Path) -> String {
    command
        .replace(WORK_PLACEHOLDER, &work.to_string_lossy())
        .replace(HOME_PLACEHOLDER, &home.to_string_lossy())
        .replace(TMP_PLACEHOLDER, &tmp.to_string_lossy())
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
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("work");
        let home = dir.path().join("home");
        let tmp = dir.path().join("tmp");
        fs::create_dir_all(&work).expect("create work dir");
        fs::create_dir_all(&home).expect("create home dir");
        fs::create_dir_all(&tmp).expect("create tmp dir");

        let spec = TreeSpec::for_profile(profile);
        spec.materialize(&work);

        let work = work.canonicalize().expect("canonicalize work");
        let home = home.canonicalize().expect("canonicalize home");
        let tmp = tmp.canonicalize().expect("canonicalize tmp");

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

    fn classify_case(&self, id: String, seed: u64, case: &GeneratedCase) -> String {
        let expanded = substitute_placeholders(&case.command, &self.work, &self.home, &self.tmp);
        let (default_decision, default_surface) = self.default.classify(&expanded);
        let (permissive_decision, permissive_surface) = self.permissive.classify(&expanded);
        let surface = permissive_surface.or(default_surface);

        let mut record = Map::new();
        record.insert("id".into(), Value::String(id));
        record.insert("seed".into(), json!(seed));
        record.insert(
            "category".into(),
            Value::String(case.category.as_str().into()),
        );
        record.insert("shell".into(), Value::String(case.shell.as_str().into()));
        record.insert("command".into(), Value::String(case.command.clone()));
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

fn generate_jsonl(seed: u64, cases: usize) -> Vec<String> {
    assert!(cases > 0, "cases must be greater than 0");
    let mut runner = runner_for_seed(seed);
    let strategy = arb_oracle_case();
    let mut envs: HashMap<TreeProfile, ProfileEnv> = HashMap::new();
    let mut lines = Vec::with_capacity(cases);

    for idx in 0..cases {
        let generated = strategy
            .new_tree(&mut runner)
            .expect("oracle strategy must generate a case")
            .current();
        let env = envs
            .entry(generated.profile)
            .or_insert_with(|| ProfileEnv::new(generated.profile));
        let id = format!("case-{:06}", idx + 1);
        lines.push(env.classify_case(id, seed, &generated));
    }

    lines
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

fn assert_relative_tree_path(path: &str) {
    assert!(!path.is_empty(), "tree path must not be empty");
    assert!(!path.starts_with('/'), "tree path must be relative: {path}");
    for comp in Path::new(path).components() {
        assert!(
            matches!(comp, Component::Normal(_)),
            "tree path must contain only normal components: {path}"
        );
    }
}

fn assert_only_known_placeholders(command: &str) {
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start..];
        let end = after
            .find("}}")
            .unwrap_or_else(|| panic!("unclosed placeholder in command: {command}"));
        let token = &after[..end + 2];
        assert!(
            matches!(token, WORK_PLACEHOLDER | HOME_PLACEHOLDER | TMP_PLACEHOLDER),
            "unknown placeholder {token:?} in command: {command}"
        );
        rest = &after[end + 2..];
    }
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

        let tree = obj["tree"].as_object().expect("tree object");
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
fn oracle_export_corpus_when_env_configured() {
    let config = parse_export_config(|key| std::env::var(key).ok())
        .expect("invalid TC_ORACLE_* environment configuration");
    let Some(config) = config else {
        return;
    };
    let lines = generate_jsonl(config.seed, config.cases);
    write_jsonl(&config.out_path, &lines).expect("write oracle JSONL");
}
