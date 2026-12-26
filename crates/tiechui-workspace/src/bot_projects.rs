use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tiechui_protocol::BotProjectEntry;

use crate::bots::{
    BOTS_LOCK_FILENAME, BotError, BotResult, bots_root, ensure_bots_root, is_under_bots_root,
    with_bot_file_lock, write_atomic_file,
};
use crate::ports::{clean_path, resolve_existing_prefix};
use crate::worktree::git_common_dir;

pub const BOT_PROJECTS_FILENAME: &str = "projects.json";
const BOT_PROJECTS_VERSION: u64 = 1;

pub fn bot_projects_file_path(home: &Path) -> BotResult<PathBuf> {
    Ok(bots_root(home)?.join(BOT_PROJECTS_FILENAME))
}

pub fn sync_bot_projects(
    home: &Path,
    incoming: &[BotProjectEntry],
    env: &BTreeMap<String, String>,
) -> BotResult<Vec<BotProjectEntry>> {
    let root = ensure_bots_root(home)?;
    with_bot_file_lock(&root.join(BOTS_LOCK_FILENAME), || {
        let open_projects = normalize_open_projects(home, incoming);
        let normalized: Vec<BotProjectEntry> = open_projects
            .iter()
            .filter(|entry| git_common_dir(Path::new(&entry.path), env).is_ok())
            .cloned()
            .collect();
        let mut bytes = serde_json::to_vec_pretty(&json!({
            "version": BOT_PROJECTS_VERSION,
            "projects": &normalized,
            "open_projects": &open_projects,
        }))?;
        bytes.push(b'\n');
        write_atomic_file(&root.join(BOT_PROJECTS_FILENAME), &bytes, true)?;
        Ok(normalized)
    })
}

pub(crate) fn read_bot_json_value(path: &Path, label: &str) -> BotResult<Option<Value>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(BotError::internal(format!("{label}: {err}"))),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(BotError::invalid(format!("{label} must be a regular file")));
    }
    let bytes = fs::read(path).map_err(|err| BotError::internal(format!("{label}: {err}")))?;
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|_| BotError::invalid(format!("invalid {label} schema")))?;
    Ok(Some(root))
}

fn is_valid_bot_project_path(home: &Path, raw_path: &str) -> bool {
    let p = Path::new(raw_path);
    p.is_absolute() && p.is_dir() && !is_under_bots_root(home, p)
}

pub fn load_bot_projects(home: &Path) -> BotResult<Vec<BotProjectEntry>> {
    load_bot_projects_field(home, false)
}

pub fn load_bot_open_projects(home: &Path) -> BotResult<Vec<BotProjectEntry>> {
    load_bot_projects_field(home, true)
}

fn load_bot_projects_field(home: &Path, prefer_open: bool) -> BotResult<Vec<BotProjectEntry>> {
    let path = bot_projects_file_path(home)?;
    let Some(root) = read_bot_json_value(&path, "bots/projects.json")? else {
        return Ok(Vec::new());
    };
    if root.get("version").and_then(Value::as_u64) != Some(BOT_PROJECTS_VERSION) {
        return Err(BotError::invalid(
            "unsupported bots/projects.json schema version",
        ));
    }
    let projects_val = if prefer_open {
        root.get("open_projects").or_else(|| root.get("projects"))
    } else {
        root.get("projects")
    }
    .cloned()
    .ok_or_else(|| BotError::invalid("invalid bots/projects.json schema"))?;
    let projects: Vec<BotProjectEntry> = serde_json::from_value(projects_val)
        .map_err(|_| BotError::invalid("invalid bots/projects.json schema"))?;
    Ok(projects
        .into_iter()
        .filter(|entry| is_valid_bot_project_path(home, &entry.path))
        .collect())
}

pub fn resolve_registered_bot_project(
    home: &Path,
    query: &str,
    env: &BTreeMap<String, String>,
) -> BotResult<BotProjectEntry> {
    let needle = query.trim();
    if needle.is_empty() {
        return Err(BotError::invalid("project must not be empty"));
    }
    let registered = load_bot_projects(home)?;
    if registered.is_empty() {
        return Err(BotError::invalid(
            "no open Git projects are registered on this host; open a Git project in the desktop workspace first",
        ));
    }
    let matched = find_project_match(&registered, needle)?;
    let root_path = Path::new(&matched.path);
    if git_common_dir(root_path, env).is_err() {
        return Err(BotError::invalid(format!(
            "registered project '{}' ({}) is not a valid Git repository",
            matched.name, matched.path
        )));
    }
    Ok(matched)
}

fn find_project_match(registered: &[BotProjectEntry], needle: &str) -> BotResult<BotProjectEntry> {
    if let Some(by_id) = registered.iter().find(|p| p.id == needle) {
        return Ok(by_id.clone());
    }
    let query_path = Path::new(needle);
    if query_path.is_absolute() {
        let target_key = resolve_existing_prefix(&clean_path(query_path));
        if let Some(by_path) = registered.iter().find(|p| {
            crate::win_path::paths_equal(&resolve_existing_prefix(Path::new(&p.path)), &target_key)
        }) {
            return Ok(by_path.clone());
        }
    }
    let lower = needle.to_lowercase();
    let name_hits: Vec<&BotProjectEntry> = registered
        .iter()
        .filter(|p| p.name.to_lowercase() == lower)
        .collect();
    match name_hits.as_slice() {
        [single] => Ok((*single).clone()),
        [] => Err(BotError::invalid(format!(
            "project '{needle}' is not in the registered same-host open Git projects ({})",
            registered
                .iter()
                .map(|p| format!("{} [{}]", p.name, p.path))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        many => Err(BotError::invalid(format!(
            "project name '{needle}' is ambiguous on this host; specify path or id ({})",
            many.iter()
                .map(|p| format!("{}: {}", p.id, p.path))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn normalize_open_projects(home: &Path, incoming: &[BotProjectEntry]) -> Vec<BotProjectEntry> {
    let mut seen_paths: Vec<PathBuf> = Vec::new();
    let mut out = Vec::new();
    for item in incoming {
        let raw_path = item.path.trim();
        let path = Path::new(raw_path);
        if raw_path.is_empty() || !path.is_absolute() || !path.is_dir() {
            continue;
        }
        let cleaned = clean_path(path);
        if is_under_bots_root(home, &cleaned) {
            continue;
        }
        let resolved = resolve_existing_prefix(&cleaned);
        if seen_paths
            .iter()
            .any(|prev| crate::win_path::paths_equal(prev, &resolved))
        {
            continue;
        }
        seen_paths.push(resolved);
        let fallback_name = cleaned
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project");
        let name = {
            let trimmed = item.name.trim();
            if trimmed.is_empty() {
                fallback_name.to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let id = {
            let trimmed = item.id.trim();
            if trimmed.is_empty() {
                cleaned.display().to_string()
            } else {
                trimmed.to_owned()
            }
        };
        out.push(BotProjectEntry {
            id,
            name,
            path: cleaned.display().to_string(),
        });
    }
    out
}

pub fn render_bot_projects_fragment(
    projects_path: &Path,
    projects: &[BotProjectEntry],
    escape_attr: impl Fn(&str) -> String,
    escape_body: impl Fn(&str) -> String,
) -> Option<String> {
    if projects.is_empty() {
        return None;
    }
    let list = projects
        .iter()
        .map(|p| format!("- {} (id: {}, path: {})", p.name, p.id, p.path))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "<bot_projects path=\"{}\">\n当前执行主机已打开的可派发项目（在其他项目工作时调用 `session_start` 并指定 `project`，默认新建 Worktree，传 `worktree: false` 可直接在项目目录工作；你的工作目录保持在当前 Bot 主目录）。对未授权的项目调用 `session_start`、`session_send` 或 `session_switch_runtime` 时会先向用户请求授权，工具会立即返回 `waiting_for_user`，此时请直接结束本回合且不要重试，等通知送达结果。\n{}\n</bot_projects>",
        escape_attr(&projects_path.display().to_string()),
        escape_body(&list),
    ))
}

pub fn render_agents_worktree_section(projects: &[BotProjectEntry]) -> String {
    let project_lines = if projects.is_empty() {
        "- （当前暂无已同步的同机 Git 项目）".to_owned()
    } else {
        projects
            .iter()
            .map(|p| format!("- `{}`：`{}`（ID：`{}`）", p.name, p.path, p.id))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "\n## 同机会话与跨项目派发\n\n你的工作目录始终保持在当前 Bot 主目录。原生与外部 Runtime 均直接提供以下工具，不再通过命令行执行：\n\n- 跨项目派发：调用 `session_start` 在其他项目派发新会话；必须指定 `project`（可用 `session_targets` 查看可派发项目与 Runtime），默认新建 Worktree，传 `worktree: false` 可直接在项目目录工作。\n- 查看会话：调用 `session_list` 与 `session_read` 查看本机其他会话。\n- 指挥会话：调用 `session_send`、`session_stop`、`session_switch_runtime` 发消息、停止或切换 Runtime；不要对当前会话自身执行。\n- 交接给其他 Bot：当用户要求或这项工作属于同机另一个 Bot 时，调用 `handoff_to_bot` 交接，结果会以通知送达。\n- 项目授权：对未授权的项目调用 `session_start`、`session_send` 或 `session_switch_runtime` 时会先向用户请求授权，工具会立即返回 `waiting_for_user`，此时请直接结束本回合且不要重试，等通知送达结果。\n- 通知与审批：派出会话结束后会自动送达通知，不要轮询；派出会话的权限与确认审批由用户在界面处理。\n\n### 同机可派发项目\n\n{project_lines}\n"
    )
}

pub fn render_agents_tasks_section(open_projects: &[BotProjectEntry]) -> String {
    let project_lines = if open_projects.is_empty() {
        "- （当前暂无已同步的同机已打开项目）".to_owned()
    } else {
        open_projects
            .iter()
            .map(|p| format!("- `{}`：`{}`", p.name, p.path))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "\n## 统一任务（Tasks）管理\n\n跨回合任务统一在任务面板中管理（状态：`todo | in_progress | in_review | done | canceled`，优先级：`none | low | medium | high | urgent`）。原生 `chui` 会话直接调用免审批内置工具 `task_list`、`task_show`、`task_add`、`task_update`；外部 Runtime（Codex / Claude Code / Antigravity）会话通过 `\"$TIECHUI_TASK_CHUI\" task` 子命令操作（不提供永久删除入口）：\n\n- 作用域规则：Bot 会话省略 `--project` 时默认操作当前 Bot 任务（传 `--project <项目路径>` 操作对应同机已打开项目任务，传 `--bot` 显式指定当前 Bot 任务）。\n- 列举任务：`\"$TIECHUI_TASK_CHUI\" task list [--project <项目路径> | --bot] [--status todo|in_progress|in_review|done|canceled] [--json]`\n- 查看详情：`\"$TIECHUI_TASK_CHUI\" task show <#编号或ID> [--project <项目路径> | --bot] [--json]`\n- 创建任务：`\"$TIECHUI_TASK_CHUI\" task add [--project <项目路径> | --bot] --title \"<标题>\" [--description \"<说明>\"] [--status todo|in_progress|in_review|done|canceled] [--priority none|low|medium|high|urgent] [--label \"<标签>\"] [--step \"<子步骤>\"] [--steps-json '<JSON>'] [--json]`\n- 更新任务：`\"$TIECHUI_TASK_CHUI\" task update <#编号或ID> [--project <项目路径> | --bot] [--title \"<标题>\"] [--description \"<说明>\"] [--status <状态>] [--priority <优先级>] [--label \"<标签>\"] [--labels-json '<JSON>'] [--step \"<子步骤>\"] [--steps-json '<JSON>'] [--json]`\n\n### 同机已打开项目\n\n{project_lines}\n"
    )
}
