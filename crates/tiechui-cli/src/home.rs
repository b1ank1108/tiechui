#[cfg(feature = "workspace")]
use std::collections::BTreeMap;
#[cfg(feature = "workspace")]
use std::io::Write;
#[cfg(feature = "workspace")]
use std::path::{Path, PathBuf};

use clap::{Arg, ArgAction, ArgMatches, Command};

#[cfg(feature = "workspace")]
use tiechui_session::{
    SessionRelocateReport, encode_cwd_bytes, encode_cwd_dir_name, relocate_sessions,
    rewrite_session_file_path,
};
#[cfg(feature = "workspace")]
use tiechui_workspace::{
    FileRewriteStats, PathRelocator, RewindRelocateReport, relocate_bot_groups,
    relocate_rewind_manifests, relocate_worktree_registry,
};

pub(crate) fn command() -> Command {
    Command::new("home")
        .about("Manage the Tiechui data directory")
        .subcommand_required(true)
        .subcommand(
            Command::new("relocate")
                .about("Rewrite absolute paths after moving the Tiechui data directory")
                .arg(
                    Arg::new("from")
                        .long("from")
                        .value_name("DIRECTORY")
                        .required(true)
                        .help("Previous Tiechui data directory path"),
                )
                .arg(
                    Arg::new("profile")
                        .long("profile")
                        .value_name("DIRECTORY")
                        .help(
                            "Target Tiechui data directory (defaults to TIECHUI_HOME or ~/.tiechui)",
                        ),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Emit structured JSON output"),
                ),
        )
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), String> {
    match args.subcommand() {
        Some(("relocate", sub_args)) => run_relocate(sub_args),
        _ => Err("unknown home subcommand".into()),
    }
}

#[cfg(feature = "workspace")]
fn resolve_profile(args: &ArgMatches) -> Result<PathBuf, String> {
    match args.get_one::<String>("profile") {
        Some(path) => resolve_cli_path(path, "--profile"),
        None => tiechui_config::ConfigPaths::discover_home().map_err(|e| e.to_string()),
    }
}

#[cfg(feature = "workspace")]
fn resolve_cli_path(raw: &str, flag: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err(format!("{flag} must not be empty"));
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| e.to_string())
    }
}

#[cfg(feature = "workspace")]
struct HomeRelocateReport {
    target_home: PathBuf,
    session_dir_renames: BTreeMap<String, String>,
    worktrees: FileRewriteStats,
    bot_groups: FileRewriteStats,
    sessions: SessionRelocateReport,
    rewind: RewindRelocateReport,
}

#[cfg(feature = "workspace")]
impl HomeRelocateReport {
    fn total_paths(&self) -> usize {
        self.worktrees.paths_rewritten
            + self.bot_groups.paths_rewritten
            + self.sessions.paths_rewritten
            + self.rewind.paths_rewritten
    }

    fn total_dirs(&self) -> usize {
        self.sessions.dirs_renamed + self.rewind.dirs_moved
    }
}

#[cfg(feature = "workspace")]
fn relocate_home(profile: &Path, from: &Path) -> Result<HomeRelocateReport, String> {
    let relocator = PathRelocator::new(from, profile).map_err(|e| e.0)?;
    let target_home = relocator.target_home().to_path_buf();
    let known_renames = relocator.collect_known_session_dir_renames(
        &target_home,
        encode_cwd_bytes,
        encode_cwd_dir_name,
    );

    let sessions = relocate_sessions(
        &target_home,
        &|path| relocator.rewrite_path(path),
        &known_renames,
    )
    .map_err(|e| e.to_string())?;

    let mut combined_renames = known_renames;
    combined_renames.extend(
        sessions
            .dir_renames
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );

    let worktrees = relocate_worktree_registry(&target_home, &relocator).map_err(|e| e.0)?;
    let bot_groups = relocate_bot_groups(&target_home, &|path| {
        rewrite_session_file_path(
            path,
            &target_home,
            &|p| relocator.rewrite_path(p),
            &combined_renames,
        )
    })
    .map_err(|e| e.0)?;
    let rewind = relocate_rewind_manifests(&target_home, &relocator).map_err(|e| e.0)?;

    Ok(HomeRelocateReport {
        target_home,
        session_dir_renames: combined_renames,
        worktrees,
        bot_groups,
        sessions,
        rewind,
    })
}

#[cfg(feature = "workspace")]
fn write_relocate_json(output: &mut impl Write, report: &HomeRelocateReport) -> Result<(), String> {
    let payload = serde_json::json!({
        "target_home": report.target_home.display().to_string(),
        "session_dir_renames": &report.session_dir_renames,
        "worktrees": {
            "files_rewritten": report.worktrees.files_rewritten,
            "paths_rewritten": report.worktrees.paths_rewritten,
        },
        "bot_groups": {
            "files_rewritten": report.bot_groups.files_rewritten,
            "paths_rewritten": report.bot_groups.paths_rewritten,
        },
        "sessions": {
            "dirs_renamed": report.sessions.dirs_renamed,
            "files_rewritten": report.sessions.files_rewritten,
            "paths_rewritten": report.sessions.paths_rewritten,
        },
        "rewind": {
            "dirs_moved": report.rewind.dirs_moved,
            "files_rewritten": report.rewind.files_rewritten,
            "paths_rewritten": report.rewind.paths_rewritten,
        },
        "total_paths": report.total_paths(),
        "total_dirs": report.total_dirs(),
    });
    serde_json::to_writer(&mut *output, &payload).map_err(|e| e.to_string())?;
    writeln!(output).map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
fn write_relocate_text(
    output: &mut impl Write,
    from: &Path,
    report: &HomeRelocateReport,
) -> Result<(), String> {
    writeln!(
        output,
        "Relocated home: {} -> {}",
        from.display(),
        report.target_home.display()
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "worktrees: {} paths ({} files)",
        report.worktrees.paths_rewritten, report.worktrees.files_rewritten
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "bot-groups: {} paths ({} files)",
        report.bot_groups.paths_rewritten, report.bot_groups.files_rewritten
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "sessions: {} directories renamed, {} paths ({} files)",
        report.sessions.dirs_renamed,
        report.sessions.paths_rewritten,
        report.sessions.files_rewritten
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "rewind: {} directories moved, {} paths ({} files)",
        report.rewind.dirs_moved, report.rewind.paths_rewritten, report.rewind.files_rewritten
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "total: {} paths rewritten, {} directories moved",
        report.total_paths(),
        report.total_dirs()
    )
    .map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
fn run_relocate(args: &ArgMatches) -> Result<(), String> {
    let profile = resolve_profile(args)?;
    let from_raw = args
        .get_one::<String>("from")
        .ok_or("missing --from directory")?;
    let from = resolve_cli_path(from_raw, "--from")?;
    let report = relocate_home(&profile, &from)?;

    let mut output = std::io::stdout().lock();
    if args.get_flag("json") {
        return write_relocate_json(&mut output, &report);
    }
    write_relocate_text(&mut output, &from, &report)
}

#[cfg(not(feature = "workspace"))]
fn run_relocate(args: &ArgMatches) -> Result<(), String> {
    let _ = args;
    Err("home relocate requires the workspace feature".into())
}
