//! Actions, seeded PRNG, and action sequence generation for the app-server session model checker.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rng {
    state: u64,
}

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        let mixed = splitmix64(seed ^ 0x9e37_79b9_7f4a_7c15);
        Self {
            state: if mixed == 0 {
                0x243f_6a88_85a3_08d3
            } else {
                mixed
            },
        }
    }

    pub(super) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        splitmix64(self.state)
    }

    pub(super) fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "rng bound must be positive");
        (self.next_u64() as usize) % bound
    }

    pub(super) fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubmitOpKind {
    UserInputFollowUp,
    UserInputSteer,
    InputBlocked(bool),
    Interrupt,
    SwitchRuntime {
        to_alt: bool,
        same_runtime_model: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundStep {
    Yield,
    FlushBlocking,
    Tick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupAction {
    SendTurn {
        client: usize,
        seat: usize,
    },
    ViewerOpenMember {
        client: usize,
        seat: usize,
    },
    OpenSeatFork {
        client: usize,
        source_seat: usize,
        batch: bool,
    },
    OpenSeatCold {
        client: usize,
        alt_runtime: bool,
    },
    ReleaseSeat {
        client: usize,
        seat: usize,
    },
    KeepSeat {
        client: usize,
        seat: usize,
    },
    SetGroupModel {
        client: usize,
        seat: usize,
        alt_runtime: bool,
    },
}

impl GroupAction {
    pub(super) fn format(self) -> String {
        match self {
            Self::SendTurn { client, seat } => format!("group_send(C{client},seat={seat})"),
            Self::ViewerOpenMember { client, seat } => {
                format!("group_viewer_open(C{client},seat={seat})")
            }
            Self::OpenSeatFork {
                client,
                source_seat,
                batch,
            } => format!("group_open_fork(C{client},src={source_seat},batch={batch})"),
            Self::OpenSeatCold {
                client,
                alt_runtime,
            } => format!("group_open_cold(C{client},alt={alt_runtime})"),
            Self::ReleaseSeat { client, seat } => {
                format!("group_release_seat(C{client},seat={seat})")
            }
            Self::KeepSeat { client, seat } => format!("group_keep_seat(C{client},seat={seat})"),
            Self::SetGroupModel {
                client,
                seat,
                alt_runtime,
            } => format!("group_set_model(C{client},seat={seat},alt={alt_runtime})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionRpcAction {
    OpenNew {
        client: usize,
        slot: usize,
    },
    OpenPath {
        client: usize,
        slot: usize,
        with_resume: bool,
        bad_model: bool,
    },
    Close {
        client: usize,
        slot: usize,
        keep_running: bool,
    },
    Submit {
        client: usize,
        slot: usize,
        op: SubmitOpKind,
    },
    Reload {
        client: usize,
        slot: usize,
    },
    Snapshot {
        client: usize,
        slot: usize,
    },
    Group(GroupAction),
}

impl SessionRpcAction {
    pub(super) fn format(self) -> String {
        match self {
            Self::OpenNew { client, slot } => format!("open_new(C{client},S{slot})"),
            Self::OpenPath {
                client,
                slot,
                with_resume,
                bad_model,
            } => {
                if bad_model {
                    format!("open_path(C{client},S{slot},resume={with_resume},bad_model=true)")
                } else {
                    format!("open_path(C{client},S{slot},resume={with_resume})")
                }
            }
            Self::Close {
                client,
                slot,
                keep_running,
            } => format!("close(C{client},S{slot},keep={keep_running})"),
            Self::Submit { client, slot, op } => format!("submit(C{client},S{slot},{op:?})"),
            Self::Reload { client, slot } => format!("reload(C{client},S{slot})"),
            Self::Snapshot { client, slot } => format!("snapshot(C{client},S{slot})"),
            Self::Group(group) => group.format(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelAction {
    Rpc(SessionRpcAction),
    Disconnect { client: usize },
    Reconnect { client: usize },
    AdvanceInFlight { pick: usize },
    SettleInFlight { pick: usize },
    Background(BackgroundStep),
    InjectOpenFailure { skip: usize },
}

impl ModelAction {
    pub(super) fn format(self) -> String {
        match self {
            Self::Rpc(rpc) => rpc.format(),
            Self::Disconnect { client } => format!("disconnect(C{client})"),
            Self::Reconnect { client } => format!("reconnect(C{client})"),
            Self::AdvanceInFlight { pick } => format!("advance({pick})"),
            Self::SettleInFlight { pick } => format!("settle({pick})"),
            Self::Background(step) => format!("bg({step:?})"),
            Self::InjectOpenFailure { skip } => format!("inject_open_fail(skip={skip})"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SequenceConfig {
    pub(super) client_count: usize,
    pub(super) session_slots: usize,
    pub(super) preseeded_slots: usize,
    pub(super) min_steps: usize,
    pub(super) max_steps: usize,
    pub(super) symlink_home_every: u64,
    pub(super) group_every: u64,
}

impl Default for SequenceConfig {
    fn default() -> Self {
        Self {
            client_count: 3,
            session_slots: 2,
            preseeded_slots: 1,
            min_steps: 8,
            max_steps: 16,
            symlink_home_every: 16,
            group_every: 8,
        }
    }
}

impl SequenceConfig {
    pub(super) fn use_symlink_home(&self, seed: u64) -> bool {
        self.symlink_home_every > 0 && seed.is_multiple_of(self.symlink_home_every)
    }

    pub(super) fn use_group(&self, seed: u64) -> bool {
        self.group_every > 0 && seed.is_multiple_of(self.group_every)
    }
}

pub(super) fn generate_sequence(seed: u64, config: &SequenceConfig) -> Vec<ModelAction> {
    let mut rng = Rng::new(seed);
    let span = config.max_steps.saturating_sub(config.min_steps) + 1;
    let body_len = config.min_steps + rng.next_usize(span);
    let with_group = config.use_group(seed);
    let mut actions = Vec::with_capacity(body_len + 8);

    append_opening_prefix(&mut rng, config, with_group, &mut actions);
    for _ in 0..body_len {
        actions.push(sample_action(&mut rng, config, with_group));
    }
    actions
}

fn append_group_opening_prefix(
    rng: &mut Rng,
    c0: usize,
    c1: usize,
    actions: &mut Vec<ModelAction>,
) {
    if rng.next_bool() {
        actions.push(ModelAction::Rpc(SessionRpcAction::Group(
            GroupAction::SetGroupModel {
                client: c0,
                seat: 0,
                alt_runtime: rng.next_bool(),
            },
        )));
        actions.push(ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        });
    }
    actions.push(ModelAction::Rpc(SessionRpcAction::Group(
        GroupAction::ViewerOpenMember {
            client: c1,
            seat: 0,
        },
    )));
    actions.push(ModelAction::Rpc(SessionRpcAction::Group(
        GroupAction::SendTurn {
            client: c0,
            seat: 0,
        },
    )));
    actions.push(ModelAction::AdvanceInFlight {
        pick: rng.next_usize(8),
    });
    actions.push(ModelAction::SettleInFlight {
        pick: rng.next_usize(8),
    });
}

fn append_single_open_prefix(rng: &mut Rng, c0: usize, actions: &mut Vec<ModelAction>) {
    actions.push(ModelAction::Rpc(SessionRpcAction::OpenPath {
        client: c0,
        slot: 0,
        with_resume: false,
        bad_model: false,
    }));
    actions.push(ModelAction::SettleInFlight {
        pick: rng.next_usize(8),
    });
}

fn append_bad_model_reopen_prefix(c1: usize, c2: usize, actions: &mut Vec<ModelAction>) {
    actions.extend([
        ModelAction::Rpc(SessionRpcAction::OpenPath {
            client: c1,
            slot: 0,
            with_resume: false,
            bad_model: true,
        }),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Tick),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Rpc(SessionRpcAction::OpenPath {
            client: c2,
            slot: 0,
            with_resume: false,
            bad_model: false,
        }),
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::SettleInFlight { pick: 0 },
    ]);
}

fn append_keep_running_prefix(
    rng: &mut Rng,
    client_count: usize,
    c0: usize,
    c1: usize,
    actions: &mut Vec<ModelAction>,
) {
    let c2 = (c1 + 1) % client_count;
    actions.extend([
        ModelAction::Rpc(SessionRpcAction::OpenPath {
            client: c0,
            slot: 0,
            with_resume: false,
            bad_model: false,
        }),
        ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        },
        ModelAction::Rpc(SessionRpcAction::Submit {
            client: c0,
            slot: 0,
            op: SubmitOpKind::UserInputFollowUp,
        }),
        ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Rpc(SessionRpcAction::Close {
            client: c0,
            slot: 0,
            keep_running: true,
        }),
        ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        },
    ]);
    if rng.next_bool() {
        append_bad_model_reopen_prefix(c1, c2, actions);
    } else {
        actions.extend([
            ModelAction::Background(BackgroundStep::Tick),
            ModelAction::Background(BackgroundStep::FlushBlocking),
            ModelAction::Background(BackgroundStep::Yield),
            ModelAction::Background(BackgroundStep::FlushBlocking),
            ModelAction::Background(BackgroundStep::Yield),
        ]);
        if rng.next_bool() {
            actions.push(ModelAction::Rpc(SessionRpcAction::OpenPath {
                client: c1,
                slot: 0,
                with_resume: false,
                bad_model: false,
            }));
        }
    }
}

fn append_concurrent_open_prefix(
    rng: &mut Rng,
    c0: usize,
    c1: usize,
    actions: &mut Vec<ModelAction>,
) {
    actions.extend([
        ModelAction::Rpc(SessionRpcAction::OpenPath {
            client: c0,
            slot: 0,
            with_resume: false,
            bad_model: false,
        }),
        ModelAction::Rpc(SessionRpcAction::OpenPath {
            client: c1,
            slot: 0,
            with_resume: false,
            bad_model: false,
        }),
        ModelAction::AdvanceInFlight {
            pick: rng.next_usize(8),
        },
        ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        },
        ModelAction::SettleInFlight {
            pick: rng.next_usize(8),
        },
    ]);
}

fn append_opening_prefix(
    rng: &mut Rng,
    config: &SequenceConfig,
    with_group: bool,
    actions: &mut Vec<ModelAction>,
) {
    if config.preseeded_slots == 0 {
        return;
    }
    let shape = rng.next_usize(100);
    let c0 = rng.next_usize(config.client_count);
    let c1 = (c0 + 1) % config.client_count;
    if with_group && shape < 35 {
        append_group_opening_prefix(rng, c0, c1, actions);
        return;
    }
    match shape {
        0..=29 => append_single_open_prefix(rng, c0, actions),
        30..=54 => append_keep_running_prefix(rng, config.client_count, c0, c1, actions),
        55..=79 => append_concurrent_open_prefix(rng, c0, c1, actions),
        _ => {}
    }
}

fn sample_slot(rng: &mut Rng, session_slots: usize) -> usize {
    if session_slots > 1 && rng.next_usize(100) < 75 {
        0
    } else {
        rng.next_usize(session_slots)
    }
}

fn sample_connection_action(roll: usize, client: usize) -> ModelAction {
    if roll <= 61 {
        ModelAction::Disconnect { client }
    } else {
        ModelAction::Reconnect { client }
    }
}

fn sample_in_flight_action(rng: &mut Rng, roll: usize) -> ModelAction {
    let pick = rng.next_usize(16);
    if roll <= 78 {
        ModelAction::AdvanceInFlight { pick }
    } else {
        ModelAction::SettleInFlight { pick }
    }
}

fn sample_non_group_action(
    rng: &mut Rng,
    roll: usize,
    client: usize,
    slot: usize,
    with_group: bool,
) -> ModelAction {
    match roll {
        0..=55 => ModelAction::Rpc(sample_rpc_action(rng, roll, client, slot)),
        56..=66 => sample_connection_action(roll, client),
        67..=89 => sample_in_flight_action(rng, roll),
        90..=96 => ModelAction::Background(sample_background_step(rng)),
        _ => ModelAction::InjectOpenFailure {
            skip: usize::from(with_group && rng.next_bool()),
        },
    }
}

fn sample_action(rng: &mut Rng, config: &SequenceConfig, with_group: bool) -> ModelAction {
    let roll = rng.next_usize(100);
    let client = rng.next_usize(config.client_count);
    let slot = sample_slot(rng, config.session_slots);
    if with_group && roll < 24 {
        return ModelAction::Rpc(SessionRpcAction::Group(sample_group_action(rng, client)));
    }
    sample_non_group_action(rng, roll, client, slot, with_group)
}

fn sample_rpc_action(rng: &mut Rng, roll: usize, client: usize, slot: usize) -> SessionRpcAction {
    match roll {
        0..=4 => SessionRpcAction::OpenNew { client, slot },
        5..=17 => SessionRpcAction::OpenPath {
            client,
            slot,
            with_resume: rng.next_bool(),
            bad_model: rng.next_usize(100) < 8,
        },
        18..=29 => SessionRpcAction::Close {
            client,
            slot,
            keep_running: rng.next_usize(100) < 65,
        },
        30..=45 => SessionRpcAction::Submit {
            client,
            slot,
            op: sample_submit_op(rng),
        },
        46..=50 => SessionRpcAction::Reload { client, slot },
        _ => SessionRpcAction::Snapshot { client, slot },
    }
}

fn sample_group_action(rng: &mut Rng, client: usize) -> GroupAction {
    let seat = rng.next_usize(4);
    match rng.next_usize(100) {
        0..=21 => GroupAction::SendTurn { client, seat },
        22..=39 => GroupAction::ViewerOpenMember { client, seat },
        40..=57 => GroupAction::OpenSeatFork {
            client,
            source_seat: rng.next_usize(2),
            batch: rng.next_bool(),
        },
        58..=69 => GroupAction::OpenSeatCold {
            client,
            alt_runtime: rng.next_bool(),
        },
        70..=83 => GroupAction::ReleaseSeat { client, seat },
        84..=90 => GroupAction::KeepSeat { client, seat },
        _ => GroupAction::SetGroupModel {
            client,
            seat: rng.next_usize(2),
            alt_runtime: rng.next_bool(),
        },
    }
}

fn sample_submit_op(rng: &mut Rng) -> SubmitOpKind {
    match rng.next_usize(100) {
        0..=34 => SubmitOpKind::UserInputFollowUp,
        35..=52 => SubmitOpKind::UserInputSteer,
        53..=64 => SubmitOpKind::InputBlocked(rng.next_bool()),
        65..=76 => SubmitOpKind::Interrupt,
        _ => SubmitOpKind::SwitchRuntime {
            to_alt: rng.next_bool(),
            same_runtime_model: rng.next_usize(100) < 25,
        },
    }
}

fn sample_background_step(rng: &mut Rng) -> BackgroundStep {
    match rng.next_usize(100) {
        0..=39 => BackgroundStep::Tick,
        40..=69 => BackgroundStep::Yield,
        _ => BackgroundStep::FlushBlocking,
    }
}
