#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tiechui_module_rewind::store::Store as RewindStore;
use tiechui_protocol::ThreadId;
use tiechui_protocol::app::{
    BotDiskRecord, BotGroupAuthor, BotGroupDiskRecord, BotGroupDiskThread, BotGroupMember,
    BotGroupMessage, BotGroupReplyMode, BotGroupTurn, BotGroupTurnStatus,
};
use tiechui_session::{EntryKind, SessionStore};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str() {
        if let Some(unc) = raw
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(unix)]
fn get_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn mkdir_private(path: &Path) {
    fs::create_dir_all(path).unwrap();
    set_mode(path, 0o700);
}

fn write_private(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        mkdir_private(parent);
    }
    fs::write(path, bytes).unwrap();
    set_mode(path, 0o600);
}

fn copy_tree_preserving_modes(src: &Path, dst: &Path) {
    let meta = fs::symlink_metadata(src).unwrap();
    if meta.is_dir() {
        fs::create_dir_all(dst).unwrap();
        let mut entries: Vec<_> = fs::read_dir(src).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            copy_tree_preserving_modes(&entry.path(), &dst.join(entry.file_name()));
        }
        #[cfg(unix)]
        set_mode(dst, meta.permissions().mode() & 0o7777);
    } else if meta.is_file() {
        fs::copy(src, dst).unwrap();
        #[cfg(unix)]
        set_mode(dst, meta.permissions().mode() & 0o7777);
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, (Vec<u8>, u32)>) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            #[cfg(unix)]
            let mode = meta.permissions().mode() & 0o7777;
            #[cfg(not(unix))]
            let mode = 0;
            if meta.is_dir() {
                out.insert(rel, (Vec::new(), mode));
                walk(base, &path, out);
            } else if meta.is_file() {
                out.insert(rel, (fs::read(&path).unwrap(), mode));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn split_first_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(idx) => (&bytes[..=idx], &bytes[idx + 1..]),
        None => (bytes, &[]),
    }
}

fn run_chui_relocate(home: &Path, from: &Path, use_profile_flag: bool) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chui"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.args(["home", "relocate", "--from"]).arg(from);
    if use_profile_flag {
        cmd.arg("--profile").arg(home);
    } else {
        cmd.env("TIECHUI_HOME", home);
    }
    cmd.output().unwrap()
}

fn run_chui_doctor(profile: &Path) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chui"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.args(["doctor", "--profile"]).arg(profile);
    cmd.output().unwrap()
}

fn write_bot_fixture(home: &Path, id: &str, slug: &str, name: &str) -> PathBuf {
    let bots_root = home.join("bots");
    mkdir_private(&bots_root);
    let bot_dir = bots_root.join(slug);
    mkdir_private(&bot_dir);
    let disk = BotDiskRecord {
        id: id.into(),
        name: name.into(),
        slug: slug.into(),
        avatar: None,
        runtime: "tiechui".into(),
        model: None,
        thinking: None,
        runtime_options: None,
        permission_mode: None,
        paused: false,
        first_run: false,
        chat_session_id: None,
        sidebar_order: 0,
        created_at: 1000,
        updated_at: 1000,
    };
    let mut bytes = serde_json::to_vec_pretty(&disk).unwrap();
    bytes.push(b'\n');
    write_private(&bot_dir.join("bot.json"), &bytes);
    bot_dir
}

fn append_user_message(store: &mut SessionStore, text: &str, cancel: &CancellationToken) -> String {
    let msg = tiechui_model::Message {
        role: tiechui_model::Role::User,
        content: vec![tiechui_model::Content::Text {
            text: text.into(),
            opaque: None,
        }],
        opaque: None,
    };
    let entry = store
        .append(
            EntryKind::Message {
                message: msg,
                usage: None,
                model: None,
                stop_reason: None,
                reasoning: None,
                details: None,
            },
            cancel,
        )
        .unwrap();
    entry.id.clone()
}

#[test]
fn relocate_rewrites_all_four_categories_and_passes_doctor() {
    let temp = tempfile::tempdir().unwrap();
    let old_home = temp.path().join("old-home");
    let new_home = temp.path().join("new-home");
    let ext_project = temp.path().join("external-project");
    mkdir_private(&old_home);
    fs::create_dir_all(&ext_project).unwrap();
    let cancel = CancellationToken::new();

    let bot_a_dir = write_bot_fixture(&old_home, "bot-a", "alpha", "Alpha");
    let bot_b_dir = write_bot_fixture(&old_home, "bot-b", "beta", "Beta");

    let mut bot_a_parent = SessionStore::create(&old_home, &bot_a_dir, &cancel).unwrap();
    let old_mention_body = format!(
        "Please inspect {}/config.toml  with   spaces",
        old_home.display()
    );
    let first_entry_id = append_user_message(&mut bot_a_parent, &old_mention_body, &cancel);
    tiechui_session::update_meta(bot_a_parent.path(), |m| {
        m.title = Some("Alpha Main".into());
    })
    .unwrap();
    let bot_a_parent_path = bot_a_parent.path().to_path_buf();
    let bot_a_parent_id = bot_a_parent.header().id.clone();
    let bot_a_fork = bot_a_parent.fork(&first_entry_id, &cancel).unwrap();
    let bot_a_fork_path = bot_a_fork.path().to_path_buf();
    let bot_a_parent_body_before = split_first_line(&fs::read(&bot_a_parent_path).unwrap())
        .1
        .to_vec();
    let bot_a_fork_body_before = split_first_line(&fs::read(&bot_a_fork_path).unwrap())
        .1
        .to_vec();
    drop(bot_a_parent);
    drop(bot_a_fork);

    let mut bot_b_sess = SessionStore::create(&old_home, &bot_b_dir, &cancel).unwrap();
    append_user_message(&mut bot_b_sess, "hello from beta", &cancel);
    let bot_b_sess_path = bot_b_sess.path().to_path_buf();
    let bot_b_sess_id = bot_b_sess.header().id.clone();
    drop(bot_b_sess);

    let mut ext_parent = SessionStore::create(&old_home, &ext_project, &cancel).unwrap();
    let ext_entry_id = append_user_message(&mut ext_parent, "ext prompt", &cancel);
    let ext_fork = ext_parent.fork(&ext_entry_id, &cancel).unwrap();
    let ext_fork_file = ext_fork.path().file_name().unwrap().to_owned();
    let ext_parent_file = ext_parent.path().file_name().unwrap().to_owned();
    let ext_fork_body_before = split_first_line(&fs::read(ext_fork.path()).unwrap())
        .1
        .to_vec();
    drop(ext_parent);
    drop(ext_fork);

    let legacy_wt_dir = old_home
        .join("worktrees")
        .join("external-project-deadbeef")
        .join("20261205-1111");
    mkdir_private(&old_home.join("worktrees"));
    mkdir_private(&old_home.join("worktrees").join("external-project-deadbeef"));
    mkdir_private(&legacy_wt_dir);
    let mut legacy_wt_sess = SessionStore::create(&old_home, &legacy_wt_dir, &cancel).unwrap();
    append_user_message(&mut legacy_wt_sess, "legacy worktree turn", &cancel);
    let legacy_wt_sess_file = legacy_wt_sess.path().file_name().unwrap().to_owned();
    drop(legacy_wt_sess);

    let canonical_old_home = fs::canonicalize(&old_home).unwrap();
    let sibling_prefix_path = format!("{}2/worktrees/proj/keep", canonical_old_home.display());
    let modern_wt_path = ext_project
        .join(".tiechui")
        .join("worktrees")
        .join("20261205-9999");
    let registry_json = json!({
        "version": 1,
        "worktrees": [
            {
                "name": "20261205-1111",
                "path": fs::canonicalize(&legacy_wt_dir).unwrap().display().to_string(),
                "project_root": fs::canonicalize(&ext_project).unwrap().display().to_string(),
                "branch": "tiechui/20261205-1111",
                "base_branch": "main",
                "created_at": 1000,
                "post_create": { "status": "none" }
            },
            {
                "name": "20261205-2222",
                "path": format!("{}/bots/alpha/.tiechui/worktrees/20261205-2222", canonical_old_home.display()),
                "project_root": format!("{}/bots/alpha", canonical_old_home.display()),
                "branch": "tiechui/20261205-2222",
                "base_branch": "main",
                "created_at": 1001,
                "post_create": { "status": "none" }
            },
            {
                "name": "20261205-3333",
                "path": sibling_prefix_path,
                "project_root": format!("{}2/repo", canonical_old_home.display()),
                "branch": "tiechui/20261205-3333",
                "base_branch": "main",
                "created_at": 1002,
                "post_create": { "status": "none" }
            },
            {
                "name": "20261205-9999",
                "path": modern_wt_path.display().to_string(),
                "project_root": ext_project.display().to_string(),
                "branch": "tiechui/20261205-9999",
                "base_branch": "main",
                "created_at": 1003,
                "post_create": { "status": "none" }
            }
        ]
    });
    write_private(
        &old_home.join("worktrees").join("registry.json"),
        &serde_json::to_vec_pretty(&registry_json).unwrap(),
    );

    let group_dir = old_home.join("bot-groups").join("ops-room");
    mkdir_private(&old_home.join("bot-groups"));
    mkdir_private(&group_dir);
    let group_disk = BotGroupDiskRecord {
        id: "bg-1".into(),
        name: "Ops Room".into(),
        slug: "ops-room".into(),
        model_overrides: Default::default(),
        members: vec![
            BotGroupMember {
                derived: None,
                seat_id: "bot-a".into(),
                session_id: ThreadId(bot_a_parent_id.clone()),
                session_path: bot_a_parent_path.display().to_string(),
                stopped_through_seq: 0,
                cursor_event_seq: 1,
            },
            BotGroupMember {
                derived: None,
                seat_id: "bot-b".into(),
                session_id: ThreadId(bot_b_sess_id.clone()),
                session_path: bot_b_sess_path.display().to_string(),
                stopped_through_seq: 0,
                cursor_event_seq: 1,
            },
        ],
        released_seats: Vec::new(),
        former_session_ids: Vec::new(),
        threads: vec![BotGroupDiskThread {
            id: "th1".into(),
            title: Some("Incident".into()),
            members: vec![
                BotGroupMember {
                    derived: None,
                    seat_id: "bot-a".into(),
                    session_id: ThreadId(bot_a_parent_id.clone()),
                    session_path: bot_a_fork_path.display().to_string(),
                    stopped_through_seq: 0,
                    cursor_event_seq: 0,
                },
                BotGroupMember {
                    derived: None,
                    seat_id: "bot-b".into(),
                    session_id: ThreadId(bot_b_sess_id.clone()),
                    session_path: bot_b_sess_path.display().to_string(),
                    stopped_through_seq: 0,
                    cursor_event_seq: 0,
                },
            ],
            released_seats: Vec::new(),
            former_session_ids: Vec::new(),
            latest: None,
            created_at: 1000,
            updated_at: 1000,
        }],
        max_running_seats: 4,
        reply_mode: BotGroupReplyMode::All,
        sidebar_order: 0,
        revision: 1,
        event_seq: 2,
        latest: None,
        created_at: 1000,
        updated_at: 1000,
    };
    let mut group_bytes = serde_json::to_vec_pretty(&group_disk).unwrap();
    group_bytes.push(b'\n');
    write_private(&group_dir.join("group.json"), &group_bytes);

    let make_group_msg = |id: &str, thread_id: Option<&str>, spath: &Path| BotGroupMessage {
        id: id.into(),
        group_id: "bg-1".into(),
        thread_id: thread_id.map(str::to_owned),
        seq: 1,
        event_seq: 1,
        author: BotGroupAuthor::User,
        content: Vec::new(),
        text: "@Alpha check".into(),
        refs: vec![],
        intent: None,
        to: None,
        ref_spans: vec![],
        request_view: None,
        created_at: 1000,
        root_message_id: None,
        root_seq: None,
        handoff_from: None,
        request_stop: None,
        worktree_session_ids: vec![],
        notice: None,
        turns: vec![BotGroupTurn {
            operation_id: format!("op-{id}"),
            seat_id: "bot-a".into(),
            seat_name: "Alpha".into(),
            avatar: None,
            runtime: "tiechui".into(),
            model: None,
            session_id: ThreadId(bot_a_parent_id.clone()),
            session_path: spath.display().to_string(),
            session_turn_id: None,
            submission_id: None,
            status: BotGroupTurnStatus::Completed,
            queue_reason: None,
            seq: Some(2),
            refs: vec![1],
            ref_spans: vec![],
            reply: Some("Done".into()),
            error: None,
            handed_off: Vec::new(),
            revoked: false,
            snapshot_event_seq: 1,
            completed_event_seq: Some(2),
            completed_at: None,
            frozen_turn: None,
            mention_spans: Vec::new(),
            handoff: None,
        }],
        mention_spans: Vec::new(),
    };
    let mut main_log = serde_json::to_vec(&make_group_msg("m1", None, &bot_a_parent_path)).unwrap();
    main_log.push(b'\n');
    write_private(&group_dir.join("messages.jsonl"), &main_log);

    let mut thread_log =
        serde_json::to_vec(&make_group_msg("t1", Some("th1"), &bot_a_fork_path)).unwrap();
    thread_log.push(b'\n');
    write_private(&group_dir.join("thread-th1.jsonl"), &thread_log);

    fs::write(bot_a_dir.join("note.txt"), "v1\n").unwrap();
    let bot_rewind =
        RewindStore::new(&old_home.join("state/rewind"), &bot_a_dir, &bot_a_parent_id).unwrap();
    bot_rewind.before("anchor-1", "note.txt", &cancel).unwrap();
    fs::write(bot_a_dir.join("note.txt"), "v2\n").unwrap();
    bot_rewind.after("note.txt", &cancel).unwrap();
    let old_bot_rewind_ws_name = bot_rewind
        .directory
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_owned();

    fs::write(ext_project.join("readme.md"), "ext\n").unwrap();
    let ext_rewind =
        RewindStore::new(&old_home.join("state/rewind"), &ext_project, "ext-sess-1").unwrap();
    ext_rewind.before("anchor-e", "readme.md", &cancel).unwrap();
    fs::write(ext_project.join("readme.md"), "ext2\n").unwrap();
    ext_rewind.after("readme.md", &cancel).unwrap();

    let synthetic_manifest = json!({
        "version": 2,
        "root": format!("{}/worktrees/synthetic", canonical_old_home.display()),
        "checkpoints": {},
        "head": {}
    });
    mkdir_private(&old_home.join("state/rewind/custom-ws"));
    mkdir_private(&old_home.join("state/rewind/custom-ws/custom-sess"));
    write_private(
        &old_home
            .join("state")
            .join("rewind")
            .join("custom-ws")
            .join("custom-sess")
            .join("manifest.json"),
        &serde_json::to_vec(&synthetic_manifest).unwrap(),
    );

    set_mode(&old_home.join("state"), 0o700);
    set_mode(&old_home.join("state/rewind"), 0o700);

    copy_tree_preserving_modes(&old_home, &new_home);
    let moved_away = temp.path().join("old-home-gone");
    #[expect(
        clippy::disallowed_methods,
        reason = "test moves old home directory away before running relocate"
    )]
    fs::rename(&old_home, &moved_away).unwrap();

    let out = run_chui_relocate(&new_home, &old_home, false);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("worktrees:"), "{stdout}");
    assert!(stdout.contains("bot-groups:"), "{stdout}");
    assert!(stdout.contains("sessions:"), "{stdout}");
    assert!(stdout.contains("rewind:"), "{stdout}");
    assert!(stdout.contains("total:"), "{stdout}");

    let canonical_new_home = fs::canonicalize(&new_home).unwrap();
    let old_canon_str = canonical_old_home.display().to_string();

    let reg_path = new_home.join("worktrees/registry.json");
    #[cfg(unix)]
    assert_eq!(get_mode(&reg_path), 0o600);
    let reg_val: Value = serde_json::from_slice(&fs::read(&reg_path).unwrap()).unwrap();
    let wts = reg_val["worktrees"].as_array().unwrap();
    assert_eq!(
        wts[0]["path"].as_str().unwrap(),
        canonical_new_home
            .join("worktrees")
            .join("external-project-deadbeef")
            .join("20261205-1111")
            .display()
            .to_string()
    );
    assert_eq!(
        wts[0]["project_root"].as_str().unwrap(),
        fs::canonicalize(&ext_project)
            .unwrap()
            .display()
            .to_string()
    );
    assert_eq!(
        wts[1]["path"].as_str().unwrap(),
        canonical_new_home
            .join("bots")
            .join("alpha")
            .join(".tiechui")
            .join("worktrees")
            .join("20261205-2222")
            .display()
            .to_string()
    );
    assert_eq!(
        wts[1]["project_root"].as_str().unwrap(),
        canonical_new_home
            .join("bots")
            .join("alpha")
            .display()
            .to_string()
    );
    assert_eq!(wts[2]["path"].as_str().unwrap(), sibling_prefix_path);
    assert_eq!(
        wts[2]["project_root"].as_str().unwrap(),
        format!("{old_canon_str}2/repo")
    );
    assert_eq!(
        wts[3]["path"].as_str().unwrap(),
        modern_wt_path.display().to_string()
    );

    let new_bot_a_dir = new_home.join("bots/alpha");
    let new_bot_b_dir = new_home.join("bots/beta");
    let new_legacy_wt_dir = new_home.join("worktrees/external-project-deadbeef/20261205-1111");

    let listed_a = tiechui_session::list(&new_home, &new_bot_a_dir, &cancel).unwrap();
    assert_eq!(listed_a.sessions.len(), 2);
    let new_a_parent_path = fs::canonicalize(
        listed_a
            .sessions
            .iter()
            .find(|s| s.header.id == bot_a_parent_id)
            .unwrap()
            .path
            .clone(),
    )
    .unwrap();
    let new_a_fork_info = listed_a
        .sessions
        .iter()
        .find(|s| s.header.id != bot_a_parent_id)
        .unwrap();
    let new_a_fork_path = fs::canonicalize(&new_a_fork_info.path).unwrap();
    assert_eq!(
        new_a_fork_info.header.parent_session.as_deref(),
        Some(new_a_parent_path.as_path())
    );
    assert_eq!(
        new_a_fork_info.header.cwd,
        strip_verbatim(&fs::canonicalize(&new_bot_a_dir).unwrap())
    );
    assert_eq!(
        tiechui_session::meta(&new_a_parent_path)
            .unwrap()
            .title
            .as_deref(),
        Some("Alpha Main")
    );
    assert_eq!(
        split_first_line(&fs::read(&new_a_parent_path).unwrap()).1,
        bot_a_parent_body_before.as_slice()
    );
    assert_eq!(
        split_first_line(&fs::read(&new_a_fork_info.path).unwrap()).1,
        bot_a_fork_body_before.as_slice()
    );
    #[cfg(unix)]
    assert_eq!(get_mode(&new_a_parent_path), 0o600);

    let listed_wt = tiechui_session::list(&new_home, &new_legacy_wt_dir, &cancel).unwrap();
    assert_eq!(listed_wt.sessions.len(), 1);
    assert_eq!(
        listed_wt.sessions[0].path.file_name().unwrap(),
        legacy_wt_sess_file
    );

    let ext_dir = tiechui_session::session_dir(&new_home, &ext_project).unwrap();
    let new_ext_fork_path = ext_dir.join(&ext_fork_file);
    let ext_fork_header = tiechui_session::read_header(&new_ext_fork_path).unwrap();
    assert_eq!(
        ext_fork_header.parent_session.as_deref(),
        Some(
            fs::canonicalize(&ext_dir)
                .unwrap()
                .join(&ext_parent_file)
                .as_path()
        )
    );
    assert_eq!(
        split_first_line(&fs::read(&new_ext_fork_path).unwrap()).1,
        ext_fork_body_before.as_slice()
    );

    let new_group_dir = new_home.join("bot-groups/ops-room");
    let group_json_path = new_group_dir.join("group.json");
    #[cfg(unix)]
    assert_eq!(get_mode(&group_json_path), 0o600);
    let parsed_group: BotGroupDiskRecord =
        serde_json::from_slice(&fs::read(&group_json_path).unwrap()).unwrap();
    let listed_b = tiechui_session::list(&new_home, &new_bot_b_dir, &cancel).unwrap();
    let new_b_path = fs::canonicalize(&listed_b.sessions[0].path).unwrap();

    assert_eq!(
        PathBuf::from(&parsed_group.members[0].session_path),
        new_a_parent_path
    );
    assert_eq!(
        PathBuf::from(&parsed_group.members[1].session_path),
        new_b_path
    );
    assert_eq!(
        PathBuf::from(&parsed_group.threads[0].members[0].session_path),
        new_a_fork_path
    );
    assert_eq!(
        PathBuf::from(&parsed_group.threads[0].members[1].session_path),
        new_b_path
    );
    assert!(Path::new(&parsed_group.members[0].session_path).is_file());
    assert!(Path::new(&parsed_group.threads[0].members[0].session_path).is_file());

    for (log_name, expected_path) in [
        ("messages.jsonl", &new_a_parent_path),
        ("thread-th1.jsonl", &new_a_fork_path),
    ] {
        let log_path = new_group_dir.join(log_name);
        #[cfg(unix)]
        assert_eq!(get_mode(&log_path), 0o600);
        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(
            !raw.contains(&old_canon_str),
            "{log_name} still contains old home"
        );
        let msg: BotGroupMessage = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(PathBuf::from(&msg.turns[0].session_path), *expected_path);
    }

    let new_bot_rewind = RewindStore::new(
        &new_home.join("state/rewind"),
        &new_bot_a_dir,
        &bot_a_parent_id,
    )
    .unwrap();
    let plan = new_bot_rewind
        .plan(&["anchor-1".to_owned()], &cancel)
        .unwrap();
    assert!(plan.target.contains_key("note.txt"));
    assert!(
        !new_home
            .join("state/rewind")
            .join(&old_bot_rewind_ws_name)
            .exists(),
        "old rewind workspace hash dir should be cleaned up"
    );

    let new_ext_rewind =
        RewindStore::new(&new_home.join("state/rewind"), &ext_project, "ext-sess-1").unwrap();
    let ext_plan = new_ext_rewind
        .plan(&["anchor-e".to_owned()], &cancel)
        .unwrap();
    assert!(ext_plan.target.contains_key("readme.md"));

    let syn_val: Value = serde_json::from_slice(
        &fs::read(new_home.join("state/rewind/custom-ws/custom-sess/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        syn_val["root"].as_str().unwrap(),
        canonical_new_home
            .join("worktrees")
            .join("synthetic")
            .display()
            .to_string()
    );

    let doc = run_chui_doctor(&new_home);
    let doc_stdout = String::from_utf8_lossy(&doc.stdout);
    let doc_stderr = String::from_utf8_lossy(&doc.stderr);
    assert_eq!(
        doc.status.code(),
        Some(0),
        "doctor failed!\nstdout:\n{doc_stdout}\nstderr:\n{doc_stderr}"
    );
    assert!(doc_stdout.contains("Doctor: OK"), "{doc_stdout}");

    let snap_before_second = snapshot_tree(&new_home);
    let out2 = run_chui_relocate(&new_home, &old_home, false);
    assert_eq!(out2.status.code(), Some(0));
    let stdout2 = String::from_utf8(out2.stdout).unwrap();
    assert!(
        stdout2.contains("total: 0 paths rewritten, 0 directories moved"),
        "{stdout2}"
    );
    let snap_after_second = snapshot_tree(&new_home);
    assert_eq!(snap_before_second, snap_after_second);
}

#[test]
fn relocate_handles_long_path_hashed_session_dirs_and_profile_flag() {
    let temp = tempfile::tempdir().unwrap();
    let old_home = temp
        .path()
        .join("very-long-old-home-directory-name-0123456789abcdef-0123456789abcdef");
    let new_home = temp
        .path()
        .join("very-long-new-home-directory-name-fedcba9876543210-fedcba9876543210");
    mkdir_private(&old_home);
    let cancel = CancellationToken::new();

    let long_slug = "bot-with-a-very-long-workspace-slug-0123456789abcdef";
    let old_bot_dir = write_bot_fixture(&old_home, "bot-long", long_slug, "LongBot");
    let old_bot_b_dir = write_bot_fixture(&old_home, "bot-short", "short", "ShortBot");

    let mut store = SessionStore::create(&old_home, &old_bot_dir, &cancel).unwrap();
    let e1 = append_user_message(&mut store, "hashed dir test", &cancel);
    let fork = store.fork(&e1, &cancel).unwrap();
    let parent_id = store.header().id.clone();
    let parent_path = store.path().to_path_buf();
    let fork_path = fork.path().to_path_buf();
    let old_encoded_dir = parent_path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        old_encoded_dir.len() > 120 && old_encoded_dir.contains('-'),
        "expected long-path hashed session dir, got {old_encoded_dir}"
    );
    drop(store);
    drop(fork);

    let store_b = SessionStore::create(&old_home, &old_bot_b_dir, &cancel).unwrap();
    let b_id = store_b.header().id.clone();
    let b_path = store_b.path().to_path_buf();
    drop(store_b);

    let group_dir = old_home.join("bot-groups/long-group");
    mkdir_private(&old_home.join("bot-groups"));
    mkdir_private(&group_dir);
    let group = BotGroupDiskRecord {
        id: "bg-long".into(),
        name: "Long Group".into(),
        slug: "long-group".into(),
        model_overrides: Default::default(),
        members: vec![
            BotGroupMember {
                derived: None,
                seat_id: "bot-long".into(),
                session_id: ThreadId(parent_id.clone()),
                session_path: parent_path.display().to_string(),
                stopped_through_seq: 0,
                cursor_event_seq: 0,
            },
            BotGroupMember {
                derived: None,
                seat_id: "bot-short".into(),
                session_id: ThreadId(b_id),
                session_path: b_path.display().to_string(),
                stopped_through_seq: 0,
                cursor_event_seq: 0,
            },
        ],
        released_seats: Vec::new(),
        former_session_ids: Vec::new(),
        threads: Vec::new(),
        max_running_seats: 4,
        reply_mode: BotGroupReplyMode::Mentions,
        sidebar_order: 0,
        revision: 1,
        event_seq: 0,
        latest: None,
        created_at: 1000,
        updated_at: 1000,
    };
    let mut gbytes = serde_json::to_vec_pretty(&group).unwrap();
    gbytes.push(b'\n');
    write_private(&group_dir.join("group.json"), &gbytes);
    write_private(&group_dir.join("messages.jsonl"), b"");

    copy_tree_preserving_modes(&old_home, &new_home);
    fs::remove_dir_all(&old_home).unwrap();

    let from_with_slash = PathBuf::from(format!("{}/", old_home.display()));
    let out = run_chui_relocate(&new_home, &from_with_slash, true);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let new_bot_dir = new_home.join("bots").join(long_slug);
    let expected_dir = tiechui_session::session_dir(&new_home, &new_bot_dir).unwrap();
    let expected_name = expected_dir.file_name().unwrap().to_str().unwrap();
    assert_ne!(expected_name, old_encoded_dir);
    assert!(expected_dir.is_dir());
    assert!(!new_home.join("sessions").join(&old_encoded_dir).exists());

    let listed = tiechui_session::list(&new_home, &new_bot_dir, &cancel).unwrap();
    assert_eq!(listed.sessions.len(), 2);
    let relocated_parent_path = fs::canonicalize(
        &listed
            .sessions
            .iter()
            .find(|s| s.header.id == parent_id)
            .unwrap()
            .path,
    )
    .unwrap();
    let relocated_fork = listed
        .sessions
        .iter()
        .find(|s| s.header.id != parent_id)
        .unwrap();
    assert_eq!(
        relocated_fork.header.parent_session.as_deref(),
        Some(relocated_parent_path.as_path())
    );
    assert_eq!(relocated_fork.path.file_name(), fork_path.file_name());

    let group_after: BotGroupDiskRecord = serde_json::from_slice(
        &fs::read(new_home.join("bot-groups/long-group/group.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        PathBuf::from(&group_after.members[0].session_path),
        relocated_parent_path
    );
    assert!(Path::new(&group_after.members[0].session_path).is_file());

    let doc = run_chui_doctor(&new_home);
    assert_eq!(
        doc.status.code(),
        Some(0),
        "doctor failed: {}",
        String::from_utf8_lossy(&doc.stdout)
    );
}

#[test]
fn relocate_rejects_invalid_targets_and_corrupted_files() {
    let temp = tempfile::tempdir().unwrap();
    let old_home = temp.path().join("old");
    let missing = temp.path().join("does-not-exist");
    mkdir_private(&old_home);

    let out = run_chui_relocate(&missing, &old_home, true);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not exist"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let nested = old_home.join("sub");
    mkdir_private(&nested);
    let out = run_chui_relocate(&nested, &old_home, true);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("must not be inside --from"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let new_home = temp.path().join("new");
    mkdir_private(&new_home);
    let root_path = if cfg!(windows) {
        PathBuf::from(r"C:\")
    } else {
        PathBuf::from("/")
    };
    let out = run_chui_relocate(&new_home, &root_path, true);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("filesystem root"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let empty_env = Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .env("TIECHUI_HOME", "")
        .args(["home", "relocate", "--from"])
        .arg(&old_home)
        .output()
        .unwrap();
    assert_eq!(empty_env.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&empty_env.stderr).contains("TIECHUI_HOME"),
        "stderr: {}",
        String::from_utf8_lossy(&empty_env.stderr)
    );

    write_private(
        &new_home.join("worktrees/registry.json"),
        b"{not valid json",
    );
    let out = run_chui_relocate(&new_home, &old_home, true);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid JSON"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let wt_entries: Vec<_> = fs::read_dir(new_home.join("worktrees"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(wt_entries, vec!["registry.json"]);
}

#[cfg(unix)]
#[test]
fn relocate_preserves_custom_unix_modes_and_handles_symlinked_from_alias() {
    let temp = tempfile::tempdir().unwrap();
    let real_old = temp.path().join("real-old-home");
    let link_old = temp.path().join("link-old-home");
    let new_home = temp.path().join("new-home");
    mkdir_private(&real_old);
    std::os::unix::fs::symlink(&real_old, &link_old).unwrap();

    let bot_dir = write_bot_fixture(&real_old, "bot-1", "alias-bot", "AliasBot");
    let cancel = CancellationToken::new();
    let mut store = SessionStore::create(&real_old, &bot_dir, &cancel).unwrap();
    append_user_message(&mut store, "keep mode", &cancel);
    let sess_file_name = store.path().file_name().unwrap().to_owned();
    let sess_path = store.path().to_path_buf();
    drop(store);

    set_mode(&sess_path, 0o640);
    let canonical_old = fs::canonicalize(&real_old).unwrap();
    let reg = json!({
        "version": 1,
        "worktrees": [{
            "name": "wt-1",
            "path": format!("{}/worktrees/p/wt-1", link_old.display()),
            "project_root": format!("{}/bots/alias-bot", canonical_old.display()),
            "branch": "tiechui/wt-1",
            "base_branch": "main",
            "created_at": 1,
            "post_create": { "status": "none" }
        }]
    });
    let reg_path = real_old.join("worktrees/registry.json");
    write_private(&reg_path, &serde_json::to_vec_pretty(&reg).unwrap());
    set_mode(&reg_path, 0o640);

    copy_tree_preserving_modes(&real_old, &new_home);

    let out = run_chui_relocate(&new_home, &link_old, false);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let new_reg_path = new_home.join("worktrees/registry.json");
    assert_eq!(get_mode(&new_reg_path), 0o640);
    let reg_after: Value = serde_json::from_slice(&fs::read(&new_reg_path).unwrap()).unwrap();
    let canonical_new = fs::canonicalize(&new_home).unwrap();
    assert_eq!(
        reg_after["worktrees"][0]["path"].as_str().unwrap(),
        format!("{}/worktrees/p/wt-1", canonical_new.display())
    );
    assert_eq!(
        reg_after["worktrees"][0]["project_root"].as_str().unwrap(),
        format!("{}/bots/alias-bot", canonical_new.display())
    );

    let new_bot_dir = new_home.join("bots/alias-bot");
    let new_sess_path = tiechui_session::session_dir(&new_home, &new_bot_dir)
        .unwrap()
        .join(&sess_file_name);
    assert!(new_sess_path.is_file());
    assert_eq!(get_mode(&new_sess_path), 0o640);

    #[cfg(target_os = "macos")]
    {
        let alias_home = temp.path().join("alias-src");
        let dest_home = temp.path().join("alias-dst");
        mkdir_private(&alias_home);
        mkdir_private(&dest_home);
        let canon_alias = fs::canonicalize(&alias_home).unwrap();
        let uncanon_str = alias_home.display().to_string();
        if canon_alias.display().to_string() != uncanon_str {
            let reg = json!({
                "version": 1,
                "worktrees": [{
                    "name": "wt-alias",
                    "path": format!("{uncanon_str}/worktrees/p/wt-alias"),
                    "project_root": format!("{uncanon_str}/bots/b"),
                    "branch": "tiechui/wt-alias",
                    "base_branch": "main",
                    "created_at": 1,
                    "post_create": { "status": "none" }
                }]
            });
            write_private(
                &dest_home.join("worktrees/registry.json"),
                &serde_json::to_vec_pretty(&reg).unwrap(),
            );
            fs::remove_dir_all(&alias_home).unwrap();
            let out = run_chui_relocate(&dest_home, &canon_alias, true);
            assert_eq!(
                out.status.code(),
                Some(0),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: Value = serde_json::from_slice(
                &fs::read(dest_home.join("worktrees/registry.json")).unwrap(),
            )
            .unwrap();
            let canon_dest = fs::canonicalize(&dest_home).unwrap();
            assert_eq!(
                parsed["worktrees"][0]["path"].as_str().unwrap(),
                format!("{}/worktrees/p/wt-alias", canon_dest.display())
            );
        }
    }
}

fn run_chui_relocate_json(home: &Path, from: &Path) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chui"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("TIECHUI_HOME", home)
        .args(["home", "relocate", "--from"])
        .arg(from)
        .arg("--json");
    cmd.output().unwrap()
}

#[test]
fn relocate_json_emits_session_dir_renames_and_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let old_home = temp.path().join("o");
    let new_home = temp.path().join("n");
    mkdir_private(&old_home);
    let cancel = CancellationToken::new();

    let normal_bot_dir = write_bot_fixture(&old_home, "bot-normal", "b", "NormalBot");
    let mut normal_store = SessionStore::create(&old_home, &normal_bot_dir, &cancel).unwrap();
    append_user_message(&mut normal_store, "normal bot session", &cancel);
    let old_normal_dir = normal_store
        .path()
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        old_normal_dir.len() <= 120,
        "expected unhashed percent-encoded bot dir, got {old_normal_dir}"
    );
    drop(normal_store);

    let long_wt_dir = old_home
        .join("worktrees")
        .join("very-long-legacy-worktree-project-0123456789abcdef-0123456789abcdef")
        .join("20261205-wt1-0123456789abcdef");
    mkdir_private(&old_home.join("worktrees"));
    mkdir_private(long_wt_dir.parent().unwrap());
    mkdir_private(&long_wt_dir);
    let mut hashed_store = SessionStore::create(&old_home, &long_wt_dir, &cancel).unwrap();
    append_user_message(&mut hashed_store, "hashed worktree session", &cancel);
    let old_hashed_dir = hashed_store
        .path()
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        old_hashed_dir.len() > 120 && old_hashed_dir.contains('-'),
        "expected long-path FNV-1a hashed dir, got {old_hashed_dir}"
    );
    drop(hashed_store);

    let registry = json!({
        "version": 1,
        "worktrees": [{
            "name": "20261205-wt1",
            "path": fs::canonicalize(&long_wt_dir).unwrap().display().to_string(),
            "project_root": temp.path().join("repo").display().to_string(),
            "branch": "tiechui/20261205-wt1",
            "base_branch": "main",
            "created_at": 1000,
            "post_create": { "status": "none" }
        }]
    });
    write_private(
        &old_home.join("worktrees/registry.json"),
        &serde_json::to_vec_pretty(&registry).unwrap(),
    );

    copy_tree_preserving_modes(&old_home, &new_home);
    fs::remove_dir_all(&old_home).unwrap();

    let out = run_chui_relocate_json(&new_home, &old_home);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let canonical_new = strip_verbatim(&fs::canonicalize(&new_home).unwrap());
    assert_eq!(
        parsed["target_home"].as_str().unwrap(),
        canonical_new.display().to_string()
    );

    let new_normal_dir = tiechui_session::session_dir(&new_home, &new_home.join("bots/b"))
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let new_hashed_dir = tiechui_session::session_dir(
        &new_home,
        &new_home
            .join("worktrees")
            .join("very-long-legacy-worktree-project-0123456789abcdef-0123456789abcdef")
            .join("20261205-wt1-0123456789abcdef"),
    )
    .unwrap()
    .file_name()
    .unwrap()
    .to_str()
    .unwrap()
    .to_owned();
    assert_ne!(new_normal_dir, old_normal_dir);
    assert_ne!(new_hashed_dir, old_hashed_dir);

    let renames = parsed["session_dir_renames"].as_object().unwrap();
    assert_eq!(
        renames.get(&old_normal_dir).and_then(Value::as_str),
        Some(new_normal_dir.as_str())
    );
    assert_eq!(
        renames.get(&old_hashed_dir).and_then(Value::as_str),
        Some(new_hashed_dir.as_str())
    );
    assert_eq!(parsed["worktrees"]["files_rewritten"].as_u64(), Some(1));
    assert_eq!(parsed["worktrees"]["paths_rewritten"].as_u64(), Some(1));
    assert_eq!(parsed["bot_groups"]["files_rewritten"].as_u64(), Some(0));
    assert_eq!(parsed["bot_groups"]["paths_rewritten"].as_u64(), Some(0));
    assert_eq!(parsed["sessions"]["dirs_renamed"].as_u64(), Some(2));
    assert_eq!(parsed["sessions"]["files_rewritten"].as_u64(), Some(2));
    assert_eq!(parsed["sessions"]["paths_rewritten"].as_u64(), Some(2));
    assert_eq!(parsed["rewind"]["dirs_moved"].as_u64(), Some(0));
    assert_eq!(parsed["rewind"]["files_rewritten"].as_u64(), Some(0));
    assert_eq!(parsed["rewind"]["paths_rewritten"].as_u64(), Some(0));
    assert_eq!(parsed["total_paths"].as_u64(), Some(3));
    assert_eq!(parsed["total_dirs"].as_u64(), Some(2));

    let snap_before_second = snapshot_tree(&new_home);
    let out2 = run_chui_relocate_json(&new_home, &old_home);
    assert_eq!(out2.status.code(), Some(0));
    let parsed2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(parsed2["total_paths"].as_u64(), Some(0));
    assert_eq!(parsed2["total_dirs"].as_u64(), Some(0));
    assert_eq!(parsed2["sessions"]["dirs_renamed"].as_u64(), Some(0));
    assert_eq!(parsed2["worktrees"]["paths_rewritten"].as_u64(), Some(0));
    assert_eq!(snap_before_second, snapshot_tree(&new_home));
}
