use super::*;
use crate::app_server::{self, ForkTarget, bots};
use tiechui_protocol::app::{
    BotGroupDerivedSeat, BotGroupOpenSeatKind as Kind, BotGroupOpenSeatParams,
    BotGroupOpenSeatResult, BotGroupReplyMode, BotGroupSeatOrigin, BotGroupSeatParams,
};
use tiechui_workspace::validate_cold_seat_name;

pub(super) struct Opening {
    seat_id: String,
    brief: String,
    profile: SeatProfile,
    origin: BotGroupSeatOrigin,
}

pub(super) struct OpenedSeat {
    member: BotGroupMember,
    profile: SeatProfile,
    brief: String,
}

impl BotGroupEngine {
    pub(in crate::app_server::bot_groups) fn reserved_seats(
        &self,
        group_id: &str,
        thread: Option<&str>,
    ) -> Vec<BotGroupNamedMember> {
        lock(&self.active)
            .values()
            .filter(|turn| turn.job.group_id == group_id && turn.job.thread_id.as_deref() == thread)
            .flat_map(|turn| &turn.deferred)
            .map(|opening| BotGroupNamedMember {
                seat_id: opening.seat_id.clone(),
                name: opening.profile.name.clone(),
            })
            .collect()
    }
}

pub(super) async fn fork_seats(
    server: &Arc<Server>,
    live: &Arc<Live>,
    sessions: &Arc<SeatSessions>,
    openings: Vec<Opening>,
) -> Result<Vec<OpenedSeat>, rpc::Error> {
    let mut opened = Vec::with_capacity(openings.len());
    for opening in openings {
        opened.push(opening.fork(server, live, sessions.clone()).await?);
    }
    Ok(opened)
}

impl Opening {
    fn forks(
        engine: &BotGroupEngine,
        from_seat_id: &str,
        profile: &SeatProfile,
        briefs: &[String],
        roster: &[BotGroupNamedMember],
        released: &[BotGroupReleasedSeat],
    ) -> Vec<Self> {
        let taken: HashSet<_> = roster
            .iter()
            .map(|s| s.name.to_lowercase())
            .chain(released.iter().map(|s| s.seat_name.to_lowercase()))
            .collect();
        let names = (1..)
            .map(|n| format!("{}-{n}", profile.name))
            .filter(|name| !taken.contains(&name.to_lowercase()));
        briefs
            .iter()
            .zip(names)
            .map(|(brief, name)| Self {
                seat_id: engine.mint_id("seat"),
                brief: brief.clone(),
                profile: SeatProfile {
                    name,
                    ..profile.clone()
                },
                origin: BotGroupSeatOrigin::Fork {
                    from_seat_id: from_seat_id.to_owned(),
                },
            })
            .collect()
    }

    async fn fork(
        self,
        server: &Arc<Server>,
        live: &Arc<Live>,
        sessions: Arc<SeatSessions>,
    ) -> Result<OpenedSeat, rpc::Error> {
        let (id, fork) = server
            .fork_session(live, ForkTarget::Seat(sessions))
            .await?;
        if fork.runtime != self.profile.runtime {
            server
                .switch_runtime(
                    None,
                    app_server::ReplaceKeeper::Group,
                    &id,
                    self.profile.runtime.clone(),
                    app_server::SessionConfigParams {
                        model: self.profile.model.clone(),
                        thinking: self.profile.thinking,
                        runtime_options: self.profile.runtime_options.clone(),
                        mode: None,
                    },
                )
                .await?;
        }
        Ok(self.with_session(id, fork.path.display().to_string()))
    }

    async fn cold_start(
        self,
        server: &Server,
        sessions: Arc<SeatSessions>,
        title: String,
        seats_dir: PathBuf,
    ) -> Result<OpenedSeat, rpc::Error> {
        let home = server.home.clone();
        app_server::blocking(move |cancel| {
            tiechui_config::private::create_dir_all(&seats_dir).map_err(|e| e.to_string())?;
            tiechui_config::private::create_dir_all(&self.profile.cwd)
                .map_err(|e| e.to_string())?;
            let (id, path) = bots::create_bot_member_session(
                &home,
                &self.profile,
                &title,
                Some(&sessions),
                cancel,
            )?;
            Ok(self.with_session(id, path))
        })
        .await
    }

    fn with_session(self, session_id: ThreadId, session_path: String) -> OpenedSeat {
        let mut seat = self.profile;
        seat.paused = false;
        let member = BotGroupMember {
            seat_id: self.seat_id,
            session_id,
            session_path,
            stopped_through_seq: 0,
            cursor_event_seq: 0,
            derived: Some(BotGroupDerivedSeat {
                name: seat.name.clone(),
                avatar: seat.avatar.clone(),
                runtime: seat.runtime.clone(),
                model: seat.model.clone(),
                thinking: seat.thinking,
                permission_mode: seat.permission_mode.clone(),
                cwd: seat.cwd.clone(),
                origin: self.origin,
                kept: false,
                opened_at: tiechui_session::now_ms(),
            }),
        };
        OpenedSeat {
            member,
            profile: seat,
            brief: self.brief,
        }
    }
}

impl SeatProfile {
    fn configure_cold(
        &mut self,
        server: &Server,
        runtime: Option<String>,
        model: Option<String>,
        permission_mode: Option<String>,
    ) -> Result<(), rpc::Error> {
        self.avatar = None;
        if let Some(runtime) = runtime {
            tiechui_workspace::BotRegistry::switch_runtime_defaults(
                &mut self.runtime,
                &mut self.model,
                &mut self.thinking,
                &mut self.runtime_options,
                runtime,
            );
        }
        self.model = model.or(self.model.take());
        if let Some(mode) = permission_mode {
            self.permission_mode = Some(
                tiechui_session::normalize_permission_mode(&mode)
                    .ok_or_else(|| invalid("无效的权限档"))?
                    .to_owned(),
            );
        }
        bots::validate_session_defaults(
            server,
            &self.runtime,
            self.model.as_deref(),
            self.thinking,
            self.runtime_options.as_ref(),
        )
    }

    async fn inherit_defaults(&mut self, home: &Path) {
        if self.runtime == tiechui_protocol::DEFAULT_RUNTIME {
            let (model, thinking) =
                app_server::resolve_host_default_model_and_thinking(home, &self.cwd).await;
            self.model = self.model.take().or(model);
            self.thinking = self.thinking.or(thinking);
        }
        if self.permission_mode.is_none() {
            self.permission_mode =
                Some(app_server::resolve_host_default_permission_mode(home, &self.cwd).await);
        }
    }
}

struct OpeningRoom<'a> {
    server: &'a Arc<Server>,
    group: &'a BotGroupRecord,
    thread: Option<&'a str>,
    members: &'a [BotGroupMember],
    profiles: SeatProfiles,
    opener: Option<QueuedTurnJob>,
}

enum SeatOpenOutcome {
    Ready(Vec<OpenedSeat>),
    Deferred(Vec<String>),
}

impl<'a> OpeningRoom<'a> {
    fn new(
        server: &'a Arc<Server>,
        group: &'a BotGroupRecord,
        thread: Option<&'a str>,
        bots: &[BotRecord],
        caller: Option<&ThreadId>,
    ) -> Result<Self, rpc::Error> {
        let members = room_members_slice(group, thread).map_err(map_bot_err)?;
        let profiles = room_profiles(members, bots);
        let opener = if let Some(sid) = caller {
            let job = server
                .bot_groups
                .active_job(sid)
                .filter(|j| j.group_id == group.id && j.thread_id.as_deref() == thread)
                .ok_or_else(|| invalid(NOT_IN_TURN))?;
            if is_job_stopped_in_room(&server.bot_groups, members, &job)
                || profiles.get(&job.seat_id).is_none_or(|s| s.paused)
            {
                return Err(invalid(NOT_IN_TURN));
            }
            Some(job)
        } else {
            None
        };
        Ok(Self {
            server,
            group,
            thread,
            members,
            profiles,
            opener,
        })
    }

    fn cold_source(&self) -> Result<&str, rpc::Error> {
        match (&self.opener, &self.group.reply_mode) {
            (Some(job), _) => Ok(&job.seat_id),
            (None, BotGroupReplyMode::Seat { seat_id }) => Ok(seat_id),
            _ => self
                .members
                .iter()
                .find(|m| m.derived.is_none())
                .map(|m| m.seat_id.as_str())
                .ok_or_else(|| invalid("房间没有常驻席")),
        }
    }

    async fn resolve_source(
        &self,
        source_id: &str,
        briefs: &[String],
    ) -> Result<(&BotGroupMember, SeatProfile, Vec<BotGroupNamedMember>), rpc::Error> {
        if briefs.is_empty() || briefs.iter().any(|b| b.trim().is_empty()) {
            return Err(invalid("每个席位都需要任务说明"));
        }
        let reserved = self
            .server
            .bot_groups
            .reserved_seats(&self.group.id, self.thread);
        validate_room_capacity(self.members.len() + reserved.len() + briefs.len())
            .map_err(map_bot_err)?;
        let source = self
            .members
            .iter()
            .find(|m| m.seat_id == source_id)
            .ok_or_else(|| invalid("源席位不在本房间"))?;
        let mut profile = self
            .profiles
            .get(source_id)
            .cloned()
            .ok_or_else(|| invalid("找不到源席位"))?
            .with_model_override(self.group.model_overrides.get(source_id));
        profile.inherit_defaults(&self.server.home).await;
        let mut roster = named_members(self.members, &self.profiles);
        roster.extend(reserved);
        Ok((source, profile, roster))
    }

    async fn fork(
        &self,
        from_seat_id: &str,
        briefs: &[String],
        sessions: &Arc<SeatSessions>,
    ) -> Result<SeatOpenOutcome, rpc::Error> {
        let (source, profile, roster) = self.resolve_source(from_seat_id, briefs).await?;
        let own_turn = self
            .opener
            .as_ref()
            .is_some_and(|job| job.session_id == source.session_id);
        if !own_turn
            && (self.server.bot_groups.has_inflight(&source.session_id)
                || self
                    .server
                    .live(&source.session_id)
                    .is_ok_and(|l| lock(&l.projection).busy()))
        {
            return Err(invalid("源席位正在运行，无法分叉"));
        }
        let openings = Opening::forks(
            &self.server.bot_groups,
            from_seat_id,
            &profile,
            briefs,
            &roster,
            room_released_seats(self.group, self.thread),
        );
        if own_turn {
            let seat_ids = openings.iter().map(|s| s.seat_id.clone()).collect();
            lock(&self.server.bot_groups.active)
                .get_mut(&source.session_id)
                .ok_or_else(|| invalid(NOT_IN_TURN))?
                .deferred
                .extend(openings);
            return Ok(SeatOpenOutcome::Deferred(seat_ids));
        }
        let live = self
            .server
            .open_existing_headless(PathBuf::from(&source.session_path))
            .await?;
        fork_seats(self.server, &live, sessions, openings)
            .await
            .map(SeatOpenOutcome::Ready)
    }

    async fn open(
        &self,
        kind: Kind,
        sessions: &Arc<SeatSessions>,
    ) -> Result<SeatOpenOutcome, rpc::Error> {
        match kind {
            Kind::Fork {
                from_seat_id,
                brief,
            } => self.fork(&from_seat_id, &[brief], sessions).await,
            Kind::Batch {
                from_seat_id,
                briefs,
            } => self.fork(&from_seat_id, &briefs, sessions).await,
            Kind::Cold {
                name,
                brief,
                runtime,
                model,
                permission_mode,
            } => {
                let (_, mut profile, roster) = self
                    .resolve_source(self.cold_source()?, std::slice::from_ref(&brief))
                    .await?;
                profile.name = validate_cold_seat_name(&name, &roster).map_err(map_bot_err)?;
                profile.configure_cold(self.server, runtime, model, permission_mode)?;
                let seat_id = self.server.bot_groups.mint_id("seat");
                let seats_dir = self.group.path.join("seats");
                profile.cwd = seats_dir.join(&seat_id);
                profile.inherit_defaults(&self.server.home).await;
                let opening = Opening {
                    seat_id,
                    brief,
                    profile,
                    origin: BotGroupSeatOrigin::Cold,
                };
                let title = room_session_title(self.group, self.thread);
                let seat = opening
                    .cold_start(self.server, sessions.clone(), title, seats_dir)
                    .await?;
                Ok(SeatOpenOutcome::Ready(vec![seat]))
            }
        }
    }

    async fn commit(
        self,
        guard: tokio::sync::OwnedMutexGuard<()>,
        opened: Vec<OpenedSeat>,
        sessions: Arc<SeatSessions>,
    ) -> Reply {
        let opener = self.opener;
        let (group, seat_ids, _) = edit_room_snapshots(
            self.server,
            self.group.id.clone(),
            self.thread.map(str::to_owned),
            guard,
            true,
            move |room| {
                if let Some(job) = &opener {
                    room.require_active_member(job)?;
                }
                room.open_seats(opener.as_ref(), opened, sessions)
            },
        )
        .await?;
        value(BotGroupOpenSeatResult { group, seat_ids })
    }
}

pub(in crate::app_server) async fn open_seat(
    server: &Arc<Server>,
    p: BotGroupOpenSeatParams,
    caller: Option<&ThreadId>,
) -> Reply {
    bots::require_bots_enabled(server)?;
    let guard = server
        .bot_groups
        .group_mutex(&p.group_id)
        .lock_owned()
        .await;
    let id = p.group_id;
    let (group, all) = run_group_op(server, move |groups, bots| {
        Ok((groups.get(&id)?, bots.list()?))
    })
    .await?;
    SeatSessions::open(server, async |sessions| {
        let room = OpeningRoom::new(server, &group, p.thread_id.as_deref(), &all, caller)?;
        match room.open(p.kind, &sessions).await? {
            SeatOpenOutcome::Ready(opened) => room.commit(guard, opened, sessions).await,
            SeatOpenOutcome::Deferred(seat_ids) => {
                value(BotGroupOpenSeatResult { group, seat_ids })
            }
        }
    })
    .await
}

pub(in crate::app_server::bot_groups) async fn keep_seat(
    server: &Arc<Server>,
    p: BotGroupSeatParams,
) -> Reply {
    let (group, ()) = edit_room(server, p.group_id, p.thread_id, true, move |room| {
        let seat = room_membership_mut(room.group, room.thread)?
            .members
            .iter_mut()
            .find(|m| m.seat_id == p.seat_id)
            .and_then(|m| m.derived.as_mut())
            .ok_or_else(|| BotError::invalid("只能留下本房间的派生席"))?;
        seat.kept = true;
        Ok(())
    })
    .await?;
    value(group)
}

pub(in crate::app_server::bot_groups) async fn release_seat(
    server: &Arc<Server>,
    p: BotGroupSeatParams,
) -> Reply {
    let (group, ()) = edit_room(server, p.group_id, p.thread_id, false, move |room| {
        room.release_seat(&p.seat_id)?;
        room.reconcile_requests(None)
    })
    .await?;
    value(group)
}

impl RoomEdit<'_> {
    pub(super) fn should_release(&self, seat_id: &str, results: &HashMap<u64, u64>) -> bool {
        if self
            .member(seat_id)
            .and_then(|m| m.derived.as_ref())
            .is_none_or(|d| d.kept)
        {
            return false;
        }
        let Some(request) = self
            .rows
            .iter()
            .find(|row| row.intent == Some(Intent::Handoff) && row.to.as_deref() == Some(seat_id))
        else {
            return false;
        };
        match request.request_view.as_ref().map(|v| v.status) {
            Some(Status::Done) => true,
            Some(Status::Blocked) if request.request_stop.is_none() => results
                .get(&request.seq)
                .is_some_and(|seq| self.seat_reported_blocked(seat_id, *seq)),
            _ => false,
        }
    }

    fn seat_reported_blocked(&self, seat_id: &str, result_seq: u64) -> bool {
        self.rows.iter().any(|row| {
            row.seq == result_seq
                && row.intent == Some(Intent::Blocked)
                && matches!(&row.author, BotGroupAuthor::Seat { seat_id: author, .. } if author == seat_id)
        })
    }

    pub(super) fn release_seat(&mut self, seat_id: &str) -> BotResult<()> {
        let index = self
            .members
            .iter()
            .position(|m| m.seat_id == seat_id && m.derived.is_some())
            .ok_or_else(|| BotError::invalid("只能释放本房间的派生席"))?;
        self.stop(Some(seat_id))?;
        self.members.remove(index);
        self.group.model_overrides.remove(seat_id);
        let room = room_membership_mut(self.group, self.thread)?;
        let member = room.members.remove(index);
        let seat = &self.profiles[seat_id];
        room.former.push(member.session_id.clone());
        room.released.push(BotGroupReleasedSeat {
            seat_id: member.seat_id.clone(),
            seat_name: seat.name.clone(),
            avatar: seat.avatar.clone(),
            released_at: tiechui_session::now_ms(),
        });
        self.changes.release = Some((member.seat_id, member.session_id));
        Ok(())
    }

    pub(super) fn open_seats(
        &mut self,
        opener: Option<&QueuedTurnJob>,
        opened: Vec<OpenedSeat>,
        sessions: Arc<SeatSessions>,
    ) -> BotResult<Vec<String>> {
        self.changes.opened_sessions = Some(sessions);
        let mut ids = Vec::with_capacity(opened.len());
        for OpenedSeat {
            member,
            profile,
            brief,
        } in opened
        {
            let id = member.seat_id.clone();
            self.profiles.insert(id.clone(), profile);
            room_membership_mut(self.group, self.thread)?
                .members
                .push(member.clone());
            self.members.push(member);
            let mut row = if let Some(job) = opener {
                self.member_post(job, brief, Some(Intent::Handoff), &[])?.0
            } else {
                let mut row = self.row(None, brief)?;
                row.refs = resolve_group_refs(&self.rows, &row.text, &[]);
                row.author = BotGroupAuthor::User;
                row.intent = Some(Intent::Handoff);
                update_room_latest_and_title(
                    self.group,
                    self.thread,
                    None,
                    &row.text,
                    false,
                    row.created_at,
                );
                row
            };
            row.to = Some(id.clone());
            self.wake(&id, row)?;
            ids.push(id);
        }
        self.reconcile_requests(None)?;
        Ok(ids)
    }
}
