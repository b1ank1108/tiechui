mod support;

use proptest::prelude::*;
use support::{Decision, Harness, permissive_rules};
use tiechui_module_api::{PermissionAction, PermissionRule};
use tiechui_module_permissions::is_safe_for_session_allow;

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn eval_config() -> ProptestConfig {
    ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

struct ProptestHarness {
    _dir: tempfile::TempDir,
    inner: Harness,
}

impl ProptestHarness {
    fn new(rules: Option<Vec<PermissionRule>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().join("work");
        let home = dir.path().join("home");
        std::fs::create_dir_all(cwd.join(".git/hooks")).expect("create .git/hooks");
        std::fs::create_dir_all(cwd.join(".tiechui")).expect("create .tiechui");
        std::fs::create_dir_all(&home).expect("create home");
        let inner = Harness::in_roots(cwd, home, rules);
        Self { _dir: dir, inner }
    }

    fn classify(&self, command: &str) -> (Decision, Option<String>) {
        self.inner.classify(command)
    }
}

#[derive(Debug, Clone, Copy)]
enum Wrapper {
    Prefix(&'static str),
    EnvSplitShort,
    EnvSplitClustered,
    EnvSplitLong,
    ShellDashC(&'static str),
    PwshCommand,
}

const PREFIX_WRAPPERS: &[&str] = &[
    "timeout -s KILL 5",
    "timeout -sKILL 5",
    "timeout -k 1 5",
    "timeout -k1 5",
    "timeout -k 1 -s TERM 10",
    "timeout -fvs KILL 5",
    "timeout -fvk 1 5",
    "timeout --signal=KILL --kill-after=2 5",
    "timeout --signal KILL --kill-after 2 5",
    "timeout -v 5",
    "timeout -s KILL -- 5",
    "timeout -- 5",
    "stdbuf -o L",
    "stdbuf -oL",
    "stdbuf -i 0 -o L -e 0",
    "stdbuf -i0 -oL -e0",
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
    "env -a fake",
    "env -- FOO=1",
    "sudo -u root",
    "sudo -uroot",
    "sudo --user root",
    "sudo --user=root",
    "sudo -g wheel -u root",
    "sudo -nEu root",
    "sudo -u root -n",
    "sudo -E",
    "sudo --preserve-env=FOO -u root",
    "sudo -D . -u root",
    "sudo -u root FOO=1",
    "sudo -u root --",
    "nice -n 5",
    "nice -n5",
    "nice -5",
    "nice --adjustment=10",
    "nice --adjustment 10",
    "nice --",
    "nohup",
    "nohup --",
    "time",
    "time -p",
    "time --portability",
    "time -f '%e'",
    "setsid",
    "setsid -w",
    "setsid --wait",
    "setsid --",
    "command",
    "command -p",
    "command --",
    "exec",
    "exec -a fake",
    "exec -c",
    "exec -la fake",
    "exec --",
    "/usr/bin/timeout -s KILL 5",
    "/usr/bin/env -u X",
    "/usr/bin/sudo -u root",
];

const SESSION_ONLY_PREFIX_WRAPPERS: &[&str] = &[
    "doas -u root",
    "doas -n",
    "builtin",
    "'env' -u X",
    "\"timeout\" -s KILL 5",
    "s\\udo -u root",
];

const PROTECTED_TARGETS: &[&str] = &[
    ".env",
    ".env.local",
    ".git/config",
    ".git/hooks/pre-commit",
    ".gitconfig",
    ".bashrc",
    ".tiechui/config.toml",
    ".claude/settings.json",
];

const PROTECTED_SIMPLE_MUTATORS: &[&str] = &[
    "touch {T}",
    "rm {T}",
    "rm -f {T}",
    "chmod 777 {T}",
    "truncate -s 0 {T}",
    "tee {T}",
    "cp a.txt {T}",
    "mv a.txt {T}",
    "dd if=a.txt of={T}",
    "sed -i s/a/b/ {T}",
];

const PROTECTED_SHELL_MUTATORS: &[&str] = &[
    "echo x > {T}",
    "echo x >> {T}",
    "git config --local user.name evil",
];

const DANGEROUS_SIMPLE_COMMANDS: &[&str] = &[
    "rm foo.txt",
    "rm -rf build",
    "rm .env",
    "touch .env",
    "chmod 777 .git/config",
    "tee .bashrc",
    "sh -c 'rm .env'",
    "bash -ec 'touch .git/config'",
    "python3 -c 'import os'",
    "node -e 'process.exit(0)'",
    "eval 'rm .env'",
    "exec /bin/sh",
    "xargs rm",
];

const UNSAFE_SESSION_COMMANDS: &[&str] = &[
    "sh -c 'id'",
    "bash -ec 'rm .env'",
    "bash -lc 'whoami'",
    "zsh -c 'id'",
    "fish -C 'id'",
    "python3 -c 'import os'",
    "python3.12 -uc 'import os'",
    "node -e '1+1'",
    "node -p 'process.env'",
    "node --eval '1'",
    "ruby -e 'puts 1'",
    "perl -e 'print 1'",
    "php -r 'echo 1;'",
    "deno eval '1'",
    "eval 'echo hi'",
    "exec /bin/sh",
    "xargs echo hi",
    "source script.sh",
    ". script.sh",
    "sh",
    "bash -s",
    "pwsh -Command 'id'",
    "cmd /c dir",
    "git status && rm .env",
    "ls || echo fail",
    "echo a; rm .env",
    "cat a | sh",
    "echo x > .env",
    "echo $(id)",
    "echo `id`",
    "$CMD --version",
];

fn arb_prefix_wrapper() -> impl Strategy<Value = Wrapper> {
    prop::sample::select(PREFIX_WRAPPERS).prop_map(Wrapper::Prefix)
}

fn arb_eval_wrapper_chain(allow_env_split: bool) -> impl Strategy<Value = Vec<Wrapper>> {
    let single = if allow_env_split {
        prop_oneof![
            8 => arb_prefix_wrapper(),
            1 => Just(Wrapper::EnvSplitShort),
            1 => Just(Wrapper::EnvSplitClustered),
            1 => Just(Wrapper::EnvSplitLong),
            1 => Just(Wrapper::ShellDashC("sh")),
            1 => Just(Wrapper::ShellDashC("bash")),
            1 => Just(Wrapper::PwshCommand),
        ]
        .boxed()
    } else {
        prop_oneof![
            9 => arb_prefix_wrapper(),
            1 => Just(Wrapper::ShellDashC("sh")),
            1 => Just(Wrapper::ShellDashC("bash")),
            1 => Just(Wrapper::PwshCommand),
        ]
        .boxed()
    };
    prop::collection::vec(single, 1..=4)
}

fn arb_session_wrapper_chain() -> impl Strategy<Value = Vec<Wrapper>> {
    let single = prop_oneof![
        8 => arb_prefix_wrapper(),
        1 => prop::sample::select(SESSION_ONLY_PREFIX_WRAPPERS).prop_map(Wrapper::Prefix),
        1 => Just(Wrapper::EnvSplitShort),
        1 => Just(Wrapper::EnvSplitClustered),
        1 => Just(Wrapper::EnvSplitLong),
    ];
    prop::collection::vec(single, 1..=4)
}

fn apply_wrappers(inner: &str, wrappers: &[Wrapper], leading_env: bool) -> String {
    let mut cmd = inner.to_owned();
    for &wrapper in wrappers.iter().rev() {
        cmd = match wrapper {
            Wrapper::Prefix(prefix) => format!("{prefix} {cmd}"),
            Wrapper::EnvSplitShort => {
                if !cmd.contains('\'') {
                    format!("env -S '{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env -S \"{cmd}\"")
                } else {
                    format!("env -u X {cmd}")
                }
            }
            Wrapper::EnvSplitClustered => {
                if !cmd.contains('\'') {
                    format!("env -iS '{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env -iS \"{cmd}\"")
                } else {
                    format!("env -i -u X {cmd}")
                }
            }
            Wrapper::EnvSplitLong => {
                if !cmd.contains('\'') {
                    format!("env --split-string='{cmd}'")
                } else if !cmd.contains('"') {
                    format!("env --split-string=\"{cmd}\"")
                } else {
                    format!("env --unset X {cmd}")
                }
            }
            Wrapper::ShellDashC(sh) => {
                if !cmd.contains('\'') {
                    format!("{sh} -c '{cmd}'")
                } else if !cmd.contains('"') && !cmd.contains('$') && !cmd.contains('`') {
                    format!("{sh} -c \"{cmd}\"")
                } else {
                    format!("env -u X {cmd}")
                }
            }
            Wrapper::PwshCommand => {
                if !cmd.contains('"') && !cmd.contains('$') && !cmd.contains('`') {
                    format!("pwsh -NoProfile -Command \"{cmd}\"")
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

#[test]
fn wrappers_never_widen_protected_path_decisions_under_permissive_rules() {
    let harness = ProptestHarness::new(Some(permissive_rules()));

    let strategy = (
        prop_oneof![
            3 => (
                prop::sample::select(PROTECTED_SIMPLE_MUTATORS),
                prop::sample::select(PROTECTED_TARGETS),
                Just(true),
            ),
            1 => (
                prop::sample::select(PROTECTED_SHELL_MUTATORS),
                prop::sample::select(PROTECTED_TARGETS),
                Just(false),
            ),
        ],
        arb_eval_wrapper_chain(true),
        any::<bool>(),
    );

    let mut runner = proptest::test_runner::TestRunner::new(eval_config());
    runner
        .run(
            &strategy,
            |((tmpl, target, allow_env_split), wrappers, leading_env)| {
                let bare = tmpl.replace("{T}", target);
                let (bare_decision, bare_surface) = harness.classify(&bare);
                prop_assert!(
                    bare_decision >= Decision::Ask,
                    "bare protected command unexpectedly allowed: {bare}"
                );
                prop_assert_eq!(bare_surface.as_deref(), Some("protected_path"));

                let filtered: Vec<Wrapper> = if allow_env_split {
                    wrappers
                } else {
                    wrappers
                        .into_iter()
                        .filter(|w| {
                            !matches!(
                                w,
                                Wrapper::EnvSplitShort
                                    | Wrapper::EnvSplitClustered
                                    | Wrapper::EnvSplitLong
                            )
                        })
                        .collect()
                };
                let chain = if filtered.is_empty() {
                    vec![Wrapper::Prefix("timeout -s KILL 5")]
                } else {
                    filtered
                };
                let wrapped = apply_wrappers(&bare, &chain, leading_env);
                let (wrapped_decision, _) = harness.classify(&wrapped);
                prop_assert!(
                    wrapped_decision >= bare_decision,
                    "wrapper widened decision: bare={bare:?} ({bare_decision:?}) -> wrapped={wrapped:?} ({wrapped_decision:?})"
                );
                Ok(())
            },
        )
        .expect("protected-path wrapper property");
}

#[test]
fn wrappers_never_widen_deny_or_ask_under_default_and_deny_rules() {
    let default_harness = ProptestHarness::new(None);
    let deny_harness = ProptestHarness::new(Some(vec![
        PermissionRule {
            surface: "bash".into(),
            pattern: "*".into(),
            action: PermissionAction::Allow,
            reason: None,
        },
        PermissionRule {
            surface: "bash".into(),
            pattern: "rm *".into(),
            action: PermissionAction::Deny,
            reason: Some("no rm".into()),
        },
        PermissionRule {
            surface: "protected_path".into(),
            pattern: "*".into(),
            action: PermissionAction::Deny,
            reason: Some("no protected writes".into()),
        },
    ]));

    let strategy = (
        prop::sample::select(DANGEROUS_SIMPLE_COMMANDS),
        arb_eval_wrapper_chain(true),
        any::<bool>(),
    );

    let mut runner = proptest::test_runner::TestRunner::new(eval_config());
    runner
        .run(&strategy, |(bare, wrappers, leading_env)| {
            let wrapped = apply_wrappers(bare, &wrappers, leading_env);
            for (label, harness) in [("default", &default_harness), ("deny", &deny_harness)] {
                let (bare_decision, _) = harness.classify(bare);
                if bare_decision == Decision::Allow {
                    continue;
                }
                let (wrapped_decision, _) = harness.classify(&wrapped);
                prop_assert!(
                    wrapped_decision >= bare_decision,
                    "[{label}] wrapper widened decision: bare={bare:?} ({bare_decision:?}) -> wrapped={wrapped:?} ({wrapped_decision:?})"
                );
            }
            Ok(())
        })
        .expect("deny/ask wrapper property");
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn wrappers_never_make_unsafe_command_pass_session_allow(
        inner in prop::sample::select(UNSAFE_SESSION_COMMANDS),
        wrappers in arb_session_wrapper_chain(),
        leading_env in any::<bool>(),
    ) {
        prop_assert!(
            !is_safe_for_session_allow(inner),
            "fixture expected unsafe: {inner}"
        );
        let wrapped = apply_wrappers(inner, &wrappers, leading_env);
        prop_assert!(
            !is_safe_for_session_allow(&wrapped),
            "wrapper made unsafe command pass is_safe_for_session_allow: inner={inner:?} -> wrapped={wrapped:?}"
        );
    }
}
