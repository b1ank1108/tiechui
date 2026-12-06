use std::cell::Cell;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use clap::ArgMatches;
use tiechui_core::SessionHandle;
use tiechui_protocol::SessionEpoch;
use tiechui_tui::{Client, Opened, Target};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::exec::{Failure, Open, Options, Prepared, locations, prepare, startup};
use tiechui_module_loop::Schedules;

/// The session the TUI shows.
struct Live {
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), String>>,
    title_task: JoinHandle<()>,
    cwd: PathBuf,
    path: PathBuf,
}

impl Live {
    /// Ends the session, with its failure if it had one.
    async fn end(self) -> Option<String> {
        let Self {
            shutdown,
            task,
            mut title_task,
            ..
        } = self;
        shutdown.cancel();
        let failure = match task.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(error) => Some(error.to_string()),
        };
        if tokio::time::timeout(std::time::Duration::from_secs(3), &mut title_task)
            .await
            .is_err()
        {
            title_task.abort();
        }
        failure
    }
}

/// The session and what the TUI needs of it; problems preparing it go to `warnings`.
async fn open(
    args: &ArgMatches,
    home: &Path,
    open: Open,
    epoch: SessionEpoch,
    schedules: &Schedules,
    warnings: &mut Vec<String>,
) -> Result<(Live, Opened), Failure> {
    let shutdown = CancellationToken::new();
    let Prepared {
        handle:
            SessionHandle {
                submissions,
                events,
                task,
                ..
            },
        tui,
        cwd,
        path,
        ..
    } = prepare(
        &Options::from_args(args),
        shutdown.clone(),
        true,
        open,
        epoch,
        schedules,
        warnings,
    )
    .await?;
    let title_events = events.resubscribe();
    let title_task =
        crate::app_server::watch_session_title(home.to_owned(), path.clone(), title_events);
    let live = Live {
        shutdown,
        task,
        title_task,
        cwd: cwd.clone(),
        path,
    };
    let opened = Opened {
        client: Client {
            submissions,
            events,
        },
        cwd,
        status_line: tui.status_line,
        copy_on_select: tui.copy_on_select,
        syntax_theme: tui.theme,
        warnings: Vec::new(),
    };
    Ok((live, opened))
}

/// `chui` without a subcommand: the same session setup as `chui exec`, driven by the TUI.
/// `/new`, `/resume` and `/reload` end the session and prepare the next one from scratch,
/// so a session from another directory gets that directory's trust, configuration and tools.
pub(crate) async fn run(args: &ArgMatches) -> i32 {
    let startup = match startup(args) {
        Ok(ops) => ops,
        Err((code, message)) => {
            eprintln!("chui: {message}");
            return code;
        }
    };
    let (cwd, canonical, paths, home) = match locations(&Options::from_args(args)) {
        Ok(locations) => locations,
        Err((code, message)) => {
            eprintln!("chui: {message}");
            return code;
        }
    };
    // `--resume` without an id opens the picker before any session exists.
    let pick = args
        .get_one::<String>("resume")
        .is_some_and(String::is_empty);
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if terminal && crate::setup::needed(&paths) {
        match crate::setup::run(&paths).await {
            Ok(Some(_)) => {}
            Ok(None) => return 0,
            Err(message) => {
                eprintln!("chui: {message}");
                return 2;
            }
        }
    }
    // The picker's session can belong to another directory, not known yet.
    if !pick && terminal {
        match crate::trust::consent(&canonical, &paths, &home) {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(message) => {
                eprintln!("chui: {message}");
                return 2;
            }
        }
    }
    let live = Rc::new(Cell::new(None::<Live>));
    let schedules = Schedules::default();
    let (first, status_line, syntax_theme, copy_on_select) = if pick {
        (None, Default::default(), None, true)
    } else {
        let mut warnings = Vec::new();
        let result = open(
            args,
            &home,
            Open::Args,
            SessionEpoch(0),
            &schedules,
            &mut warnings,
        )
        .await;
        for warning in warnings {
            eprintln!("{warning}");
        }
        match result {
            Ok((session, opened)) => {
                live.set(Some(session));
                (
                    Some(opened.client),
                    opened.status_line,
                    opened.syntax_theme,
                    opened.copy_on_select,
                )
            }
            Err((code, message)) => {
                eprintln!("chui: {message}");
                return code;
            }
        }
    };
    let switch: tiechui_tui::Switch = {
        let (args, live, start, switch_home) = (
            Rc::new(args.clone()),
            live.clone(),
            cwd.clone(),
            home.clone(),
        );
        Box::new(move |target, epoch| {
            let (args, live, start, switch_home) = (
                args.clone(),
                live.clone(),
                start.clone(),
                switch_home.clone(),
            );
            let schedules = schedules.clone();
            Box::pin(async move {
                let mut warnings = Vec::new();
                let previous = live.take();
                let (cwd, path) = previous.as_ref().map_or((start, None), |live| {
                    (live.cwd.clone(), Some(live.path.clone()))
                });
                if let Some(previous) = previous
                    && let Some(error) = previous.end().await
                {
                    warnings.push(error);
                }
                let request = match (target, &path) {
                    (Target::Resume(path), _) => Open::Path(path),
                    (Target::Reload, Some(path)) => Open::Path(path.clone()),
                    (Target::New | Target::Reload, _) => Open::New(cwd),
                };
                let (session, mut opened) = match open(
                    &args,
                    &switch_home,
                    request,
                    epoch,
                    &schedules,
                    &mut warnings,
                )
                .await
                {
                    Ok(pair) => pair,
                    // Back to the session the user left, saying why.
                    Err((_, message)) => {
                        let path = path.ok_or_else(|| message.clone())?;
                        warnings.push(message);
                        open(
                            &args,
                            &switch_home,
                            Open::Path(path),
                            epoch,
                            &schedules,
                            &mut warnings,
                        )
                        .await
                        .map_err(|(_, message)| message)?
                    }
                };
                live.set(Some(session));
                opened.warnings = warnings;
                Ok(opened)
            })
        })
    };
    let result = tiechui_tui::run(
        first,
        tiechui_tui::Host {
            switch,
            services: Arc::new(Services {
                home: home.clone(),
                config: paths.user.clone(),
            }),
        },
        tiechui_tui::Options {
            no_alt_screen: args.get_flag("no-alt-screen"),
            syntax_theme,
            themes_dir: paths.user.parent().map(|path| path.join("themes")),
            startup,
            cwd,
            history: Some(home.join("state").join("input-history.jsonl")),
            queue_hint: None,
            home: tiechui_config::user_home(),
            hostname: None,
            status_line,
            copy_on_select,
            pick,
            banner: true,
        },
    )
    .await;
    let failure = match live.take() {
        Some(live) => live.end().await,
        None => None,
    };
    if let Err(error) = result {
        eprintln!("chui: {error}");
        return 1;
    }
    match failure {
        Some(error) => {
            eprintln!("chui: {error}");
            1
        }
        None => 0,
    }
}

struct Services {
    home: PathBuf,
    config: PathBuf,
}

fn is_managed_worktree_cwd(home: &Path, cwd: &Path) -> bool {
    #[cfg(feature = "workspace")]
    {
        tiechui_workspace::session_worktree(home, cwd).is_some()
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (home, cwd);
        false
    }
}

fn external_runtime(runtime: Option<String>) -> Option<String> {
    runtime.filter(|rt| !rt.is_empty() && rt != tiechui_protocol::DEFAULT_RUNTIME)
}

fn list_resume_summaries(
    home: &Path,
    cwd: &Path,
    all: bool,
    cancel: &CancellationToken,
) -> Result<Vec<tiechui_tui::resume::Summary>, String> {
    let (sessions, _) = if all {
        tiechui_session::summaries(home, None, cancel)
    } else {
        let cwds = crate::prepare::resume_scope_cwds(home, cwd);
        tiechui_session::summaries_in(home, &cwds, cancel)
    }
    .map_err(|error| error.to_string())?;
    Ok(sessions
        .into_iter()
        .filter(|session| crate::prepare::is_non_bot_session_cwd(home, &session.header.cwd))
        .map(|session| {
            let worktree = is_managed_worktree_cwd(home, &session.header.cwd);
            tiechui_tui::resume::Summary {
                path: session.path,
                id: session.header.id,
                cwd: session.header.cwd,
                created_at: session.header.created_at,
                modified: session.modified,
                // A title set in the desktop app replaces the opening message.
                first_message: session.meta.title.unwrap_or(session.first_message),
                text: session.text,
                runtime: external_runtime(session.header.runtime),
                worktree,
            }
        })
        .collect())
}

impl tiechui_tui::Services for Services {
    fn read(
        &self,
        cwd: &Path,
        read: tiechui_tui::resume::Read,
        cancel: &CancellationToken,
    ) -> tiechui_tui::resume::Loaded {
        use tiechui_tui::resume::{Loaded, Part, Read};
        match read {
            Read::List { all } => Loaded::List {
                all,
                sessions: list_resume_summaries(&self.home, cwd, all, cancel),
            },
            Read::Preview(path) => Loaded::Preview {
                parts: tiechui_session::preview(&path, cancel)
                    .map(|parts| {
                        parts
                            .into_iter()
                            .map(|part| match part {
                                tiechui_session::Part::User(text) => Part::User(text),
                                tiechui_session::Part::Assistant(text) => Part::Assistant(text),
                                tiechui_session::Part::Call { name, arguments } => {
                                    Part::Call { name, arguments }
                                }
                                tiechui_session::Part::Output(text) => Part::Output(text),
                                tiechui_session::Part::Compaction(text) => Part::Compaction(text),
                                tiechui_session::Part::Notice(text) => Part::Notice(text),
                            })
                            .collect()
                    })
                    .map_err(|error| error.to_string()),
                path,
            },
        }
    }

    fn save_status_line(&self, line: &tiechui_tui::status::StatusLineConfig) -> Result<(), String> {
        tiechui_config::save_status_line(&self.config, line).map_err(|error| error.to_string())
    }

    fn save_theme(&self, name: &str) -> Result<(), String> {
        tiechui_config::save_preference(&self.config, "tui.theme", name.into())
            .map_err(|error| error.to_string())
    }

    fn save_model(&self, model: &str) -> Result<(), String> {
        tiechui_config::save_preference(&self.config, "model", model.into())
            .map_err(|error| error.to_string())
    }

    fn save_thinking(&self, level: &str) -> Result<(), String> {
        tiechui_config::save_preference(&self.config, "thinking", level.into())
            .map_err(|error| error.to_string())
    }

    fn save_permission_mode(&self, mode: &str) -> Result<(), String> {
        tiechui_config::save_preference(&self.config, "permissions.mode", mode.into())
            .map_err(|error| error.to_string())
    }

    fn trust(&self, cwd: &Path, arguments: &str) -> String {
        trust(&self.home, cwd, arguments)
    }
}

/// `/trust [allow | deny]`, reported as `chui trust` does.
fn trust(home: &Path, cwd: &Path, arguments: &str) -> String {
    let decision = match arguments {
        "" => None,
        "allow" => Some(true),
        "deny" => Some(false),
        _ => return "Usage: /trust [allow | deny]".into(),
    };
    let store = tiechui_config::TrustStore::new(home);
    let target_cwd = crate::trust::effective_cwd(home, cwd);
    let cancel = tokio_util::sync::CancellationToken::new();
    if let Some(decision) = decision
        && let Err(error) = store.set(&target_cwd, Some(decision), &cancel)
    {
        return error.to_string();
    }
    let later = if decision.is_some() {
        "\nApplies from the next session."
    } else {
        ""
    };
    match store.get_entry(&target_cwd, &cancel) {
        Ok(Some(entry)) => format!(
            "{}: {} (from {}){later}",
            if entry.decision { "allowed" } else { "denied" },
            cwd.display(),
            entry.path.display()
        ),
        Ok(None) => format!("unknown: {}", cwd.display()),
        Err(error) => error.to_string(),
    }
}

#[cfg(all(test, feature = "workspace"))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::Path;

    use tiechui_model::{Content, Message, ModelId, Role};
    use tiechui_session::{EntryKind, ModelRef, SessionStore};
    use tiechui_tui::Services as _;
    use tiechui_tui::resume::{Loaded, Read};
    use tokio_util::sync::CancellationToken;

    use super::Services;
    use crate::prepare::resume_tests::ResumeFixture;

    fn seed_session(home: &Path, cwd: &Path, prompt: &str, runtime: Option<&str>) -> String {
        let cancel = CancellationToken::new();
        let mut store = match runtime {
            Some(rt) => SessionStore::create_for_runtime(home, cwd, rt, &cancel).unwrap(),
            None => SessionStore::create(home, cwd, &cancel).unwrap(),
        };
        store
            .append(
                EntryKind::Message {
                    message: Message {
                        role: Role::User,
                        content: vec![Content::Text {
                            text: prompt.into(),
                            opaque: None,
                        }],
                        opaque: None,
                    },
                    usage: None,
                    model: None,
                    stop_reason: None,
                    reasoning: None,
                    details: None,
                },
                &cancel,
            )
            .unwrap();
        store
            .append(
                EntryKind::Message {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![Content::Text {
                            text: "ok".into(),
                            opaque: None,
                        }],
                        opaque: None,
                    },
                    usage: None,
                    model: Some(ModelRef {
                        provider: "p".into(),
                        model: ModelId("p/m".into()),
                    }),
                    stop_reason: None,
                    reasoning: None,
                    details: None,
                },
                &cancel,
            )
            .unwrap();
        store.header().id.clone()
    }

    #[test]
    fn resume_services_list_includes_project_worktrees_and_excludes_bots() {
        let fx = ResumeFixture::new();

        let root_id = seed_session(&fx.home, &fx.project, "root prompt", None);
        let wt_id = seed_session(&fx.home, &fx.wt_path, "worktree prompt", None);
        let codex_id = seed_session(&fx.home, &fx.project, "codex prompt", Some("codex"));
        let other_id = seed_session(&fx.home, &fx.other, "other prompt", None);
        let bot_id = seed_session(&fx.home, &fx.bot_dir, "bot prompt", None);

        let services = Services {
            home: fx.home.clone(),
            config: fx.home.join("config.toml"),
        };
        let cancel = CancellationToken::new();

        let Loaded::List {
            all: false,
            sessions: Ok(folder_sessions),
        } = services.read(&fx.project, Read::List { all: false }, &cancel)
        else {
            panic!("expected This folder list");
        };
        let mut folder_ids: Vec<&str> = folder_sessions.iter().map(|s| s.id.as_str()).collect();
        folder_ids.sort_unstable();
        let mut expected_folder = vec![root_id.as_str(), wt_id.as_str(), codex_id.as_str()];
        expected_folder.sort_unstable();
        assert_eq!(folder_ids, expected_folder);
        let root_summary = folder_sessions.iter().find(|s| s.id == root_id).unwrap();
        assert!(!root_summary.worktree);
        assert_eq!(root_summary.runtime, None);
        let wt_summary = folder_sessions.iter().find(|s| s.id == wt_id).unwrap();
        assert!(wt_summary.worktree);
        assert_eq!(wt_summary.runtime, None);
        let codex_summary = folder_sessions.iter().find(|s| s.id == codex_id).unwrap();
        assert!(!codex_summary.worktree);
        assert_eq!(codex_summary.runtime.as_deref(), Some("codex"));

        let Loaded::List {
            all: true,
            sessions: Ok(all_sessions),
        } = services.read(&fx.project, Read::List { all: true }, &cancel)
        else {
            panic!("expected All list");
        };
        let mut all_ids: Vec<&str> = all_sessions.iter().map(|s| s.id.as_str()).collect();
        all_ids.sort_unstable();
        let mut expected_all = vec![
            root_id.as_str(),
            wt_id.as_str(),
            codex_id.as_str(),
            other_id.as_str(),
        ];
        expected_all.sort_unstable();
        assert_eq!(all_ids, expected_all);
        assert!(!all_ids.contains(&bot_id.as_str()));
    }
}
