#![allow(clippy::unwrap_used)]

use tiechui_model::{Content, Message, ModelId, Role};
use tiechui_session::{EntryKind, ModelRef, SessionStore, list_in, summaries, summaries_in};
use tokio_util::sync::CancellationToken;

fn msg_entry(role: Role, text: &str, model: Option<ModelRef>) -> EntryKind {
    EntryKind::Message {
        message: Message {
            role,
            content: vec![Content::Text {
                text: text.into(),
                opaque: None,
            }],
            opaque: None,
        },
        usage: None,
        model,
        stop_reason: None,
        reasoning: None,
        details: None,
    }
}

fn seed_session(home: &std::path::Path, cwd: &std::path::Path, prompt: &str) {
    let cancel = CancellationToken::new();
    let mut store = SessionStore::create(home, cwd, &cancel).unwrap();
    store
        .append(msg_entry(Role::User, prompt, None), &cancel)
        .unwrap();
    let model = ModelRef {
        provider: "p".into(),
        model: ModelId("m".into()),
    };
    store
        .append(msg_entry(Role::Assistant, "ok", Some(model)), &cancel)
        .unwrap();
}

#[test]
fn summaries_in_merges_project_and_worktree_dirs_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    let wt_one = temp.path().join("wt-one");
    let wt_two = temp.path().join("wt-two");
    let unrelated = temp.path().join("unrelated");
    for dir in [&project, &wt_one, &wt_two, &unrelated] {
        std::fs::create_dir_all(dir).unwrap();
    }

    seed_session(&home, &project, "in project root");
    seed_session(&home, &wt_one, "in wt one");
    seed_session(&home, &wt_two, "in wt two");
    seed_session(&home, &unrelated, "in unrelated");

    std::fs::remove_dir_all(&wt_two).unwrap();

    let cancel = CancellationToken::new();
    let canonical_project = project.canonicalize().unwrap();
    let (found, diagnostics) = summaries_in(
        &home,
        &[
            project.clone(),
            canonical_project,
            wt_one.clone(),
            wt_two.clone(),
        ],
        &cancel,
    )
    .unwrap();
    assert!(diagnostics.is_empty(), "diagnostics: {diagnostics:?}");
    let mut messages: Vec<_> = found.iter().map(|s| s.first_message.as_str()).collect();
    messages.sort_unstable();
    assert_eq!(messages, ["in project root", "in wt one", "in wt two"]);
}

fn seed_runtime_session(
    home: &std::path::Path,
    cwd: &std::path::Path,
    runtime: &str,
    prompt: &str,
) -> String {
    let cancel = CancellationToken::new();
    let mut store =
        SessionStore::create_for_runtime(home, cwd, Some(runtime), false, None, &cancel).unwrap();
    store
        .append(msg_entry(Role::User, prompt, None), &cancel)
        .unwrap();
    store.header().id.clone()
}

#[test]
fn resume_list_in_merges_worktrees_and_preserves_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    let wt_live = temp.path().join("wt-live");
    let wt_gone = temp.path().join("wt-gone");
    let unrelated = temp.path().join("unrelated");
    for dir in [&project, &wt_live, &wt_gone, &unrelated] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let cancel = CancellationToken::new();
    let root_id = SessionStore::create(&home, &project, &cancel)
        .unwrap()
        .header()
        .id
        .clone();
    let wt_live_id = seed_runtime_session(&home, &wt_live, "codex", "codex in wt");
    let wt_gone_id = SessionStore::create(&home, &wt_gone, &cancel)
        .unwrap()
        .header()
        .id
        .clone();
    let _unrelated_id = SessionStore::create(&home, &unrelated, &cancel)
        .unwrap()
        .header()
        .id
        .clone();
    std::fs::remove_dir_all(&wt_gone).unwrap();

    let canonical_project = project.canonicalize().unwrap();
    let listed = list_in(
        &home,
        &[project, canonical_project, wt_live, wt_gone],
        &cancel,
    )
    .unwrap();
    assert!(listed.diagnostics.is_empty(), "{:?}", listed.diagnostics);
    let mut got: Vec<(String, Option<String>)> = listed
        .sessions
        .into_iter()
        .map(|s| (s.header.id, s.header.runtime))
        .collect();
    got.sort();
    let mut expected = vec![
        (root_id, None),
        (wt_live_id, Some("codex".into())),
        (wt_gone_id, None),
    ];
    expected.sort();
    assert_eq!(got, expected);
}

#[test]
fn resume_summaries_preserve_runtime_across_cache_hits() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();

    let codex_id = seed_runtime_session(&home, &project, "codex", "from codex");
    seed_session(&home, &project, "from chui");

    let cancel = CancellationToken::new();
    for pass in 0..2 {
        let (found, diags) = summaries(&home, Some(&project), &cancel).unwrap();
        assert!(diags.is_empty(), "pass {pass}: {diags:?}");
        let codex = found
            .iter()
            .find(|s| s.header.id == codex_id)
            .expect("codex summary present");
        assert_eq!(
            codex.header.runtime.as_deref(),
            Some("codex"),
            "pass {pass}"
        );
        let native = found
            .iter()
            .find(|s| s.header.id != codex_id)
            .expect("native summary present");
        assert_eq!(native.header.runtime, None, "pass {pass}");
    }
}
