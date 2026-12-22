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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundStep {
    Yield,
    FlushBlocking,
    Tick,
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
}

impl SessionRpcAction {
    pub(super) fn format(self) -> String {
        match self {
            Self::OpenNew { client, slot } => format!("open_new(C{client},S{slot})"),
            Self::OpenPath {
                client,
                slot,
                with_resume,
            } => format!("open_path(C{client},S{slot},resume={with_resume})"),
            Self::Close {
                client,
                slot,
                keep_running,
            } => format!("close(C{client},S{slot},keep={keep_running})"),
            Self::Submit { client, slot, op } => format!("submit(C{client},S{slot},{op:?})"),
            Self::Reload { client, slot } => format!("reload(C{client},S{slot})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelAction {
    Rpc(SessionRpcAction),
    Disconnect { client: usize },
    Reconnect { client: usize },
    AdvanceInFlight { pick: usize },
    Background(BackgroundStep),
}

impl ModelAction {
    pub(super) fn format(self) -> String {
        match self {
            Self::Rpc(rpc) => rpc.format(),
            Self::Disconnect { client } => format!("disconnect(C{client})"),
            Self::Reconnect { client } => format!("reconnect(C{client})"),
            Self::AdvanceInFlight { pick } => format!("advance({pick})"),
            Self::Background(step) => format!("bg({step:?})"),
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
}

impl Default for SequenceConfig {
    fn default() -> Self {
        Self {
            client_count: 3,
            session_slots: 2,
            preseeded_slots: 1,
            min_steps: 12,
            max_steps: 24,
        }
    }
}

pub(super) fn generate_sequence(seed: u64, config: &SequenceConfig) -> Vec<ModelAction> {
    let mut rng = Rng::new(seed);
    let span = config.max_steps.saturating_sub(config.min_steps) + 1;
    let len = config.min_steps + rng.next_usize(span);
    let mut actions = Vec::with_capacity(len);
    for _ in 0..len {
        actions.push(sample_action(&mut rng, config));
    }
    actions
}

fn sample_action(rng: &mut Rng, config: &SequenceConfig) -> ModelAction {
    let roll = rng.next_usize(100);
    let client = rng.next_usize(config.client_count);
    let slot = rng.next_usize(config.session_slots);
    match roll {
        0..=57 => ModelAction::Rpc(sample_rpc_action(rng, roll, client, slot)),
        58..=65 => ModelAction::Disconnect { client },
        66..=71 => ModelAction::Reconnect { client },
        72..=89 => ModelAction::AdvanceInFlight {
            pick: rng.next_usize(16),
        },
        _ => ModelAction::Background(sample_background_step(rng)),
    }
}

fn sample_rpc_action(rng: &mut Rng, roll: usize, client: usize, slot: usize) -> SessionRpcAction {
    match roll {
        0..=7 => SessionRpcAction::OpenNew { client, slot },
        8..=25 => SessionRpcAction::OpenPath {
            client,
            slot,
            with_resume: rng.next_bool(),
        },
        26..=37 => SessionRpcAction::Close {
            client,
            slot,
            keep_running: rng.next_bool(),
        },
        38..=49 => SessionRpcAction::Submit {
            client,
            slot,
            op: sample_submit_op(rng),
        },
        _ => SessionRpcAction::Reload { client, slot },
    }
}

fn sample_submit_op(rng: &mut Rng) -> SubmitOpKind {
    match rng.next_usize(4) {
        0 => SubmitOpKind::UserInputFollowUp,
        1 => SubmitOpKind::UserInputSteer,
        2 => SubmitOpKind::InputBlocked(rng.next_bool()),
        _ => SubmitOpKind::Interrupt,
    }
}

fn sample_background_step(rng: &mut Rng) -> BackgroundStep {
    match rng.next_usize(3) {
        0 => BackgroundStep::Yield,
        1 => BackgroundStep::FlushBlocking,
        _ => BackgroundStep::Tick,
    }
}
