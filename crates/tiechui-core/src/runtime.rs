use super::*;
use tiechui_plugin_api::{BranchView, RuntimeEvent};

impl SessionActor {
    pub(super) async fn inherit_runtime(&mut self) -> Result<(), String> {
        if self.registry.runtime_extensions().is_empty() {
            return Ok(());
        }
        let store = self.store()?;
        if store.entries().iter().any(|entry| matches!(&entry.kind, EntryKind::Custom { kind, data } if kind == "session.runtime" && data.as_str() == Some(&self.thread.0))) { return Ok(()); }
        if let Some(path) = store.header().parent_session.clone() {
            let cancel = self.shutdown.child_token();
            let entries = tokio::task::spawn_blocking(move || {
                let store =
                    SessionStore::open_read_only(&path, &cancel).map_err(|e| e.to_string())?;
                Ok::<_, String>(
                    store
                        .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
                        .map_err(|e| e.to_string())?
                        .iter()
                        .map(|entry| BranchEntry {
                            id: entry.id.clone(),
                            parent_id: entry.parent_id.clone(),
                            timestamp: entry.timestamp,
                            content: None,
                            custom: match &entry.kind {
                                EntryKind::Custom { kind, data } => {
                                    Some((kind.clone(), data.clone()))
                                }
                                _ => None,
                            },
                        })
                        .collect(),
                )
            })
            .await
            .map_err(|e| e.to_string())?;
            let entries = match entries {
                Ok(entries) => entries,
                Err(message) => {
                    self.emit(EventKind::Error {
                        message: format!("Module state inheritance failed: {message}"),
                    });
                    vec![]
                }
            };
            self.runtime(RuntimeEvent::Fork { entries }).await?;
        }
        self.append(EntryKind::Custom {
            kind: "session.runtime".into(),
            data: serde_json::json!(self.thread.0),
        })
        .await?;
        Ok(())
    }

    pub(super) fn branch_view(&self) -> Result<BranchView, String> {
        let store = self.store()?;
        let leaf = store.current_leaf().unwrap_or(&store.header().id);
        {
            let cache = self
                .branch_view_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.as_ref()
                && cached.epoch == self.epoch
                && cached.leaf == leaf
            {
                return Ok(cached.view.clone());
            }
        }
        let view = BranchView {
            session_id: self.thread.0.clone(),
            leaf: leaf.to_owned(),
            cwd: store.header().cwd.clone(),
            parent_session: store.header().parent_session.clone(),
            entries: Arc::from(self.branch_entries()?),
        };
        *self
            .branch_view_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(CachedBranchView {
            epoch: self.epoch,
            leaf: leaf.to_owned(),
            view: view.clone(),
        });
        Ok(view)
    }

    pub(super) async fn runtime(&mut self, event: RuntimeEvent) -> Result<(), String> {
        if self.registry.runtime_extensions().is_empty() {
            return Ok(());
        }
        let branch = self.branch_view()?;
        for extension in self.registry.clone().runtime_extensions() {
            let output = extension.event(&event, &branch).map_err(|e| e.0)?;
            for (kind, data) in output.entries {
                self.append(EntryKind::Custom { kind, data }).await?;
            }
            for (name, data) in output.events {
                self.emit(EventKind::Extension { name, data });
            }
        }
        self.publish_resources();
        Ok(())
    }

    /// Stops background work owned by this session and waits for it to settle.
    pub(super) async fn quiesce(&self) {
        for work in self.registry.background_work() {
            work.quiesce().await;
        }
    }

    pub(super) async fn run_turn(&mut self, submission: Submission) -> Result<(), String> {
        self.runtime(RuntimeEvent::Input {
            continuation: self.automatic_input.clone(),
            retry: matches!(submission.op, Op::Retry),
        })
        .await?;
        self.settled = None;
        let result = self.run_turn_inner(submission).await;
        self.automatic_input = None;
        if let Some(status) = self.settled.take() {
            self.runtime(RuntimeEvent::Settled(status)).await?;
        }
        result
    }

    pub(super) async fn continue_idle(&mut self) -> Result<(), String> {
        if self.input_blocked
            || self.compacting
            || self.pending_compaction.is_some()
            || self.turn.is_some()
            || self.prompts.head().is_some()
            || !self.ops.is_empty()
            || !self.steering.is_empty()
            || !self.follow_up.is_empty()
            || self.navigation.is_some()
            || self.shutdown.is_cancelled()
        {
            return Ok(());
        }
        let registry = self.registry.clone();
        let extensions = registry.runtime_extensions();
        for offset in 0..extensions.len() {
            let index = (self.next_extension + offset) % extensions.len();
            let extension = &extensions[index];
            if let Some(next) = extension.continuation() {
                let branch = self.branch_view()?;
                let epoch = self.epoch;
                let current_leaf = self
                    .store()?
                    .current_leaf()
                    .unwrap_or(&self.store()?.header().id);
                // Validate at consumption, after all higher-priority actor work.
                if epoch != self.epoch
                    || branch.session_id != self.thread.0
                    || branch.leaf != current_leaf
                    || !self.ops.is_empty()
                    || !extension.accepts(&next)
                {
                    return Ok(());
                }
                self.next_extension = index + 1;
                let content = next
                    .content_blocks()
                    .into_iter()
                    .map(|text| InputContent::Text { text })
                    .collect();
                self.automatic_input = Some(next);
                self.run_turn(Submission {
                    id: SubmissionId(format!("internal-{}", self.sequence + 1)),
                    thread_id: self.thread.clone(),
                    epoch,
                    op: Op::UserInput {
                        content,
                        delivery: InputDelivery::FollowUp,
                        client_id: None,
                    },
                })
                .await?;
                if let Some(navigation) = self.navigation.take() {
                    self.control(navigation).await?;
                }
                break;
            }
        }
        Ok(())
    }

    pub(super) fn budget_wrap_up_limit(&self, tool_steps: u64) -> Option<u64> {
        self.config
            .session
            .max_tool_steps
            .filter(|&limit| limit >= 2 && tool_steps + 1 == limit)
    }

    pub(super) fn budget_wrap_up_instruction(tool_steps: u64, limit: u64) -> String {
        format!(
            "You have reached the final step of this turn's tool-step budget ({tool_steps}/{limit} tool steps used). Tool calling is now disabled for this final step. Do not call any tools. Summarize your progress, findings, and any remaining work clearly for the user."
        )
    }

    pub(super) fn budget_wrap_up_reason(limit: u64) -> String {
        format!("Wrapped up tool loop after reaching session.max_tool_steps ({limit}/{limit}).")
    }

    pub(super) fn budget_wrap_up_failure_reason(limit: u64, error: &str) -> String {
        format!(
            "Stopped tool loop after reaching session.max_tool_steps ({limit}/{limit}); wrap-up request failed: {error}"
        )
    }

    pub(super) fn steps_budget_exceeded(&self, tool_steps: u64) -> Option<String> {
        let limit = self.config.session.max_tool_steps?;
        (tool_steps >= limit).then(|| {
            format!(
                "Stopped tool loop after reaching session.max_tool_steps ({tool_steps}/{limit})."
            )
        })
    }

    pub(super) fn duration_budget_exceeded(
        &self,
        turn_started: std::time::Instant,
    ) -> Option<String> {
        let limit_sec = self.config.session.max_turn_duration_sec?;
        let expired = self
            .turn_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
            || turn_started.elapsed() >= std::time::Duration::from_secs(limit_sec);
        if expired {
            let elapsed = turn_started.elapsed().as_secs().max(limit_sec);
            Some(format!(
                "Stopped tool loop after reaching session.max_turn_duration_sec ({elapsed}s/{limit_sec}s)."
            ))
        } else {
            None
        }
    }

    pub(super) fn budget_exceeded(
        &self,
        tool_steps: u64,
        turn_started: std::time::Instant,
    ) -> Option<String> {
        self.steps_budget_exceeded(tool_steps)
            .or_else(|| self.duration_budget_exceeded(turn_started))
    }

    async fn notify_budget_extension(
        &mut self,
        reason: String,
        wrapped_up: bool,
    ) -> Result<(), String> {
        let mut data = serde_json::json!({
            "sessionId": self.thread.0,
            "reason": reason,
        });
        if wrapped_up {
            data["wrappedUp"] = serde_json::Value::Bool(true);
        }
        self.emit(EventKind::Extension {
            name: "session.budget_exceeded".into(),
            data: data.clone(),
        });
        self.runtime(RuntimeEvent::Extension {
            name: "session.budget_exceeded".into(),
            data,
        })
        .await
    }

    pub(super) async fn finish_budget_wrap_up(&mut self, reason: String) -> Result<(), String> {
        self.notify_budget_extension(reason, true).await?;
        self.complete(TurnStatus::Completed).await;
        Ok(())
    }

    pub(super) async fn stop_for_budget(&mut self, reason: String) -> Result<(), String> {
        let id = self
            .append(EntryKind::Message {
                reasoning: None,
                usage: None,
                stop_reason: Some(StopReason::EndTurn),
                details: Some(serde_json::json!({ "session.budget_exceeded": true })),
                message: Message {
                    role: Role::Assistant,
                    content: vec![text_content(reason.clone())],
                    opaque: None,
                },
                model: Some(self.model.clone()),
            })
            .await?;
        self.item(KnownItem::AssistantMessage {
            id: ItemId(id),
            text: reason.clone(),
        });
        self.notify_budget_extension(reason, false).await?;
        self.complete(TurnStatus::Completed).await;
        Ok(())
    }
}
