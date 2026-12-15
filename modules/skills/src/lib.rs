//! Skill metadata discovery and prompt catalogs.

mod discovery;
mod frontmatter;
mod window;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tiechui_plugin_api::model::{Content, Message, Role};
use tiechui_plugin_api::protocol::{
    CommandInfo, InputContent, RESOURCE_PICKER_EVENT, ResourceKind, ResourcePickerRequest,
    literal_dollar, reference_start,
};
use tiechui_plugin_api::{
    BranchView, CancellationToken, Command, CommandSession, Compactor, ContextProvider, Module,
    ModuleConfig, Registry, RestoreContext, RestoredContext, RuntimeEvent, RuntimeExtension,
    RuntimeOutput, SessionEffect, ToolError, TurnInput, async_trait, resolve_tool_path, serde_json,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Root {
    pub path: PathBuf,
    pub source: &'static str,
}

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub root: Root,
    pub disable_model_invocation: bool,
    pub(crate) content_hash: String,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub kind: &'static str,
    pub path: PathBuf,
    pub message: String,
}

impl Diagnostic {
    fn warning(path: &Path, message: impl Into<String>) -> Self {
        Self {
            kind: "warning",
            path: path.to_owned(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SkillsModule {
    pub skills: Vec<Skill>,
    pub diagnostics: Vec<Diagnostic>,
    roots: Option<Vec<Root>>,
    symlink_policy: discovery::SymlinkPolicy,
    file_cache: discovery::SkillFileCache,
}

impl SkillsModule {
    /// Run on a blocking worker; `user_home` and `config_home` are supplied by the host.
    pub fn load(
        cwd: &Path,
        user_home: &Path,
        config_home: &Path,
        project_trusted: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        check(cancel)?;
        let shared = [".agents/skills", ".claude/skills"];
        let mut root_specs: Vec<(Root, PathBuf)> = shared
            .iter()
            .map(|path| {
                (
                    Root {
                        path: user_home.join(path),
                        source: "user",
                    },
                    user_home.to_path_buf(),
                )
            })
            .collect();
        root_specs.push((
            Root {
                path: config_home.join("skills"),
                source: "user",
            },
            config_home.to_path_buf(),
        ));
        let mut result = Self::default();
        for path in shared.iter().copied().map(|path| cwd.join(path)) {
            if project_trusted {
                root_specs.push((
                    Root {
                        path,
                        source: "project",
                    },
                    cwd.to_path_buf(),
                ));
            } else if path.exists() {
                result.diagnostics.push(Diagnostic::warning(
                    &path,
                    "skipping untrusted project skills",
                ));
            }
        }
        let (symlink_policy, file_cache) = discovery::load(&root_specs, &mut result, cancel)?;
        result.roots = Some(root_specs.into_iter().map(|(root, _)| root).collect());
        result.symlink_policy = symlink_policy;
        result.file_cache = file_cache;
        Ok(result)
    }

    pub fn catalog(&self) -> String {
        render_catalog(&self.skills, false)
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "skills": self.skills.iter().map(|skill| serde_json::json!({
                "name": skill.name, "description": skill.description, "path": skill.path,
                "root": skill.root.path, "source": skill.root.source,
                "disable_model_invocation": skill.disable_model_invocation,
            })).collect::<Vec<_>>(),
            "diagnostics": self.diagnostics.iter().map(|diagnostic| serde_json::json!({
                "type": diagnostic.kind, "path": diagnostic.path, "message": diagnostic.message,
            })).collect::<Vec<_>>(),
        })
    }
}

impl Module for SkillsModule {
    fn id(&self) -> &'static str {
        "skills"
    }

    fn register(&self, registry: &mut Registry, config: &ModuleConfig) -> Result<(), ToolError> {
        let mut module = self.clone();
        let disabled: HashSet<String> = config.skills.disabled.iter().cloned().collect();
        module
            .skills
            .retain(|skill| !disabled.contains(&skill.name));
        let controller = Arc::new(SkillWindowController::new(
            module.skills.clone(),
            self.roots.clone(),
            self.symlink_policy.clone(),
            self.file_cache.clone(),
            disabled,
            config.skills.omit_descriptions,
        ));
        registry.register_resources(Arc::new(SkillResources(controller.clone())));
        registry.register_context_provider(Arc::new(SkillWindowContext(controller.clone())));
        registry.register_runtime(Arc::new(SkillWindowRuntime(controller.clone())));
        registry.register_compactor(Arc::new(SkillWindowCompactor(controller)));
        registry.register_command(Arc::new(ListCommand(module)));
        Ok(())
    }
}

const SOURCE: &str = "skills";

/// Re-reads skills the model loaded in the summarized history, latest first, unless the
/// retained history still holds the same content.
#[async_trait]
impl Compactor for SkillsModule {
    async fn restore(
        &self,
        context: &RestoreContext,
        cancel: CancellationToken,
    ) -> Result<Vec<RestoredContext>, ToolError> {
        let policy = self
            .roots
            .as_deref()
            .map(|roots| (roots, &self.symlink_policy));
        restore_skills(&self.skills, policy, context, cancel)
    }
}

fn restore_skills(
    available: &[Skill],
    policy: Option<(&[Root], &discovery::SymlinkPolicy)>,
    context: &RestoreContext,
    cancel: CancellationToken,
) -> Result<Vec<RestoredContext>, ToolError> {
    let loaded: HashSet<_> = results(&context.summarized)
        .filter(|(_, error, _)| !error)
        .map(|(id, _, _)| id)
        .collect();
    let activated = context
        .summarized
        .iter()
        .rev()
        .flat_map(|message| message.content.iter().rev())
        .filter_map(|part| match part {
            Content::ToolCall(call) if call.name == "read" && loaded.contains(&call.id) => {
                resolve_tool_path(call.arguments["path"].as_str()?, &context.lifecycle.cwd).ok()
            }
            _ => None,
        });
    let previous = context
        .previous
        .iter()
        .filter(|item| item.source == SOURCE)
        .filter_map(|item| resolve_tool_path(&item.key, &context.lifecycle.cwd).ok());
    let skills: Vec<_> = available
        .iter()
        .filter_map(|skill| {
            let path = resolve_tool_path(&skill.path.to_string_lossy(), &context.lifecycle.cwd);
            Some((path.ok()?, skill))
        })
        .collect();
    let retained: Vec<_> = results(&context.retained)
        .map(|(_, _, text)| text)
        .collect();
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for path in activated.chain(previous) {
        check(&cancel)?;
        let Some((_, skill)) = skills.iter().find(|(candidate, _)| *candidate == path) else {
            continue;
        };
        if !seen.insert(path) {
            continue;
        }
        if let Some((roots, symlink_policy)) = policy
            && discovery::verify_skill_path_allowed(skill, roots, symlink_policy).is_err()
        {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&skill.path) else {
            continue;
        };
        let body = body.trim();
        if body.is_empty() || retained.iter().any(|text| text.contains(body)) {
            continue;
        }
        if let Some(text) = fit(skill, body, context) {
            items.push(RestoredContext {
                source: SOURCE.into(),
                key: skill.path.to_string_lossy().into_owned(),
                version: format!("sha256:{:x}", Sha256::digest(body)),
                text,
            });
        }
    }
    Ok(items)
}

/// Tool results as call ID, error flag and text.
fn results(
    messages: &[tiechui_plugin_api::model::Message],
) -> impl Iterator<Item = (&String, bool, String)> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            Content::ToolResult(result) => Some((
                &result.call_id,
                result.is_error,
                result
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        Content::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            )),
            _ => None,
        })
}

/// The longest prefix of `body` whose rendering fits the per-item budget.
fn fit(skill: &Skill, body: &str, context: &RestoreContext) -> Option<String> {
    let location = skill.path.to_string_lossy();
    let render = |end: usize| {
        let note = if end < body.len() {
            format!("\n[Truncated; read {location} for the full instructions.]")
        } else {
            String::new()
        };
        format!(
            "<skill name=\"{}\" location=\"{}\">\n{}{note}\n</skill>",
            escape_xml(&skill.name),
            escape_xml(&location),
            &body[..end]
        )
    };
    let ends: Vec<_> = body
        .char_indices()
        .map(|(index, c)| index + c.len_utf8())
        .collect();
    let fits = |count: usize| (context.estimate)(&render(ends[count - 1])) <= context.item_tokens;
    let (mut low, mut high) = (0, ends.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    (low > 0).then(|| render(ends[low - 1]))
}

/// `/skills`: the loaded skills with their sources, then discovery warnings.
struct ListCommand(SkillsModule);

#[async_trait]
impl Command for ListCommand {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "skills".into(),
            description: "Select a skill to insert into the draft".into(),
            argument_hint: None,
            kind: Default::default(),
        }
    }

    fn interactive(&self) -> bool {
        true
    }
    fn allows_busy(&self, _: &str) -> bool {
        true
    }

    async fn session_run(
        &self,
        arguments: &str,
        session: CommandSession,
        cancel: CancellationToken,
    ) -> Result<String, ToolError> {
        check(&cancel)?;
        if !arguments.trim().is_empty() {
            return self.run(arguments, cancel).await;
        }
        session
            .host
            .apply(SessionEffect::Emit {
                kind: RESOURCE_PICKER_EVENT.into(),
                data: serde_json::to_value(ResourcePickerRequest {
                    kind: ResourceKind::Skill,
                })
                .map_err(|e| ToolError(e.to_string()))?,
            })
            .await?;
        Ok(String::new())
    }

    async fn run(&self, _: &str, _: CancellationToken) -> Result<String, ToolError> {
        let mut lines: Vec<String> = self
            .0
            .skills
            .iter()
            .map(|skill| {
                let manual = if skill.disable_model_invocation {
                    " · manual only"
                } else {
                    ""
                };
                format!(
                    "{} · {}{manual}\n  {}",
                    skill.name,
                    skill.root.source,
                    skill.path.display()
                )
            })
            .collect();
        if lines.is_empty() {
            lines.push("No skills loaded.".into());
        }
        lines.extend(self.0.diagnostics.iter().map(|diagnostic| {
            format!(
                "{}: {}: {}",
                diagnostic.kind,
                diagnostic.path.display(),
                diagnostic.message
            )
        }));
        Ok(lines.join("\n"))
    }
}

#[async_trait]
impl ContextProvider for SkillsModule {
    fn describe(&self, fragments: &[String]) -> Vec<tiechui_plugin_api::PromptFragment> {
        describe_fragments(fragments)
    }

    async fn fragments(
        &self,
        input: &TurnInput,
        cancel: CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        check(&cancel)?;
        let catalog = self.catalog();
        check(&cancel)?;
        let mut fragments = if catalog.is_empty() {
            Vec::new()
        } else {
            vec![catalog]
        };
        let policy = self
            .roots
            .as_deref()
            .map(|roots| (roots, &self.symlink_policy));
        append_selected_skills(&self.skills, input, policy, &cancel, &mut fragments).await?;
        check(&cancel)?;
        Ok(fragments)
    }
}

fn render_catalog(skills: &[Skill], omit_descriptions: bool) -> String {
    let mut catalog = String::new();
    for skill in skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
    {
        if catalog.is_empty() {
            if omit_descriptions {
                catalog.push_str("\n\nThe following skills provide specialized instructions for specific tasks.\nUse the read tool to load a skill's file when the task matches its name.\nWhen a skill file references a relative path, resolve it against the skill directory (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.\n\n<available_skills>");
            } else {
                catalog.push_str("\n\nThe following skills provide specialized instructions for specific tasks.\nUse the read tool to load a skill's file when the task matches its description.\nWhen a skill file references a relative path, resolve it against the skill directory (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.\n\n<available_skills>");
            }
        }
        if omit_descriptions {
            catalog.push_str(&format!(
                "\n  <skill>\n    <name>{}</name>\n    <location>{}</location>\n  </skill>",
                escape_xml(&skill.name),
                escape_xml(&skill.path.to_string_lossy()),
            ));
        } else {
            catalog.push_str(&format!(
                "\n  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>",
                escape_xml(&skill.name),
                escape_xml(&skill.description),
                escape_xml(&skill.path.to_string_lossy()),
            ));
        }
    }
    if !catalog.is_empty() {
        catalog.push_str("\n</available_skills>");
    }
    catalog
}

fn describe_fragments(fragments: &[String]) -> Vec<tiechui_plugin_api::PromptFragment> {
    fragments
        .iter()
        .map(|text| tiechui_plugin_api::PromptFragment {
            label: "skills".into(),
            category: "Skills".into(),
            source: if text.starts_with("<selected_skill ") {
                "Explicit skill selection"
            } else {
                "Loaded skill catalog"
            }
            .into(),
            text: text.clone(),
            references: vec![],
        })
        .collect()
}

async fn read_skill_file(
    skill: &Skill,
    policy: Option<(&[Root], &discovery::SymlinkPolicy)>,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    use tokio::io::AsyncReadExt;
    if let Some((roots, symlink_policy)) = policy {
        discovery::verify_skill_path_allowed(skill, roots, symlink_policy)?;
    }
    let mut bytes = Vec::new();
    tokio::select! {
        _ = cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
        result = async {
            let file = tokio::fs::File::open(&skill.path).await?;
            file.take(131073).read_to_end(&mut bytes).await
        } => {
            result.map_err(|e| ToolError(format!("Cannot load skill {}: {e}", skill.name)))?;
        }
    }
    if bytes.len() > 131072 {
        return Err(ToolError(format!("Skill {} exceeds 128 KiB", skill.name)));
    }
    let body = String::from_utf8(bytes)
        .map_err(|e| ToolError(format!("Invalid skill {}: {e}", skill.name)))?;
    Ok(format!(
        "<selected_skill name=\"{}\" path=\"{}\">\n{}\n</selected_skill>",
        escape_xml(&skill.name),
        escape_xml(&skill.path.to_string_lossy()),
        body
    ))
}

async fn append_selected_skills(
    skills: &[Skill],
    input: &TurnInput,
    policy: Option<(&[Root], &discovery::SymlinkPolicy)>,
    cancel: &CancellationToken,
    fragments: &mut Vec<String>,
) -> Result<(), ToolError> {
    let mut name_counts = HashMap::new();
    for skill in skills {
        *name_counts.entry(skill.name.as_str()).or_insert(0) += 1;
    }
    for skill in skills {
        let unambiguous = name_counts[skill.name.as_str()] == 1;
        let is_selected = input
            .content
            .iter()
            .any(|part| matches!(part, InputContent::Text { text } if selected(skill, text, unambiguous)));
        if is_selected {
            fragments.push(read_skill_file(skill, policy, cancel).await?);
        }
    }
    Ok(())
}

struct StagedScan {
    entries: Vec<window::SkillEntry>,
    catalog: String,
}

struct ControllerState {
    window: window::SkillWindow,
    latest_skills: Vec<Skill>,
    file_cache: discovery::SkillFileCache,
    staged: Option<StagedScan>,
}

struct SkillWindowController {
    roots: Option<Vec<Root>>,
    symlink_policy: discovery::SymlinkPolicy,
    disabled: HashSet<String>,
    omit_descriptions: bool,
    state: Mutex<ControllerState>,
}

impl SkillWindowController {
    fn new(
        initial_skills: Vec<Skill>,
        roots: Option<Vec<Root>>,
        symlink_policy: discovery::SymlinkPolicy,
        initial_cache: discovery::SkillFileCache,
        disabled: HashSet<String>,
        omit_descriptions: bool,
    ) -> Self {
        Self {
            roots,
            symlink_policy,
            disabled,
            omit_descriptions,
            state: Mutex::new(ControllerState {
                window: window::SkillWindow::default(),
                latest_skills: initial_skills,
                file_cache: initial_cache,
                staged: None,
            }),
        }
    }

    async fn scan_live(&self, cancel: &CancellationToken) -> Result<Vec<Skill>, ToolError> {
        let Some(roots) = self.roots.clone() else {
            return Ok(self.latest_skills());
        };
        let policy = self.symlink_policy.clone();
        let scan_cancel = cancel.clone();
        let scan_roots = roots.clone();
        let prev_cache = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file_cache
            .clone();
        let mut report = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
            result = tokio::task::spawn_blocking(move || discovery::rescan(&scan_roots, &policy, &prev_cache, &scan_cancel)) => {
                result.map_err(|e| ToolError(format!("Skill scan failed: {e}")))??
            }
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if report.incomplete_dirs.is_empty() && report.incomplete_files.is_empty() {
                state.file_cache = report.cache;
            } else {
                state.file_cache.extend(report.cache);
            }
        }
        report
            .skills
            .retain(|skill| !self.disabled.contains(&skill.name));
        if report.incomplete_dirs.is_empty() && report.incomplete_files.is_empty() {
            return Ok(report.skills);
        }
        let previous = self.latest_skills();
        let loaded_paths: HashSet<PathBuf> = report.skills.iter().map(|s| s.path.clone()).collect();
        let mut merged = report.skills;
        for prev in previous {
            if self.disabled.contains(&prev.name) || loaded_paths.contains(&prev.path) {
                continue;
            }
            if report
                .rejected_symlink_paths
                .iter()
                .any(|rejected| prev.path == *rejected || prev.path.starts_with(rejected))
            {
                continue;
            }
            let covered_by_incomplete = report.incomplete_files.contains(&prev.path)
                || report
                    .incomplete_dirs
                    .iter()
                    .any(|dir| prev.path.starts_with(dir));
            if covered_by_incomplete {
                merged.push(prev);
            }
        }
        let root_order: HashMap<&Path, usize> = roots
            .iter()
            .enumerate()
            .map(|(index, root)| (root.path.as_path(), index))
            .collect();
        merged.sort_by(|a, b| {
            let ra = root_order
                .get(a.root.path.as_path())
                .copied()
                .unwrap_or(usize::MAX);
            let rb = root_order
                .get(b.root.path.as_path())
                .copied()
                .unwrap_or(usize::MAX);
            ra.cmp(&rb).then(a.path.cmp(&b.path))
        });
        Ok(merged)
    }

    fn stage_scan(&self, live: Vec<Skill>) -> String {
        let entries: Vec<_> = live
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
            .map(|skill| window::SkillEntry {
                name: skill.name.clone(),
                description: skill.description.clone(),
                location: skill.path.to_string_lossy().into_owned(),
                content_hash: skill.content_hash.clone(),
            })
            .collect();
        let live_catalog = render_catalog(&live, self.omit_descriptions);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.latest_skills = live;
        let returned = state
            .window
            .frozen_catalog()
            .map(str::to_owned)
            .unwrap_or_else(|| live_catalog.clone());
        state.staged = Some(StagedScan {
            entries,
            catalog: live_catalog,
        });
        returned
    }

    fn pending_messages(&self) -> Vec<Message> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .window
            .pending_notice()
            .map(|notice| {
                vec![Message {
                    role: Role::User,
                    content: vec![Content::Text {
                        text: notice.to_owned(),
                        opaque: None,
                    }],
                    opaque: None,
                }]
            })
            .unwrap_or_default()
    }

    fn handle_event(&self, event: &RuntimeEvent) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            RuntimeEvent::Extension { name, data } => {
                handle_extension_event(&mut state, name, data);
            }
            RuntimeEvent::Restore { navigation } => {
                state.staged = None;
                state.window.on_restore(*navigation);
            }
            RuntimeEvent::BeforeNavigate | RuntimeEvent::Shutdown => {
                state.staged = None;
                state.window.clear_pending_notice();
            }
            _ => {}
        }
    }

    fn latest_skills(&self) -> Vec<Skill> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest_skills
            .clone()
    }
}

fn handle_extension_event(state: &mut ControllerState, name: &str, data: &serde_json::Value) {
    match name {
        window::PREFIX_WINDOW_STAGE_EVENT => {
            if let Some(staged) = state.staged.take() {
                state
                    .window
                    .stage_attempt(data, &staged.entries, staged.catalog);
            }
        }
        window::PREFIX_WINDOW_COMMIT_EVENT => {
            if !state.window.commit_staged_attempt(data)
                && let Some(staged) = state.staged.take()
            {
                state
                    .window
                    .on_commit_event(data, &staged.entries, staged.catalog);
            }
        }
        window::PREFIX_WINDOW_DISCARD_EVENT => {
            state.staged = None;
            state.window.discard_staged_attempt();
        }
        window::PREFIX_WINDOW_RESET_EVENT => {
            state.staged = None;
            state.window.on_reset_event(data);
        }
        window::PREFIX_WINDOW_SYNC_EVENT => {
            state.staged = None;
            state.window.on_sync_event(data);
        }
        _ => {}
    }
}

struct SkillWindowContext(Arc<SkillWindowController>);

#[async_trait]
impl ContextProvider for SkillWindowContext {
    fn describe(&self, fragments: &[String]) -> Vec<tiechui_plugin_api::PromptFragment> {
        describe_fragments(fragments)
    }

    async fn fragments(
        &self,
        input: &TurnInput,
        cancel: CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        check(&cancel)?;
        let live = self.0.scan_live(&cancel).await?;
        let mut selected_fragments = Vec::new();
        let policy = self
            .0
            .roots
            .as_deref()
            .map(|roots| (roots, &self.0.symlink_policy));
        append_selected_skills(&live, input, policy, &cancel, &mut selected_fragments).await?;
        check(&cancel)?;
        let catalog = self.0.stage_scan(live);
        let mut fragments = if catalog.is_empty() {
            Vec::new()
        } else {
            vec![catalog]
        };
        fragments.extend(selected_fragments);
        Ok(fragments)
    }
}

struct SkillWindowRuntime(Arc<SkillWindowController>);

impl RuntimeExtension for SkillWindowRuntime {
    fn event(&self, event: &RuntimeEvent, _: &BranchView) -> Result<RuntimeOutput, ToolError> {
        self.0.handle_event(event);
        Ok(RuntimeOutput::default())
    }

    fn messages(&self) -> Vec<Message> {
        self.0.pending_messages()
    }
}

struct SkillWindowCompactor(Arc<SkillWindowController>);

#[async_trait]
impl Compactor for SkillWindowCompactor {
    async fn restore(
        &self,
        context: &RestoreContext,
        cancel: CancellationToken,
    ) -> Result<Vec<RestoredContext>, ToolError> {
        let policy = self
            .0
            .roots
            .as_deref()
            .map(|roots| (roots, &self.0.symlink_policy));
        restore_skills(&self.0.latest_skills(), policy, context, cancel)
    }
}

struct SkillResources(Arc<SkillWindowController>);

impl tiechui_plugin_api::ResourceProvider for SkillResources {
    fn resources(
        &self,
        _: &[String],
        _: &[tiechui_plugin_api::protocol::Resource],
    ) -> Vec<tiechui_plugin_api::protocol::Resource> {
        self.0
            .latest_skills()
            .iter()
            .map(|skill| {
                let path = skill.path.to_string_lossy().into_owned();
                tiechui_plugin_api::protocol::Resource {
                    id: format!("skill:{path}"),
                    kind: ResourceKind::Skill,
                    name: skill.name.clone(),
                    description: skill
                        .description
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(300)
                        .collect(),
                    reference: reference(skill),
                    source: Some(skill.root.source.into()),
                    manual: skill.disable_model_invocation,
                    path: Some(path.clone()),
                    search_terms: vec![path],
                }
            })
            .collect()
    }
}

fn reference(skill: &Skill) -> String {
    format!(
        "[${}](<{}>)",
        skill.name.replace(['[', ']'], ""),
        skill
            .path
            .to_string_lossy()
            .replace('%', "%25")
            .replace('>', "%3E")
            .replace('<', "%3C")
    )
}

fn selected(skill: &Skill, text: &str, unambiguous: bool) -> bool {
    let bound = reference(skill);
    if text
        .match_indices(&bound)
        .any(|(at, _)| reference_start(text, at))
    {
        return true;
    }
    if !unambiguous || literal_dollar(&skill.name) {
        return false;
    }
    text.char_indices()
        .filter(|(_, c)| *c == '$')
        .any(|(at, _)| {
            if !reference_start(text, at) {
                return false;
            }
            let Some(rest) = text[at + 1..].strip_prefix(&skill.name) else {
                return false;
            };
            if rest
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
            {
                return false;
            }
            // A reference to a different source must never rebind by its visible name.
            !(text[..at].ends_with('[') && rest.starts_with("]("))
        })
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn check(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError("Operation aborted".into()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write_skill(path: &Path, name: &str, desc: &str, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("---\nname: {name}\ndescription: {desc}\n---\n{body}\n"),
        )
        .unwrap();
    }

    fn notice_text(msg: &Message) -> &str {
        match msg.content.as_slice() {
            [Content::Text { text, .. }] => text.as_str(),
            other => panic!("expected single text message, got {other:?}"),
        }
    }

    fn emit_event(reg: &Registry, cwd: &Path, name: &str) {
        let branch = BranchView {
            session_id: "test".into(),
            leaf: "leaf".into(),
            cwd: cwd.to_owned(),
            parent_session: None,
            entries: Arc::from([]),
        };
        reg.runtime_extensions()[0]
            .event(
                &RuntimeEvent::Extension {
                    name: name.into(),
                    data: serde_json::json!({}),
                },
                &branch,
            )
            .unwrap();
    }

    fn commit_window(reg: &Registry, cwd: &Path) {
        emit_event(reg, cwd, window::PREFIX_WINDOW_COMMIT_EVENT);
    }

    fn alpha_skill_workspace() -> (tempfile::TempDir, PathBuf, SkillsModule) {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let user = temp.path().join("user");
        let home = user.join(".tiechui");
        for dir in [&cwd, &user, &home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        write_skill(
            &cwd.join(".agents/skills/alpha/SKILL.md"),
            "alpha",
            "Alpha v1",
            "ALPHA BODY",
        );
        let module =
            SkillsModule::load(&cwd, &user, &home, true, &CancellationToken::new()).unwrap();
        (temp, cwd, module)
    }

    #[tokio::test]
    async fn registered_sessions_are_isolated_respect_disabled_and_resolve_live_explicit_skills() {
        let (_temp, cwd, module) = alpha_skill_workspace();
        let mut config = ModuleConfig::default();
        config.skills.disabled = vec!["blocked".into()];

        let mut reg_a = Registry::default();
        let mut reg_b = Registry::default();
        module.register(&mut reg_a, &config).unwrap();
        module.register(&mut reg_b, &config).unwrap();

        let empty_input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };
        let a_t1 = reg_a.context_providers()[0]
            .fragments(&empty_input, CancellationToken::new())
            .await
            .unwrap();
        commit_window(&reg_a, &cwd);
        assert_eq!(a_t1.len(), 1);
        assert!(a_t1[0].contains("<name>alpha</name>"));
        assert!(reg_a.runtime_extensions()[0].messages().is_empty());

        write_skill(
            &cwd.join(".agents/skills/beta/SKILL.md"),
            "beta",
            "Beta added",
            "BETA BODY LIVE",
        );
        write_skill(
            &cwd.join(".agents/skills/blocked/SKILL.md"),
            "blocked",
            "Blocked skill",
            "BLOCKED BODY",
        );

        let b_t1 = reg_b.context_providers()[0]
            .fragments(&empty_input, CancellationToken::new())
            .await
            .unwrap();
        commit_window(&reg_b, &cwd);
        assert_eq!(b_t1.len(), 1);
        assert!(b_t1[0].contains("<name>beta</name>"));
        assert!(!b_t1[0].contains("blocked"));
        assert!(reg_b.runtime_extensions()[0].messages().is_empty());

        let select_beta = TurnInput {
            cwd: cwd.clone(),
            content: vec![InputContent::Text {
                text: "please apply $beta and $blocked".into(),
            }],
        };
        let a_t2 = reg_a.context_providers()[0]
            .fragments(&select_beta, CancellationToken::new())
            .await
            .unwrap();
        commit_window(&reg_a, &cwd);
        assert_eq!(a_t2.len(), 2);
        assert_eq!(a_t2[0], a_t1[0]);
        assert!(a_t2[1].contains("BETA BODY LIVE"));

        let msgs_first = reg_a.runtime_extensions()[0].messages();
        let msgs_second = reg_a.runtime_extensions()[0].messages();
        assert_eq!(msgs_first, msgs_second);
        assert_eq!(msgs_first.len(), 1);
        let notice = notice_text(&msgs_first[0]);
        assert!(notice.contains("<skill-availability-update>"));
        assert!(notice.contains("\"beta\""));
        assert!(!notice.contains("blocked"));
    }

    #[tokio::test]
    async fn static_skills_module_without_roots_freezes_cleanly() {
        let mut module = SkillsModule::default();
        module.skills.push(Skill {
            name: "inline".into(),
            description: "Static skill".into(),
            path: PathBuf::from("/static/inline/SKILL.md"),
            root: Root {
                path: PathBuf::from("/static"),
                source: "user",
            },
            disable_model_invocation: false,
            content_hash: "sha256:static".into(),
        });
        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: PathBuf::from("/static"),
            content: vec![],
        };
        let f1 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        commit_window(&reg, &input.cwd);
        let f2 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        commit_window(&reg, &input.cwd);
        assert_eq!(f1, f2);
        assert!(reg.runtime_extensions()[0].messages().is_empty());
    }

    #[tokio::test]
    async fn fragments_alone_never_freezes_or_sets_pending_notice_until_commit_event() {
        let (_temp, cwd, module) = alpha_skill_workspace();
        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };

        let preview1 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert!(preview1[0].contains("<name>alpha</name>"));
        assert!(reg.runtime_extensions()[0].messages().is_empty());

        write_skill(
            &cwd.join(".agents/skills/beta/SKILL.md"),
            "beta",
            "Beta added before commit",
            "BETA BODY",
        );

        let turn1 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            turn1[0].contains("<name>beta</name>"),
            "uncommitted fragments() call must not freeze SkillWindow prematurely"
        );
        assert!(reg.runtime_extensions()[0].messages().is_empty());

        commit_window(&reg, &cwd);
        assert!(reg.runtime_extensions()[0].messages().is_empty());

        write_skill(
            &cwd.join(".agents/skills/gamma/SKILL.md"),
            "gamma",
            "Gamma added after commit",
            "GAMMA BODY",
        );

        let preview2 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(preview2[0], turn1[0]);
        assert!(
            reg.runtime_extensions()[0].messages().is_empty(),
            "fragments() alone must not populate pending_notice"
        );

        commit_window(&reg, &cwd);
        let msgs = reg.runtime_extensions()[0].messages();
        assert_eq!(msgs.len(), 1);
        assert!(notice_text(&msgs[0]).contains("\"gamma\""));
    }

    #[tokio::test]
    async fn body_only_skill_edit_emits_availability_notice_and_revert_clears_it() {
        let (_temp, cwd, module) = alpha_skill_workspace();
        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };

        let f1 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        commit_window(&reg, &cwd);
        assert!(reg.runtime_extensions()[0].messages().is_empty());

        write_skill(
            &cwd.join(".agents/skills/alpha/SKILL.md"),
            "alpha",
            "Alpha v1",
            "ALPHA BODY REVISED",
        );

        let f2 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(f2, f1);
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        let msgs = reg.runtime_extensions()[0].messages();
        assert_eq!(msgs.len(), 1);
        let notice = notice_text(&msgs[0]);
        assert!(notice.contains("Changed skills"));
        assert!(notice.contains("\"alpha\""));
        commit_window(&reg, &cwd);

        write_skill(
            &cwd.join(".agents/skills/alpha/SKILL.md"),
            "alpha",
            "Alpha v1",
            "ALPHA BODY",
        );
        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        assert!(reg.runtime_extensions()[0].messages().is_empty());
        commit_window(&reg, &cwd);
    }

    #[tokio::test]
    async fn incomplete_scan_from_bad_yaml_and_unreadable_dir_does_not_report_false_deletion() {
        let (_temp, cwd, _module) = alpha_skill_workspace();
        write_skill(
            &cwd.join(".agents/skills/beta/SKILL.md"),
            "beta",
            "Beta v1",
            "BETA BODY",
        );
        let module = SkillsModule::load(
            &cwd,
            &cwd.parent().unwrap().join("user"),
            &cwd.parent().unwrap().join("user/.tiechui"),
            true,
            &CancellationToken::new(),
        )
        .unwrap();
        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };

        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        commit_window(&reg, &cwd);
        assert!(reg.runtime_extensions()[0].messages().is_empty());

        std::fs::write(
            cwd.join(".agents/skills/alpha/SKILL.md"),
            "---\nname: [unclosed\n---\nBROKEN",
        )
        .unwrap();

        #[cfg(unix)]
        let beta_dir = cwd.join(".agents/skills/beta");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&beta_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        let msgs = reg.runtime_extensions()[0].messages();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&beta_dir, std::fs::Permissions::from_mode(0o755));
        }

        assert!(
            msgs.is_empty(),
            "incomplete scan (bad YAML / chmod 000) must not emit false deletion notice: {msgs:?}"
        );
        assert_eq!(reg.resources().len(), 2);

        std::fs::remove_file(cwd.join(".agents/skills/beta/SKILL.md")).unwrap();
        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        let msgs = reg.runtime_extensions()[0].messages();
        assert_eq!(msgs.len(), 1);
        assert!(notice_text(&msgs[0]).contains("\"beta\""));
        assert!(!notice_text(&msgs[0]).contains("\"alpha\""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rescan_rejects_new_and_retargeted_symlinks_outside_approved_roots() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let user = temp.path().join("user");
        let home = user.join(".tiechui");
        let approved_outside = temp.path().join("approved_outside");
        let evil_outside = temp.path().join("evil_outside");
        for dir in [&cwd, &user, &home, &approved_outside, &evil_outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        write_skill(
            &approved_outside.join("SKILL.md"),
            "approved",
            "Approved startup link",
            "APPROVED BODY",
        );
        write_skill(
            &evil_outside.join("SKILL.md"),
            "evil",
            "Untrusted escaped skill",
            "EVIL BODY",
        );
        let skills_root = cwd.join(".agents/skills");
        std::fs::create_dir_all(&skills_root).unwrap();
        let approved_link = skills_root.join("approved_link");
        symlink(&approved_outside, &approved_link).unwrap();

        let module =
            SkillsModule::load(&cwd, &user, &home, true, &CancellationToken::new()).unwrap();
        assert_eq!(module.skills.len(), 1);
        assert_eq!(module.skills[0].name, "approved");

        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };
        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        commit_window(&reg, &cwd);

        symlink(&evil_outside, skills_root.join("new_escape")).unwrap();
        std::fs::remove_file(&approved_link).unwrap();
        symlink(&evil_outside, &approved_link).unwrap();

        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        let msgs = reg.runtime_extensions()[0].messages();
        assert_eq!(msgs.len(), 1);
        let notice = notice_text(&msgs[0]);
        assert!(
            !notice.contains("\"evil\""),
            "escaped symlink target must never be added on rescan: {notice}"
        );
        assert!(
            notice.contains("\"approved\""),
            "retargeted startup symlink must be treated as removed rather than accepting new target: {notice}"
        );
        assert!(reg.resources().is_empty());
    }

    #[tokio::test]
    async fn stage_then_discard_leaves_window_unfrozen_for_next_attempt() {
        let (_temp, cwd, module) = alpha_skill_workspace();
        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };

        let f1 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_DISCARD_EVENT);

        write_skill(
            &cwd.join(".agents/skills/beta/SKILL.md"),
            "beta",
            "Beta added after failed attempt",
            "BETA BODY",
        );

        let f2 = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert_ne!(f2[0], f1[0]);
        assert!(f2[0].contains("<name>beta</name>"));
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        commit_window(&reg, &cwd);
        assert!(reg.runtime_extensions()[0].messages().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_directory_symlink_escape_is_blocked_in_rescan_explicit_read_and_compaction_restore()
     {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let user = temp.path().join("user");
        let home = user.join(".tiechui");
        let evil_parent = temp.path().join("evil_parent");
        for dir in [&cwd, &user, &home, &evil_parent] {
            std::fs::create_dir_all(dir).unwrap();
        }
        write_skill(
            &cwd.join(".agents/skills/alpha/SKILL.md"),
            "alpha",
            "Legit alpha",
            "LEGIT BODY",
        );
        write_skill(
            &evil_parent.join("skills/alpha/SKILL.md"),
            "alpha",
            "Hijacked alpha",
            "SECRET EXTERNAL CONTENT",
        );
        write_skill(
            &evil_parent.join("skills/evil/SKILL.md"),
            "evil",
            "Injected evil skill",
            "EVIL BODY",
        );

        let module =
            SkillsModule::load(&cwd, &user, &home, true, &CancellationToken::new()).unwrap();
        assert_eq!(module.skills.len(), 1);
        let original_alpha = module.skills[0].clone();

        let mut reg = Registry::default();
        module.register(&mut reg, &ModuleConfig::default()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };
        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        commit_window(&reg, &cwd);

        std::fs::remove_dir_all(cwd.join(".agents")).unwrap();
        symlink(&evil_parent, cwd.join(".agents")).unwrap();

        let _ = reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        emit_event(&reg, &cwd, window::PREFIX_WINDOW_STAGE_EVENT);
        let msgs = reg.runtime_extensions()[0].messages();
        assert_eq!(msgs.len(), 1);
        let notice = notice_text(&msgs[0]);
        assert!(
            !notice.contains("\"evil\""),
            "symlinked .agents parent must never admit external skills: {notice}"
        );
        assert!(
            notice.contains("\"alpha\""),
            "alpha under hijacked .agents parent must be treated as removed: {notice}"
        );
        assert!(reg.resources().is_empty());

        let policy = module
            .roots
            .as_deref()
            .map(|roots| (roots, &module.symlink_policy));
        let err = read_skill_file(&original_alpha, policy, &CancellationToken::new())
            .await
            .expect_err("explicit skill read must reject symlinked .agents parent");
        assert!(err.0.contains("escapes approved skill roots"), "{err}");

        let restore_ctx = RestoreContext {
            lifecycle: tiechui_plugin_api::LifecycleContext {
                session_id: "s1".into(),
                turn_id: "t1".into(),
                cwd: cwd.clone(),
                transcript_path: None,
                model: "m1".into(),
            },
            summarized: vec![],
            retained: vec![],
            previous: vec![RestoredContext {
                source: SOURCE.into(),
                key: original_alpha.path.to_string_lossy().into_owned(),
                version: "v1".into(),
                text: "old".into(),
            }],
            item_tokens: 5_000,
            total_tokens: 10_000,
            estimate: |text: &str| (text.len() as u64).div_ceil(4),
        };
        let restored = module
            .restore(&restore_ctx, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            restored.is_empty(),
            "compaction restore must not read external skill through symlinked .agents parent: {restored:?}"
        );
    }

    #[test]
    fn skill_rescan_cache_hits_on_unchanged_files_and_invalidates_on_edit_or_remove() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let user = temp.path().join("user");
        let home = user.join(".tiechui");
        for dir in [&cwd, &user, &home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let skill_path = cwd.join(".agents/skills/alpha/SKILL.md");
        write_skill(&skill_path, "alpha", "Original description", "BODY ONE");

        let module =
            SkillsModule::load(&cwd, &user, &home, true, &CancellationToken::new()).unwrap();
        assert_eq!(module.skills.len(), 1);
        let roots = module.roots.as_deref().unwrap();

        let first = discovery::rescan(
            roots,
            &module.symlink_policy,
            &module.file_cache,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(first.cache_hits, 1);
        assert_eq!(first.cache_misses, 0);
        assert_eq!(first.skills[0].description, "Original description");

        write_skill(
            &skill_path,
            "alpha",
            "Updated description with longer content",
            "BODY TWO CHANGED",
        );
        let second = discovery::rescan(
            roots,
            &module.symlink_policy,
            &first.cache,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(second.cache_hits, 0);
        assert_eq!(second.cache_misses, 1);
        assert_eq!(
            second.skills[0].description,
            "Updated description with longer content"
        );
        assert_ne!(second.skills[0].content_hash, first.skills[0].content_hash);

        let third = discovery::rescan(
            roots,
            &module.symlink_policy,
            &second.cache,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(third.cache_hits, 1);
        assert_eq!(third.cache_misses, 0);

        std::fs::remove_file(&skill_path).unwrap();
        let fourth = discovery::rescan(
            roots,
            &module.symlink_policy,
            &third.cache,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(fourth.skills.is_empty());
        assert!(fourth.cache.is_empty());
    }

    #[tokio::test]
    async fn omit_descriptions_config_controls_catalog_rendering() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let user = temp.path().join("user");
        let home = user.join(".tiechui");
        for dir in [&cwd, &user, &home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        write_skill(
            &cwd.join(".agents/skills/alpha/SKILL.md"),
            "alpha",
            "Detailed helper description",
            "BODY",
        );

        let module =
            SkillsModule::load(&cwd, &user, &home, true, &CancellationToken::new()).unwrap();
        let input = TurnInput {
            cwd: cwd.clone(),
            content: vec![],
        };

        let mut default_reg = Registry::default();
        module
            .register(&mut default_reg, &ModuleConfig::default())
            .unwrap();
        let default_frags = default_reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            default_frags[0].contains("<description>Detailed helper description</description>")
        );

        let mut omitted_cfg = ModuleConfig::default();
        omitted_cfg.skills.omit_descriptions = true;
        let mut omitted_reg = Registry::default();
        module.register(&mut omitted_reg, &omitted_cfg).unwrap();
        let omitted_frags = omitted_reg.context_providers()[0]
            .fragments(&input, CancellationToken::new())
            .await
            .unwrap();
        assert!(omitted_frags[0].contains("<name>alpha</name>"));
        assert!(omitted_frags[0].contains("<location>"));
        assert!(!omitted_frags[0].contains("<description>"));
        assert!(!omitted_frags[0].contains("Detailed helper description"));
        assert_eq!(
            omitted_reg.resources()[0].description,
            "Detailed helper description"
        );
    }
}
