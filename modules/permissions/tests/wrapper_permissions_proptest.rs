use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use tiechui_module_api::{
    BeforeToolCall, CancellationToken, ModuleConfig, PermissionAction, PermissionRule, Registry,
    ToolContext, ToolError, async_trait,
    model::ToolCall,
    protocol::{SessionEpoch, ThreadId, TurnId},
    serde_json::json,
    tools::ExecutionScope,
};
use tiechui_module_permissions::{
    ApprovalDecision, ApprovalRequest, ApprovalRequester, PermissionsModule,
    is_safe_for_session_allow,
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Decision {
    Allow = 0,
    Ask = 1,
    Deny = 2,
    Error = 3,
}

struct RecordingRequester {
    asked: AtomicBool,
    last_surface: Mutex<Option<String>>,
}

impl RecordingRequester {
    fn new() -> Self {
        Self {
            asked: AtomicBool::new(false),
            last_surface: Mutex::new(None),
        }
    }

    fn reset(&self) {
        self.asked.store(false, Ordering::SeqCst);
        *self.last_surface.lock().expect("last_surface lock") = None;
    }

    fn was_asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    fn last_surface(&self) -> Option<String> {
        self.last_surface.lock().expect("last_surface lock").clone()
    }
}

#[async_trait]
impl ApprovalRequester for RecordingRequester {
    async fn request(
        &self,
        req: ApprovalRequest,
        _: CancellationToken,
    ) -> Result<ApprovalDecision, ToolError> {
        self.asked.store(true, Ordering::SeqCst);
        *self.last_surface.lock().expect("last_surface lock") = Some(req.surface);
        Ok(ApprovalDecision::Deny {
            reason: Some("probe-ask".into()),
        })
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    cwd: std::path::PathBuf,
    rt: tokio::runtime::Runtime,
    requester: Arc<RecordingRequester>,
    registry: Registry,
    seq: AtomicU64,
}

impl Harness {
    fn new(rules: Option<Vec<PermissionRule>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().join("work");
        let home = dir.path().join("home");
        std::fs::create_dir_all(cwd.join(".git/hooks")).expect("create .git/hooks");
        std::fs::create_dir_all(cwd.join(".tiechui")).expect("create .tiechui");
        std::fs::create_dir_all(&home).expect("create home");
        let cwd = cwd.canonicalize().expect("canonicalize cwd");
        let requester = Arc::new(RecordingRequester::new());
        let module = PermissionsModule::with_requester(cwd.clone(), home, requester.clone());
        let mut config = ModuleConfig::default();
        config.permissions.rules = rules;
        let registry = Registry::from_modules(&[&module], &config).expect("register permissions");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        Self {
            _dir: dir,
            cwd,
            rt,
            requester,
            registry,
            seq: AtomicU64::new(1),
        }
    }

    fn ctx(&self, cwd: &Path) -> ToolContext {
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        ToolContext {
            invoker: None,
            branch: Arc::new(vec![]),
            parent_session: None,
            cwd: cwd.to_path_buf(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId(format!("t-{id}")),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        }
    }

    fn classify(&self, command: &str) -> (Decision, Option<String>) {
        self.requester.reset();
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({ "command": command }),
            opaque: None,
        };
        let result = self.rt.block_on(
            self.registry.interceptors()[0]
                .interceptor
                .before(&call, self.ctx(&self.cwd)),
        );
        match result {
            Ok(BeforeToolCall::Allow | BeforeToolCall::Rewrite(_)) => (Decision::Allow, None),
            Ok(BeforeToolCall::Deny(_)) => {
                if self.requester.was_asked() {
                    (Decision::Ask, self.requester.last_surface())
                } else {
                    (Decision::Deny, None)
                }
            }
            Err(_) => (Decision::Error, None),
        }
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
    let harness = Harness::new(Some(vec![PermissionRule {
        surface: "*".into(),
        pattern: "*".into(),
        action: PermissionAction::Allow,
        reason: None,
    }]));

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
    let default_harness = Harness::new(None);
    let deny_harness = Harness::new(Some(vec![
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
