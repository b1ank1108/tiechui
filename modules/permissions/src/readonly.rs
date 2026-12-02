//! Commands that only read, judged from their decoded words.

use std::path::Path;

pub(crate) fn read_only_unit(unit: &crate::bash::Unit) -> bool {
    match unit.read_only {
        crate::bash::ReadOnlyVerdict::Explicit(value) => value,
        crate::bash::ReadOnlyVerdict::DeferToPosix => unit.argv.as_deref().is_some_and(read_only),
    }
}

pub(crate) fn read_only(argv: &[String]) -> bool {
    let Some((head, args)) = argv.split_first() else {
        return false;
    };
    match Path::new(head).file_name().and_then(|name| name.to_str()) {
        Some(
            "cat" | "head" | "wc" | "stat" | "ls" | "pwd" | "which" | "type" | "uname" | "whoami"
            | "id" | "echo" | "realpath" | "readlink" | "basename" | "dirname" | "true" | "false"
            | "grep" | "egrep" | "fgrep" | "jq" | "cut" | "tr" | "diff" | "md5" | "md5sum"
            | "sha1sum" | "sha224sum" | "sha256sum" | "sha384sum" | "sha512sum" | "shasum",
        ) => true,
        Some("printf") => !flagged(args, "v", &[]),
        Some("tail") => !flagged(args, "fF", &["--follow", "--retry"]),
        Some("rg") => !flagged(args, "z", &["--pre", "--pre-glob", "--search-zip"]),
        Some("sort") => !flagged(args, "o", &["--output"]),
        Some("tree") => !flagged(args, "oR", &[]),
        Some("file") => !flagged(args, "C", &["--compile"]),
        Some("uniq") => operands(args) <= 1,
        Some("date") => {
            !flagged(args, "s", &["--set"])
                && args
                    .iter()
                    .all(|a| a.starts_with('-') || a.starts_with('+'))
        }
        Some("find") => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fls"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
            )
        }),
        Some("git") => git(args),
        _ => false,
    }
}

fn git(args: &[String]) -> bool {
    // Global options such as -c and -C come before the subcommand and are never read-only.
    let Some((command, args)) = args.split_first() else {
        return false;
    };
    let unsafe_output = flagged(
        args,
        "",
        &[
            "--output",
            "--ext-diff",
            "--textconv",
            "--pathspec-from-file",
        ],
    );
    match command.as_str() {
        "status" | "rev-parse" | "rev-list" | "describe" | "for-each-ref" | "merge-base" => {
            !unsafe_output
        }
        "cat-file" => {
            !unsafe_output && !flagged(args, "", &["--filters", "--batch", "--batch-check"])
        }
        "diff" => !unsafe_output && !flagged(args, "O", &["--no-index"]),
        "log" | "show" | "shortlog" => !unsafe_output && !flagged(args, "O", &[]),
        "blame" => !unsafe_output && !flagged(args, "", &["--contents", "--ignore-revs-file"]),
        "ls-files" => {
            !unsafe_output && !flagged(args, "X", &["--exclude-from", "--exclude-per-directory"])
        }
        "grep" => {
            !unsafe_output
                && !flagged(
                    args,
                    "Of",
                    &[
                        "--open-files-in-pager",
                        "--file",
                        "--no-index",
                        "--untracked",
                    ],
                )
        }
        "worktree" => args.first().is_some_and(|a| a == "list"),
        "stash" => args.first().is_some_and(|a| a == "list" || a == "show") && !unsafe_output,
        "config" => git_config_read_only(args),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GitConfigReadAction {
    List,
    Get,
}

fn git_config_read_only(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    let mut action: Option<GitConfigReadAction> = None;
    let mut has_local = false;
    let mut file_count = 0usize;
    let mut at = 0;
    let mut saw_ddash = false;
    while let Some(arg) = args.get(at) {
        if arg == "--" {
            saw_ddash = true;
            at += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        if matches!(arg.as_str(), "--list" | "-l") {
            if action.is_some() {
                return false;
            }
            action = Some(GitConfigReadAction::List);
            at += 1;
        } else if matches!(
            arg.as_str(),
            "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch"
        ) {
            if action.is_some() {
                return false;
            }
            action = Some(GitConfigReadAction::Get);
            at += 1;
        } else if arg == "--local" {
            has_local = true;
            at += 1;
        } else if matches!(
            arg.as_str(),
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
        ) {
            at += 1;
        } else if let Some(val) = arg
            .strip_prefix("--file=")
            .or_else(|| (arg.starts_with("-f") && arg.len() > 2).then(|| &arg[2..]))
        {
            if val.is_empty() || val == "-" {
                return false;
            }
            file_count += 1;
            at += 1;
        } else if matches!(arg.as_str(), "-f" | "--file") {
            let Some(val) = args.get(at + 1) else {
                return false;
            };
            if val.is_empty() || val == "-" || val.starts_with('-') {
                return false;
            }
            file_count += 1;
            at += 2;
        } else if matches!(arg.as_str(), "--type" | "--default") {
            if args.get(at + 1).is_none() {
                return false;
            }
            at += 2;
        } else if arg.starts_with("--type=") || arg.starts_with("--default=") {
            at += 1;
        } else {
            return false;
        }
    }
    let scope_ok = (has_local && file_count == 0) || (!has_local && file_count == 1);
    if !scope_ok {
        return false;
    }
    let positionals = &args[at..];
    if !saw_ddash && positionals.iter().any(|p| p.starts_with('-')) {
        return false;
    }
    match action {
        Some(GitConfigReadAction::List) => positionals.is_empty(),
        Some(GitConfigReadAction::Get) => matches!(positionals.len(), 1..=2),
        None => false,
    }
}

/// Whether a short flag (also inside a cluster) or a long flag, including any
/// abbreviation and `=value` form, appears before `--`.
fn flagged(args: &[String], short: &str, long: &[&str]) -> bool {
    args.iter().take_while(|a| *a != "--").any(|arg| {
        if let Some(name) = arg.strip_prefix("--") {
            let name = name.split('=').next().unwrap_or(name);
            !name.is_empty() && long.iter().any(|flag| flag[2..].starts_with(name))
        } else if let Some(cluster) = arg.strip_prefix('-') {
            cluster.chars().any(|c| short.contains(c))
        } else {
            false
        }
    })
}

fn operands(args: &[String]) -> usize {
    args.iter().filter(|a| !a.starts_with('-')).count()
}

#[cfg(test)]
mod tests {
    use super::read_only;

    fn check(command: &str) -> bool {
        read_only(
            &command
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn dangerous_flags_and_forms_are_not_read_only() {
        for command in [
            "cat src/lib.rs",
            "/usr/bin/head -n 5 file",
            "tail -n 20 log",
            "rg -n needle src",
            "sort -u names",
            "uniq names",
            "date +%s",
            "find . -name *.rs",
            "git status --short",
            "git diff HEAD~1",
            "git log --oneline -5",
            "git config --local --get user.name",
            "git config --local --list",
            "git config --list -f config.ini",
            "git stash list",
        ] {
            assert!(check(command), "{command}");
        }
        for command in [
            "tail -f log",
            "tail -nf 5 log",
            "tail --follow=name log",
            "rg --pre=cat needle",
            "rg --pre-glob *.gz needle",
            "sort -o out names",
            "sort -uo out names",
            "sort --out=out names",
            "uniq names out",
            "date 010100002030",
            "date -s tomorrow",
            "find . -delete",
            "find . -exec rm {} ;",
            "git -c core.pager=sh log",
            "git -C .. status",
            "git diff --output=patch",
            "git log --ext-diff",
            "git grep -O needle",
            "git config user.name x",
            "git config --local foo --list",
            "git config -f custom.cfg key --get",
            "git config --local --list extra",
            "git config --get user.name --local",
            "git config --list",
            "git config --get user.name",
            "git config --list --",
            "git config --local -f a.cfg --list",
            "git config --list --global",
            "git config --list --system",
            "git config --list --blob HEAD:.gitmodules",
            "git config --list --worktree",
            "git config --list --glob",
            "git config --list --sys",
            "git config --list -f -",
            "git config --list -f",
            "git diff --no-index a b",
            "git diff -O orderfile",
            "git grep -f patterns.txt needle",
            "git blame --contents other.txt a.txt",
            "git ls-files -X excludes.txt",
            "git log --pathspec-from-file=paths.txt",
            "git stash drop",
            "git commit -m x",
            "tree -o out",
            "python3 -c print(1)",
            "Get-Content README.md",
            "Get-Location",
            "Get-Content Env:PATH",
            "Get-Content *.env",
            "powershell -EncodedCommand abc",
        ] {
            assert!(!check(command), "{command}");
        }
    }

    #[test]
    fn read_only_unit_uses_powershell_inspection_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cancel = tiechui_plugin_api::CancellationToken::new();
        let inspect_ro = |command: &str| {
            let program = crate::bash::inspect(command, &root, &root, &cancel).unwrap();
            !program.units.is_empty() && program.units.iter().all(super::read_only_unit)
        };
        for command in [
            r#"pwsh -NoProfile -Command "Get-Content README.md""#,
            r#"pwsh -NoProfile -Command "Get-Location""#,
            r#"powershell -NoProfile -Command "Get-Content README.md""#,
        ] {
            assert!(inspect_ro(command), "{command}");
        }
        for command in [
            "Get-Content README.md",
            "Get-Location",
            "Write-Output \u{2018}$(echo pwned)\u{2019}",
            r#"./pwsh -NoProfile -Command "Get-Location""#,
            r#"pwsh -NoProfile -Command "Get-Content Env:PATH""#,
            r#"pwsh -NoProfile -Command "Get-Content *.env""#,
            "powershell -EncodedCommand abc",
            r"G\et-Content README.md",
            "c=Get-Content; $c README.md",
        ] {
            assert!(!inspect_ro(command), "{command}");
        }
    }
}
