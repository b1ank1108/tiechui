//! Delta-debugging counterexample shrinker for the app-server session model checker.

use std::fmt::Write as _;
use std::path::Path;

use super::actions::{ModelAction, SequenceConfig, SessionRpcAction};
use super::invariants::{InvariantId, InvariantViolation};
use super::runner::{SessionTemplate, run_actions_with_template};

#[derive(Debug, Clone)]
pub(super) struct ShrunkCounterexample {
    pub(super) seed: u64,
    pub(super) symlink_home: bool,
    pub(super) invariant: InvariantId,
    pub(super) original_len: usize,
    pub(super) actions: Vec<ModelAction>,
    pub(super) violation: InvariantViolation,
    pub(super) confirmed: bool,
}

pub(super) fn shrink_counterexample(
    root: &Path,
    seed: u64,
    config: &SequenceConfig,
    failing_actions: &[ModelAction],
    target: InvariantId,
    target_message: Option<&str>,
    template: &SessionTemplate,
) -> Option<ShrunkCounterexample> {
    let matches =
        |v: &InvariantViolation| v.id == target && target_message.is_none_or(|m| v.message == m);
    shrink_with_probe(
        seed,
        config.use_symlink_home(seed),
        failing_actions,
        target,
        |candidate| {
            let report = run_actions_with_template(root, seed, config, candidate, template);
            report.violations.into_iter().find(&matches)
        },
    )
}

pub(super) fn shrink_with_probe(
    seed: u64,
    symlink_home: bool,
    failing_actions: &[ModelAction],
    target: InvariantId,
    probe: impl Fn(&[ModelAction]) -> Option<InvariantViolation>,
) -> Option<ShrunkCounterexample> {
    probe(failing_actions)?;
    let original_len = failing_actions.len();
    let mut current = failing_actions.to_vec();

    ddmin_chunks(&mut current, &probe);
    remove_single_steps(&mut current, &probe);
    if simplify_actions(&mut current, &probe) {
        remove_single_steps(&mut current, &probe);
    }

    let violation = probe(&current)?;
    Some(ShrunkCounterexample {
        seed,
        symlink_home,
        invariant: target,
        original_len,
        actions: current,
        violation,
        confirmed: true,
    })
}

fn ddmin_chunks(
    current: &mut Vec<ModelAction>,
    probe: &impl Fn(&[ModelAction]) -> Option<InvariantViolation>,
) {
    let mut granularity = 2usize;
    while current.len() >= 2 && granularity <= current.len() {
        let chunk_size = current.len().div_ceil(granularity);
        let mut reduced = false;
        let mut start = 0;
        while start < current.len() {
            let end = (start + chunk_size).min(current.len());
            let mut complement = Vec::with_capacity(current.len() - (end - start));
            complement.extend_from_slice(&current[..start]);
            complement.extend_from_slice(&current[end..]);
            if !complement.is_empty() && probe(&complement).is_some() {
                *current = complement;
                granularity = granularity.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if granularity >= current.len() {
                break;
            }
            granularity = (granularity * 2).min(current.len());
        }
    }
}

fn remove_single_steps(
    current: &mut Vec<ModelAction>,
    probe: &impl Fn(&[ModelAction]) -> Option<InvariantViolation>,
) {
    loop {
        let mut changed = false;
        let mut idx = current.len();
        while idx > 0 {
            idx -= 1;
            let mut candidate = current.clone();
            candidate.remove(idx);
            if probe(&candidate).is_some() {
                *current = candidate;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn simplify_actions(
    current: &mut [ModelAction],
    probe: &impl Fn(&[ModelAction]) -> Option<InvariantViolation>,
) -> bool {
    let mut changed = false;
    for idx in 0..current.len() {
        for simpler in action_simplifications(current[idx]) {
            let saved = current[idx];
            current[idx] = simpler;
            if probe(current).is_some() {
                changed = true;
                break;
            }
            current[idx] = saved;
        }
    }
    changed
}

fn open_path_simplifications(
    client: usize,
    slot: usize,
    with_resume: bool,
    bad_model: bool,
) -> Vec<SessionRpcAction> {
    let mut out = Vec::new();
    if with_resume {
        out.push(SessionRpcAction::OpenPath {
            client,
            slot,
            with_resume: false,
            bad_model,
        });
    }
    if bad_model {
        out.push(SessionRpcAction::OpenPath {
            client,
            slot,
            with_resume: false,
            bad_model: false,
        });
    }
    out
}

fn rpc_action_simplifications(rpc: SessionRpcAction) -> Vec<SessionRpcAction> {
    match rpc {
        SessionRpcAction::OpenPath {
            client,
            slot,
            with_resume,
            bad_model,
        } => open_path_simplifications(client, slot, with_resume, bad_model),
        SessionRpcAction::Close {
            client,
            slot,
            keep_running: true,
        } => vec![SessionRpcAction::Close {
            client,
            slot,
            keep_running: false,
        }],
        SessionRpcAction::Close {
            keep_running: false,
            ..
        }
        | SessionRpcAction::OpenNew { .. }
        | SessionRpcAction::Submit { .. }
        | SessionRpcAction::Reload { .. }
        | SessionRpcAction::Snapshot { .. }
        | SessionRpcAction::Group(_) => Vec::new(),
    }
}

fn settle_simplifications(pick: usize) -> Vec<ModelAction> {
    let mut out = Vec::new();
    if pick > 0 {
        out.push(ModelAction::SettleInFlight { pick: 0 });
    }
    out.push(ModelAction::AdvanceInFlight { pick: 0 });
    out
}

fn action_simplifications(action: ModelAction) -> Vec<ModelAction> {
    match action {
        ModelAction::Rpc(rpc) => rpc_action_simplifications(rpc)
            .into_iter()
            .map(ModelAction::Rpc)
            .collect(),
        ModelAction::SettleInFlight { pick } => settle_simplifications(pick),
        ModelAction::AdvanceInFlight { pick } => (pick > 0)
            .then_some(ModelAction::AdvanceInFlight { pick: 0 })
            .into_iter()
            .collect(),
        ModelAction::InjectOpenFailure { skip } => (skip > 0)
            .then_some(ModelAction::InjectOpenFailure { skip: 0 })
            .into_iter()
            .collect(),
        ModelAction::Disconnect { .. }
        | ModelAction::Reconnect { .. }
        | ModelAction::Background(_) => Vec::new(),
    }
}

pub(super) fn format_counterexample(cx: &ShrunkCounterexample) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "VIOLATION [{:?}] seed={} symlink_home={} confirmed={}",
        cx.invariant, cx.seed, cx.symlink_home, cx.confirmed
    );
    let _ = writeln!(
        out,
        "  message: {} ({})",
        cx.violation.message, cx.violation.detail
    );
    let _ = writeln!(
        out,
        "  minimal actions ({} -> {}):",
        cx.original_len,
        cx.actions.len()
    );
    for (i, act) in cx.actions.iter().enumerate() {
        let _ = writeln!(out, "    {i}: {}", act.format());
    }
    out
}
