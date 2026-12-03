use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::RangeInclusive;

use tiechui_providers::pricing::{BillableTokens, resolve_cost_usd};

use super::scanner::{ScannedCorpus, ScannedSession};
use super::time::LocalDate;
use super::types::{
    ParsedUsageTurn, UsageDailyPoint, UsageHeatmapDay, UsageModelBreakdown, UsageProjectBreakdown,
    UsageProjectKind, UsageQueryParams, UsageRecentSession, UsageScope, UsageSnapshot,
    UsageSummary, UsageTokens,
};

const HEATMAP_DAYS: i64 = 42;
const TOP_MODEL_LIMIT: usize = 6;
const RECENT_SESSION_LIMIT: usize = 20;
const MAX_ALL_RANGE_DAYS: i64 = 3650;

#[derive(Default)]
struct DailyAcc {
    tokens: UsageTokens,
    sessions: HashSet<usize>,
    turns: u64,
    cost_usd: f64,
    has_priced: bool,
    by_model: BTreeMap<String, u64>,
}

#[derive(Default)]
struct HeatmapAcc {
    total_tokens: u64,
    sessions: HashSet<usize>,
    turns: u64,
    cost_usd: f64,
    has_priced: bool,
}

#[derive(Default)]
struct ModelAcc {
    tokens: UsageTokens,
    sessions: HashSet<usize>,
    turns: u64,
    cost_usd: f64,
    has_priced: bool,
    has_unpriced: bool,
}

struct ProjectAcc {
    id: String,
    name: String,
    kind: UsageProjectKind,
    avatar: Option<String>,
    tokens: UsageTokens,
    sessions: HashSet<usize>,
    turns: u64,
    cost_usd: f64,
    has_priced: bool,
    has_unpriced: bool,
}

#[derive(Default)]
struct ModelStat {
    total_tokens: u64,
    latest_timestamp_ms: u64,
}

struct SessionRangeAcc<'a> {
    session: &'a ScannedSession,
    tokens: UsageTokens,
    turns: u64,
    latest_timestamp_ms: u64,
    cost_usd: f64,
    has_priced: bool,
    has_unpriced: bool,
    model_stats: HashMap<String, ModelStat>,
}

pub fn aggregate(
    corpus: &ScannedCorpus,
    params: UsageQueryParams,
    scanned_at_ms: u64,
    now_ms: u64,
) -> UsageSnapshot {
    let today = LocalDate::from_unix_ms(now_ms);
    let min_range_date = params
        .range
        .window_days()
        .map(|days| today.shift_days(-(days - 1)));
    let heatmap_start = today.shift_days(-(HEATMAP_DAYS - 1));
    let heatmap_window = heatmap_start..=today;

    let mut summary_tokens = UsageTokens::default();
    let mut summary_turns: u64 = 0;
    let mut zero_cache_read_turns: u64 = 0;
    let mut summary_cost_usd: f64 = 0.0;
    let mut summary_has_priced = false;
    let mut active_dates: HashSet<LocalDate> = HashSet::new();
    let mut active_sessions: HashSet<usize> = HashSet::new();
    let mut priced_models: HashSet<String> = HashSet::new();
    let mut unpriced_models: BTreeSet<String> = BTreeSet::new();
    let mut earliest_active_date: Option<LocalDate> = None;
    let mut latest_active_date: Option<LocalDate> = None;

    let mut daily_map: HashMap<LocalDate, DailyAcc> = HashMap::new();
    let mut heatmap_map: HashMap<LocalDate, HeatmapAcc> = HashMap::new();
    let mut model_map: HashMap<String, ModelAcc> = HashMap::new();
    let mut project_map: HashMap<String, ProjectAcc> = HashMap::new();
    let mut recent_candidates: Vec<SessionRangeAcc<'_>> = Vec::new();

    for (session_idx, session) in corpus.sessions.iter().enumerate() {
        if session.external_cli && params.scope == UsageScope::Tiechui {
            continue;
        }
        if !session.source.matches_filter(params.source) {
            continue;
        }

        let mut session_acc: Option<SessionRangeAcc<'_>> = None;

        for turn in &session.turns {
            let turn_tokens = turn.usage_tokens();
            if turn_tokens.total == 0 {
                continue;
            }
            let turn_date = LocalDate::from_unix_ms(turn.timestamp_ms);
            let turn_cost = resolve_turn_cost(turn);

            record_heatmap_turn(
                &mut heatmap_map,
                &heatmap_window,
                turn_date,
                session_idx,
                turn_tokens.total,
                turn_cost,
            );

            if let Some(min_date) = min_range_date
                && (turn_date < min_date || turn_date > today)
            {
                continue;
            }

            summary_tokens.add_assign_tokens(turn_tokens);
            summary_turns += 1;
            if turn.cache_read == 0 {
                zero_cache_read_turns += 1;
            }
            active_dates.insert(turn_date);
            active_sessions.insert(session_idx);
            earliest_active_date = Some(match earliest_active_date {
                Some(prev) => prev.min(turn_date),
                None => turn_date,
            });
            latest_active_date = Some(match latest_active_date {
                Some(prev) => prev.max(turn_date),
                None => turn_date,
            });

            if let Some(cost) = turn_cost {
                summary_cost_usd += cost;
                summary_has_priced = true;
                priced_models.insert(turn.model.clone());
            } else {
                unpriced_models.insert(turn.model.clone());
            }

            let daily = daily_map.entry(turn_date).or_default();
            daily.tokens.add_assign_tokens(turn_tokens);
            daily.sessions.insert(session_idx);
            daily.turns += 1;
            if let Some(cost) = turn_cost {
                daily.cost_usd += cost;
                daily.has_priced = true;
            }
            *daily.by_model.entry(turn.model.clone()).or_insert(0) += turn_tokens.total;

            let model_entry = model_map.entry(turn.model.clone()).or_default();
            model_entry.tokens.add_assign_tokens(turn_tokens);
            model_entry.sessions.insert(session_idx);
            model_entry.turns += 1;
            if let Some(cost) = turn_cost {
                model_entry.cost_usd += cost;
                model_entry.has_priced = true;
            } else {
                model_entry.has_unpriced = true;
            }

            let proj_entry = project_map
                .entry(session.project_id.clone())
                .or_insert_with(|| ProjectAcc {
                    id: session.project_id.clone(),
                    name: session.project_name.clone(),
                    kind: session.project_kind,
                    avatar: session.bot_avatar.clone(),
                    tokens: UsageTokens::default(),
                    sessions: HashSet::new(),
                    turns: 0,
                    cost_usd: 0.0,
                    has_priced: false,
                    has_unpriced: false,
                });
            proj_entry.tokens.add_assign_tokens(turn_tokens);
            proj_entry.sessions.insert(session_idx);
            proj_entry.turns += 1;
            if let Some(cost) = turn_cost {
                proj_entry.cost_usd += cost;
                proj_entry.has_priced = true;
            } else {
                proj_entry.has_unpriced = true;
            }

            let s_acc = session_acc.get_or_insert_with(|| SessionRangeAcc {
                session,
                tokens: UsageTokens::default(),
                turns: 0,
                latest_timestamp_ms: 0,
                cost_usd: 0.0,
                has_priced: false,
                has_unpriced: false,
                model_stats: HashMap::new(),
            });
            s_acc.tokens.add_assign_tokens(turn_tokens);
            s_acc.turns += 1;
            s_acc.latest_timestamp_ms = s_acc.latest_timestamp_ms.max(turn.timestamp_ms);
            if let Some(cost) = turn_cost {
                s_acc.cost_usd += cost;
                s_acc.has_priced = true;
            } else {
                s_acc.has_unpriced = true;
            }
            let model_stat = s_acc.model_stats.entry(turn.model.clone()).or_default();
            model_stat.total_tokens = model_stat.total_tokens.saturating_add(turn_tokens.total);
            model_stat.latest_timestamp_ms = model_stat.latest_timestamp_ms.max(turn.timestamp_ms);
        }

        if let Some(acc) = session_acc {
            recent_candidates.push(acc);
        }
    }

    let daily = build_daily_series(
        params.range.window_days(),
        today,
        earliest_active_date,
        latest_active_date,
        &mut daily_map,
    );
    let heatmap = build_heatmap(heatmap_start, &heatmap_map);
    let by_model = build_model_breakdown(model_map, summary_tokens.total);
    let top_models = by_model
        .iter()
        .take(TOP_MODEL_LIMIT)
        .map(|row| row.model.clone())
        .collect();
    let by_project = build_project_breakdown(project_map, summary_tokens.total);
    let recent_sessions = build_recent_sessions(recent_candidates);

    let summary = UsageSummary {
        tokens: summary_tokens,
        sessions: active_sessions.len() as u64,
        turns: summary_turns,
        active_days: active_dates.len() as u64,
        zero_cache_read_turns,
        cache_reuse_rate: summary_tokens.cache_reuse_rate(),
        overview_cache_ratio: summary_tokens.overview_cache_ratio(),
        zero_cache_read_rate: (summary_turns > 0)
            .then(|| zero_cache_read_turns as f64 / summary_turns as f64),
        cost_usd: summary_has_priced.then_some(summary_cost_usd),
        priced_models: priced_models.len(),
        unpriced_models: unpriced_models.into_iter().collect(),
    };

    UsageSnapshot {
        source: params.source,
        scope: params.scope,
        range: params.range,
        scanned_at: scanned_at_ms,
        top_models,
        summary,
        daily,
        heatmap,
        by_model,
        by_project,
        recent_sessions,
    }
}

fn record_heatmap_turn(
    heatmap_map: &mut HashMap<LocalDate, HeatmapAcc>,
    trailing_42_days: &RangeInclusive<LocalDate>,
    turn_date: LocalDate,
    session_idx: usize,
    total_tokens: u64,
    turn_cost: Option<f64>,
) {
    if !trailing_42_days.contains(&turn_date) {
        return;
    }
    let slot = heatmap_map.entry(turn_date).or_default();
    slot.total_tokens = slot.total_tokens.saturating_add(total_tokens);
    slot.sessions.insert(session_idx);
    slot.turns += 1;
    if let Some(cost) = turn_cost {
        slot.cost_usd += cost;
        slot.has_priced = true;
    }
}

fn resolve_turn_cost(turn: &ParsedUsageTurn) -> Option<f64> {
    let billable = BillableTokens {
        input: turn.input,
        output: turn.output,
        cache_read: turn.cache_read,
        cache_write: turn.cache_write,
        cache_write_1h: turn.cache_write_1h,
    };
    resolve_cost_usd(&turn.model, billable, turn.cost_nano_usd)
}

fn build_daily_series(
    window_days: Option<i64>,
    today: LocalDate,
    earliest_active: Option<LocalDate>,
    latest_active: Option<LocalDate>,
    daily_map: &mut HashMap<LocalDate, DailyAcc>,
) -> Vec<UsageDailyPoint> {
    let (start_date, end_date) = match window_days {
        Some(days) => (today.shift_days(-(days - 1)), today),
        None => {
            let Some(earliest) = earliest_active else {
                return Vec::new();
            };
            let end = latest_active.map_or(today, |latest| today.max(latest));
            let min_allowed = end.shift_days(-(MAX_ALL_RANGE_DAYS - 1));
            (earliest.max(min_allowed), end)
        }
    };

    let span = end_date.days_since(start_date);
    if span < 0 {
        return Vec::new();
    }
    let mut series = Vec::with_capacity((span + 1) as usize);
    for offset in 0..=span {
        let day = start_date.shift_days(offset);
        let point = if let Some(acc) = daily_map.remove(&day) {
            UsageDailyPoint {
                date: day.to_string(),
                tokens: acc.tokens,
                sessions: acc.sessions.len() as u64,
                turns: acc.turns,
                cost_usd: acc.has_priced.then_some(acc.cost_usd),
                by_model: acc.by_model,
            }
        } else {
            UsageDailyPoint {
                date: day.to_string(),
                tokens: UsageTokens::default(),
                sessions: 0,
                turns: 0,
                cost_usd: None,
                by_model: BTreeMap::new(),
            }
        };
        series.push(point);
    }
    series
}

fn build_heatmap(
    heatmap_start: LocalDate,
    heatmap_map: &HashMap<LocalDate, HeatmapAcc>,
) -> Vec<UsageHeatmapDay> {
    let mut raw: Vec<(LocalDate, u64, u64, u64, Option<f64>)> =
        Vec::with_capacity(HEATMAP_DAYS as usize);
    let mut max_tokens: u64 = 0;
    let mut peak_date: Option<LocalDate> = None;

    for offset in 0..HEATMAP_DAYS {
        let day = heatmap_start.shift_days(offset);
        let (total_tokens, sessions, turns, cost_usd) = match heatmap_map.get(&day) {
            Some(acc) => (
                acc.total_tokens,
                acc.sessions.len() as u64,
                acc.turns,
                acc.has_priced.then_some(acc.cost_usd),
            ),
            None => (0, 0, 0, None),
        };
        if total_tokens > 0 && total_tokens >= max_tokens {
            max_tokens = total_tokens;
            peak_date = Some(day);
        }
        raw.push((day, total_tokens, sessions, turns, cost_usd));
    }

    raw.into_iter()
        .map(
            |(day, total_tokens, sessions, turns, cost_usd)| UsageHeatmapDay {
                date: day.to_string(),
                total_tokens,
                sessions,
                turns,
                cost_usd,
                level: heatmap_level(total_tokens, max_tokens),
                is_peak: total_tokens > 0 && peak_date == Some(day),
            },
        )
        .collect()
}

fn heatmap_level(total_tokens: u64, max_tokens: u64) -> u8 {
    if total_tokens == 0 || max_tokens == 0 {
        return 0;
    }
    let ratio = total_tokens as f64 / max_tokens as f64;
    if ratio <= 0.25 {
        1
    } else if ratio <= 0.50 {
        2
    } else if ratio <= 0.75 {
        3
    } else {
        4
    }
}

fn build_model_breakdown(
    model_map: HashMap<String, ModelAcc>,
    grand_total: u64,
) -> Vec<UsageModelBreakdown> {
    let mut rows: Vec<UsageModelBreakdown> = model_map
        .into_iter()
        .map(|(model, acc)| UsageModelBreakdown {
            model,
            tokens: acc.tokens,
            sessions: acc.sessions.len() as u64,
            turns: acc.turns,
            cache_reuse_rate: acc.tokens.cache_reuse_rate(),
            overview_cache_ratio: acc.tokens.overview_cache_ratio(),
            cost_usd: acc.has_priced.then_some(acc.cost_usd),
            unpriced: acc.has_unpriced,
            share: if grand_total > 0 {
                acc.tokens.total as f64 / grand_total as f64
            } else {
                0.0
            },
        })
        .collect();
    rows.sort_by(|a, b| {
        b.tokens
            .total
            .cmp(&a.tokens.total)
            .then_with(|| a.model.cmp(&b.model))
    });
    rows
}

fn build_project_breakdown(
    project_map: HashMap<String, ProjectAcc>,
    grand_total: u64,
) -> Vec<UsageProjectBreakdown> {
    let mut rows: Vec<UsageProjectBreakdown> = project_map
        .into_values()
        .map(|acc| UsageProjectBreakdown {
            id: acc.id,
            name: acc.name,
            kind: acc.kind,
            avatar: acc.avatar,
            tokens: acc.tokens,
            sessions: acc.sessions.len() as u64,
            turns: acc.turns,
            cache_reuse_rate: acc.tokens.cache_reuse_rate(),
            overview_cache_ratio: acc.tokens.overview_cache_ratio(),
            cost_usd: acc.has_priced.then_some(acc.cost_usd),
            has_unpriced: acc.has_unpriced,
            share: if grand_total > 0 {
                acc.tokens.total as f64 / grand_total as f64
            } else {
                0.0
            },
        })
        .collect();
    rows.sort_by(|a, b| {
        b.tokens
            .total
            .cmp(&a.tokens.total)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

fn build_recent_sessions(mut candidates: Vec<SessionRangeAcc<'_>>) -> Vec<UsageRecentSession> {
    candidates.sort_by(|a, b| {
        b.latest_timestamp_ms
            .cmp(&a.latest_timestamp_ms)
            .then_with(|| a.session.id.cmp(&b.session.id))
    });
    candidates.truncate(RECENT_SESSION_LIMIT);

    candidates
        .into_iter()
        .map(|acc| {
            let model = dominant_model(&acc.model_stats);
            let title = resolve_session_title(acc.session);
            UsageRecentSession {
                id: acc.session.id.clone(),
                session_id: acc.session.session_id.clone(),
                session_path: acc
                    .session
                    .session_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                title,
                timestamp: acc.latest_timestamp_ms,
                project_name: acc.session.project_name.clone(),
                project_kind: acc.session.project_kind,
                bot_avatar: acc.session.bot_avatar.clone(),
                source: acc.session.source,
                external_cli: acc.session.external_cli,
                model,
                turns: acc.turns,
                tokens: acc.tokens,
                cache_reuse_rate: acc.tokens.cache_reuse_rate(),
                cost_usd: acc.has_priced.then_some(acc.cost_usd),
                unpriced: acc.has_unpriced,
            }
        })
        .collect()
}

fn dominant_model(model_stats: &HashMap<String, ModelStat>) -> String {
    model_stats
        .iter()
        .max_by(|(m_a, stat_a), (m_b, stat_b)| {
            stat_a
                .total_tokens
                .cmp(&stat_b.total_tokens)
                .then_with(|| stat_a.latest_timestamp_ms.cmp(&stat_b.latest_timestamp_ms))
                .then_with(|| m_b.cmp(m_a))
        })
        .map_or_else(|| "unknown".to_owned(), |(model, _)| model.clone())
}

fn resolve_session_title(session: &ScannedSession) -> String {
    if let Some(path) = session.session_path.as_deref()
        && let Ok(meta) = tiechui_session::meta(path)
        && let Some(title) = meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return title.to_owned();
    }
    if let Some(first) = session
        .first_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return first.to_owned();
    }
    session
        .session_id
        .clone()
        .unwrap_or_else(|| session.id.clone())
}
