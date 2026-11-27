import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import type { BackgroundNotification, JsonValue, TokenUsage } from "../../schema/app-server.ts";

interface UserTextContent {
  kind: "text";
  text: string;
}

interface UserImageContent {
  kind: "image";
  mime_type: string;
  data: string;
}

type InputContent = UserTextContent | UserImageContent;

type TraceItem =
  | { kind: "user_message"; id: string; content: InputContent[] }
  | { kind: "assistant_message"; id: string; text: string }
  | { kind: "thinking"; id: string; text: string }
  | { kind: "tool_call"; id: string; name: string; arguments: JsonValue }
  | { kind: "tool_result"; id: string; call_id: string; output: JsonValue; is_error: boolean }
  | { kind: "compaction"; id: string; summary: string; tokens_before: number; degraded?: boolean }
  | ({ kind: "runtime.notification" } & BackgroundNotification)
  | { kind: string; id?: string; [key: string]: unknown };

interface TraceTurn {
  id: string;
  status: "in_progress" | "completed" | "interrupted" | "failed";
  items: TraceItem[];
  started_at: number;
  ended_at?: number | null;
  error?: string | null;
}

type TraceEventKind =
  | { kind: "thread_started"; thread: { id: string; epoch: number; turns: TraceTurn[] }; replay?: boolean }
  | { kind: "turn_started"; turn: TraceTurn }
  | { kind: "turn_completed"; turn: TraceTurn }
  | { kind: "item_started"; turn_id: string; item: TraceItem }
  | { kind: "item_delta"; turn_id: string; item_id: string; delta: string }
  | { kind: "item_completed"; turn_id: string; item: TraceItem }
  | {
      kind: "token_usage_updated";
      turn_id: string;
      last: TokenUsage;
      total: TokenUsage;
      turn_total?: TokenUsage;
    }
  | { kind: "session_updated"; total: TokenUsage; context: TokenUsage | null }
  | { kind: "extension"; name: string; data: JsonValue }
  | { kind: "retry_available"; available: boolean }
  | { kind: "approval_requested"; approval_id: string; request: JsonValue }
  | { kind: "approval_resolved"; approval_id: string }
  | { kind: "compaction_started"; reason: string }
  | { kind: "compaction_ended"; reason: string; aborted: boolean; error: string | null }
  | { kind: string; [key: string]: unknown };

interface TraceEnvelope {
  thread_id: string;
  epoch: number;
  event: TraceEventKind;
}

interface TraceSnapshot {
  thread_id: string;
  path: string;
  cwd: string;
  seq: number;
  events: TraceEnvelope[];
}

interface ExpectedTurnUsage {
  turn_index: number;
  usage: TokenUsage;
}

interface ExpectedPostBranchParity {
  turn_count: number;
  turn_statuses: TraceTurn["status"][];
  steered_user_messages: string[];
  post_branch_user_message: string;
  post_branch_assistant_text: string;
  permission_mode: string;
  retry_available: boolean;
  total_usage: TokenUsage;
  per_turn_usage_deltas: ExpectedTurnUsage[];
}

interface ParityFixture {
  schema_version: number;
  live_epoch0_events: TraceEnvelope[];
  live_events: TraceEnvelope[];
  snapshot_epoch0: TraceSnapshot;
  snapshot_epoch1: TraceSnapshot;
  reopened: TraceSnapshot;
  expected: {
    turn_count: number;
    turn_statuses: TraceTurn["status"][];
    steered_turn_index: number;
    steered_user_messages: string[];
    retried_failed_turn_index: number;
    retried_completed_turn_index: number;
    compaction_turn_index: number;
    auto_continuation_turn_index: number;
    failed_before_shell_turn_index: number;
    shell_turn_index: number;
    permission_mode: string;
    retry_available: boolean;
    total_usage: TokenUsage;
    per_turn_usage_deltas: ExpectedTurnUsage[];
  };
  post_branch_live_events: TraceEnvelope[];
  post_branch_snapshot: TraceSnapshot;
  post_branch_reopened: TraceSnapshot;
  expected_post_branch: ExpectedPostBranchParity;
}

interface FoldedState {
  epoch: number;
  epochsSeen: number[];
  turns: TraceTurn[];
  before: Record<string, TokenUsage>;
  usage: Record<string, TokenUsage>;
  total: TokenUsage;
  usageTotal: TokenUsage | null;
  permissionMode: string | null;
  retryAvailable: boolean;
  approvalOpen: boolean;
  sawApprovalRequested: boolean;
  sawApprovalResolved: boolean;
  sawCompactionStarted: boolean;
  sawCompactionEnded: boolean;
}

const ZERO_USAGE: TokenUsage = { input: 0, output: 0, cache_read: 0, cache_write: 0 };

function usageSum(usage: TokenUsage): number {
  return usage.input + usage.output + usage.cache_read + usage.cache_write;
}

function usageDiff(after: TokenUsage, before: TokenUsage): TokenUsage {
  return {
    input: Math.max(0, after.input - before.input),
    output: Math.max(0, after.output - before.output),
    cache_read: Math.max(0, after.cache_read - before.cache_read),
    cache_write: Math.max(0, after.cache_write - before.cache_write),
  };
}

function assertTokenUsageShape(usage: TokenUsage): void {
  for (const field of ["input", "output", "cache_read", "cache_write"] as const) {
    assert.equal(typeof usage[field], "number");
    assert.ok(Number.isInteger(usage[field]) && usage[field] >= 0);
  }
}

function applyTokenUsage(
  state: FoldedState,
  turnId: string,
  last: TokenUsage,
  total: TokenUsage,
  turnTotal?: TokenUsage,
): void {
  assertTokenUsageShape(last);
  assertTokenUsageShape(total);
  assert.ok(turnTotal, `missing turn_total on token_usage_updated for ${turnId}`);
  assertTokenUsageShape(turnTotal);
  state.before[turnId] = ZERO_USAGE;
  state.usage[turnId] = turnTotal;
  if (usageSum(total) >= usageSum(state.total)) {
    state.total = total;
  }
  state.usageTotal = total;
}

function applyTurnEvent(state: FoldedState, event: TraceEventKind): boolean {
  switch (event.kind) {
    case "thread_started": {
      const e = event as Extract<TraceEventKind, { kind: "thread_started" }>;
      state.turns = e.thread.turns.map((turn) => ({ ...turn, items: [...turn.items] }));
      state.before = {};
      state.usage = {};
      state.total = ZERO_USAGE;
      state.usageTotal = null;
      state.approvalOpen = false;
      return true;
    }
    case "turn_started": {
      const e = event as Extract<TraceEventKind, { kind: "turn_started" }>;
      const prior = usageSum(state.total) > 0 ? state.total : state.usageTotal;
      state.turns = [...state.turns.filter((t) => t.id !== e.turn.id), e.turn];
      if (prior && !(e.turn.id in state.before)) {
        state.before[e.turn.id] = prior;
      }
      return true;
    }
    case "turn_completed": {
      const e = event as Extract<TraceEventKind, { kind: "turn_completed" }>;
      state.turns = state.turns.map((t) => (t.id === e.turn.id ? e.turn : t));
      return true;
    }
    case "token_usage_updated": {
      const e = event as Extract<TraceEventKind, { kind: "token_usage_updated" }>;
      applyTokenUsage(state, e.turn_id, e.last, e.total, e.turn_total);
      return true;
    }
    default:
      return false;
  }
}

function applyLifecycleEvent(state: FoldedState, kind: string): void {
  if (kind === "approval_requested") {
    state.approvalOpen = true;
    state.sawApprovalRequested = true;
  } else if (kind === "approval_resolved") {
    state.approvalOpen = false;
    state.sawApprovalResolved = true;
  } else if (kind === "compaction_started") {
    state.sawCompactionStarted = true;
  } else if (kind === "compaction_ended") {
    state.sawCompactionEnded = true;
  }
}

function applyMetaEvent(state: FoldedState, event: TraceEventKind): void {
  if (event.kind === "session_updated") {
    const e = event as Extract<TraceEventKind, { kind: "session_updated" }>;
    assertTokenUsageShape(e.total);
    if (e.context) assertTokenUsageShape(e.context);
    state.total = e.total;
  } else if (event.kind === "extension") {
    const e = event as Extract<TraceEventKind, { kind: "extension" }>;
    if (e.name === "tiechui.permissions.mode" && typeof e.data === "string") {
      state.permissionMode = e.data;
    }
  } else if (event.kind === "retry_available") {
    const e = event as Extract<TraceEventKind, { kind: "retry_available" }>;
    state.retryAvailable = e.available;
  } else {
    applyLifecycleEvent(state, event.kind);
  }
}

function foldEvents(events: TraceEnvelope[]): FoldedState {
  const state: FoldedState = {
    epoch: 0,
    epochsSeen: [],
    turns: [],
    before: {},
    usage: {},
    total: ZERO_USAGE,
    usageTotal: null,
    permissionMode: null,
    retryAvailable: false,
    approvalOpen: false,
    sawApprovalRequested: false,
    sawApprovalResolved: false,
    sawCompactionStarted: false,
    sawCompactionEnded: false,
  };
  for (const envelope of events) {
    assert.equal(typeof envelope.thread_id, "string");
    assert.equal(typeof envelope.epoch, "number");
    assert.equal(typeof envelope.event.kind, "string");
    state.epoch = envelope.epoch;
    if (state.epochsSeen.at(-1) !== envelope.epoch) {
      state.epochsSeen.push(envelope.epoch);
    }
    if (!applyTurnEvent(state, envelope.event)) {
      applyMetaEvent(state, envelope.event);
    }
  }
  return state;
}

function userTexts(turn: TraceTurn): string[] {
  return turn.items
    .filter((item): item is Extract<TraceItem, { kind: "user_message" }> => item.kind === "user_message")
    .map((item) =>
      item.content
        .filter((part): part is UserTextContent => part.kind === "text")
        .map((part) => part.text)
        .join("\n"),
    );
}

function perTurnDeltas(state: FoldedState): ExpectedTurnUsage[] {
  const deltas: ExpectedTurnUsage[] = [];
  for (let i = 0; i < state.turns.length; i++) {
    const turn = state.turns[i];
    const after = state.usage[turn.id];
    if (!after) continue;
    const usage = usageDiff(after, state.before[turn.id] ?? ZERO_USAGE);
    if (usageSum(usage) > 0) {
      deltas.push({ turn_index: i, usage });
    }
  }
  return deltas;
}

function assertFoldedMatches(label: string, state: FoldedState, expected: ParityFixture["expected"]): void {
  assert.equal(state.turns.length, expected.turn_count, label);
  assert.deepEqual(
    state.turns.map((turn) => turn.status),
    expected.turn_statuses,
    label,
  );
  assert.deepEqual(userTexts(state.turns[expected.steered_turn_index]), expected.steered_user_messages, label);
  assert.match(state.turns[expected.retried_failed_turn_index].error ?? "", /upstream temporary 500/, label);
  assert.ok(
    state.turns[expected.retried_completed_turn_index].items.some(
      (item) => item.kind === "assistant_message" && item.text === "hello.txt now contains after.",
    ),
    label,
  );
  assert.ok(
    state.turns[expected.compaction_turn_index].items.some(
      (item) =>
        item.kind === "compaction" &&
        String(item.summary).includes("Compacted summary: hello.txt updated to after."),
    ),
    label,
  );
  const notice = state.turns[expected.auto_continuation_turn_index].items.find(
    (item): item is { kind: "runtime.notification" } & BackgroundNotification =>
      item.kind === "runtime.notification",
  );
  assert.ok(notice, `${label}: missing runtime.notification`);
  assert.equal(notice.notifications[0]?.source, "shell", label);
  assert.equal(notice.notifications[0]?.outcome, "completed", label);
  assert.match(
    state.turns[expected.failed_before_shell_turn_index].error ?? "",
    /upstream failure before shell/,
    label,
  );
  assert.equal(state.permissionMode, expected.permission_mode, label);
  assert.equal(state.retryAvailable, expected.retry_available, label);
  assert.equal(state.approvalOpen, false, label);
  assert.deepEqual(state.total, expected.total_usage, label);
  assert.deepEqual(perTurnDeltas(state), expected.per_turn_usage_deltas, label);
}

function assertPostBranchMatches(
  label: string,
  state: FoldedState,
  expected: ExpectedPostBranchParity,
): void {
  assert.equal(state.turns.length, expected.turn_count, label);
  assert.deepEqual(
    state.turns.map((turn) => turn.status),
    expected.turn_statuses,
    label,
  );
  assert.deepEqual(userTexts(state.turns[0]), expected.steered_user_messages, label);
  assert.deepEqual(userTexts(state.turns[1]), [expected.post_branch_user_message], label);
  assert.ok(
    state.turns[1].items.some(
      (item) => item.kind === "assistant_message" && item.text === expected.post_branch_assistant_text,
    ),
    label,
  );
  assert.equal(state.permissionMode, expected.permission_mode, label);
  assert.equal(state.retryAvailable, expected.retry_available, label);
  assert.equal(state.approvalOpen, false, label);
  assert.deepEqual(state.total, expected.total_usage, label);
  assert.deepEqual(perTurnDeltas(state), expected.per_turn_usage_deltas, label);
}

test("shared real app-server trace folds identically across live, snapshots, epoch reload, disk reopen, and post-branch snapshot", async () => {
  const url = new URL("../../crates/tiechui-cli/tests/fixtures/app-server-parity-trace.json", import.meta.url);
  const fixture = JSON.parse(await readFile(url, "utf8")) as ParityFixture;
  assert.equal(fixture.schema_version, 1);

  const liveEpoch0 = foldEvents(fixture.live_epoch0_events);
  const liveAll = foldEvents(fixture.live_events);
  const snapEpoch0 = foldEvents(fixture.snapshot_epoch0.events);
  const snapEpoch1 = foldEvents(fixture.snapshot_epoch1.events);
  const reopened = foldEvents(fixture.reopened.events);

  for (const [label, folded] of [
    ["live_epoch0", liveEpoch0],
    ["live_all", liveAll],
    ["snapshot_epoch0", snapEpoch0],
    ["snapshot_epoch1", snapEpoch1],
    ["reopened", reopened],
  ] as const) {
    assertFoldedMatches(label, folded, fixture.expected);
  }

  assert.equal(liveEpoch0.sawApprovalRequested, true);
  assert.equal(liveEpoch0.sawApprovalResolved, true);
  assert.equal(liveEpoch0.sawCompactionStarted, true);
  assert.equal(liveEpoch0.sawCompactionEnded, true);
  assert.equal(snapEpoch0.epoch, 0);
  assert.equal(snapEpoch1.epoch, 1);
  assert.deepEqual(liveAll.epochsSeen, [0, 1]);

  const pbLive = foldEvents(fixture.post_branch_live_events);
  const pbSnap = foldEvents(fixture.post_branch_snapshot.events);
  const pbReopened = foldEvents(fixture.post_branch_reopened.events);
  for (const [label, folded] of [
    ["post_branch_live", pbLive],
    ["post_branch_snapshot", pbSnap],
    ["post_branch_reopened", pbReopened],
  ] as const) {
    assertPostBranchMatches(label, folded, fixture.expected_post_branch);
  }
  assert.equal(pbSnap.epoch, 1);
  assert.equal(pbReopened.epoch, 0);
  assert.deepEqual(pbLive.epochsSeen, [0, 1]);
});
