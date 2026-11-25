use super::*;
use tiechui_plugin_api::{Command, CommandSession, protocol};

pub(super) struct Diagnostics(pub Arc<Permissions>);

impl Diagnostics {
    fn text(&self) -> String {
        let mode = self.0.mode.get();
        let mut lines = vec![format!(
            "Mode: {}{}",
            label(mode),
            match self.0.headless {
                None => "",
                Some(HeadlessPolicy::Deny) => " (headless, every call denied)",
                Some(HeadlessPolicy::Unavailable) => " (headless)",
            }
        )];
        if mode == PermissionMode::Auto {
            let denials = self.0.denials.lock().unwrap_or_else(|e| e.into_inner());
            lines.push(format!(
                "Classifier blocks: {} in a row, {} total",
                denials.consecutive, denials.total
            ));
            lines.push(format!(
                "Classifier model: {}",
                self.0
                    .classifier_model
                    .as_deref()
                    .unwrap_or("the turn's model")
            ));
        }
        let sessions = self.0.sessions.lock().unwrap_or_else(|e| e.into_inner());
        lines.extend([
            format!("Policy: {}", self.0.policy_source),
            format!("Project: {}", self.0.project_source),
            "No OS sandbox; session grants clear on reload.".into(),
            "Effective rules (later matches win per surface):".into(),
        ]);
        for rule in &self.0.rules {
            lines.push(format!(
                "{} · {} · {:?} · {}",
                rule.surface, rule.pattern, rule.action, rule.origin
            ));
        }
        lines.push("Temporary session grants:".into());
        for rule in &sessions.rules {
            lines.push(format!(
                "{} · {} · {:?}",
                rule.surface, rule.pattern, rule.action
            ));
        }
        if sessions.rules.is_empty() {
            lines.push("None".into());
        }
        lines.push("Recent decisions (this instance):".into());
        let recent = self.0.recent.lock().unwrap_or_else(|e| e.into_inner());
        lines.extend(recent.iter().skip(recent.len().saturating_sub(20)).cloned());
        if recent.is_empty() {
            lines.push("None".into());
        }
        lines.join("\n")
    }

    fn parse_mode(arguments: &str) -> Option<PermissionMode> {
        match arguments.trim() {
            "rules" => Some(PermissionMode::Rules),
            "auto" => Some(PermissionMode::Auto),
            "yolo" => Some(PermissionMode::Yolo),
            _ => None,
        }
    }
}

fn label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Rules => "rules",
        PermissionMode::Auto => "auto",
        PermissionMode::Yolo => "yolo",
    }
}

const USAGE: &str = "Usage: /permissions [rules|auto|yolo|show]";

#[async_trait]
impl Command for Diagnostics {
    fn info(&self) -> protocol::CommandInfo {
        protocol::CommandInfo {
            name: "permissions".into(),
            description: "Switch the mode, or show effective rules and recent decisions".into(),
            argument_hint: Some("[rules|auto|yolo|show]".into()),
            kind: Default::default(),
        }
    }
    fn interactive(&self) -> bool {
        true
    }
    fn allows_busy(&self, _: &str) -> bool {
        true
    }
    async fn run(&self, arguments: &str, cancel: CancellationToken) -> Result<String, ToolError> {
        check(&cancel)?;
        if matches!(arguments.trim(), "" | "show") {
            return Ok(self.text());
        }
        let Some(mode) = Self::parse_mode(arguments) else {
            return Ok(USAGE.into());
        };
        self.0.mode.set(mode);
        Ok(format!("Permission mode: {}.", label(mode)))
    }
    async fn session_run(
        &self,
        arguments: &str,
        session: CommandSession,
        cancel: CancellationToken,
    ) -> Result<String, ToolError> {
        check(&cancel)?;
        if !matches!(arguments.trim(), "" | "show") {
            let Some(mode) = Self::parse_mode(arguments) else {
                return Ok(USAGE.into());
            };
            let value = serde_json::json!(mode);
            session
                .host
                .apply(tiechui_plugin_api::SessionEffect::Custom {
                    kind: PERMISSION_MODE_ENTRY.into(),
                    data: value.clone(),
                })
                .await?;
            self.0.mode.set(mode);
            session
                .host
                .apply(tiechui_plugin_api::SessionEffect::Emit {
                    kind: PERMISSION_MODE_EVENT.into(),
                    data: value,
                })
                .await?;
            return Ok(format!("Permission mode: {}.", label(mode)));
        }
        session
            .host
            .ask(
                protocol::ApprovalRequest::Information {
                    title: "Permissions".into(),
                    text: self.text(),
                },
                cancel,
            )
            .await?;
        Ok(String::new())
    }
}
