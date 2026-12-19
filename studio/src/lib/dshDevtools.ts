import type {
  Identity,
  MailGateHold,
  RunToolEvent,
  Thread,
  ThreadEventItem,
  ThreadPostItem,
  ThreadRunFrame,
  ThreadRunItem,
} from '../types/models';
import { computeDshContextSnapshot } from './dshContextTelemetry';
import { resolveRunUsage } from './harnessTelemetry';
import {
  formatVisibleAddress,
  formatVisibleName,
  prettifyPlainTextMentions,
} from './identityPrettifier';
import { formatLocalTime } from './localTime';
import { buildRedditCommentTree, type RedditCommentNode } from './redditTree';

export type InspectorPresentation = 'session-log' | 'chat-node';

export interface DevtoolsChatTarget {
  postSeq?: number;
  runId?: string;
  holdId?: string;
  eventId?: string;
}

export interface InspectorObjectRef {
  label: string;
  kind: 'node' | 'turn' | 'step' | 'run' | 'hold' | 'attachment';
  identity: string;
  targetRowKey?: string;
  chatTarget?: DevtoolsChatTarget;
  data: unknown;
}

export interface InspectorRowRecord {
  key: string;
  indexLabel: string;
  type: string;
  location: string;
  time: string;
  summary: string;
  collapsedSummary?: string;
  depth: number;
  parentKey: string | null;
  defaultCollapsed: boolean;
  hasChildren: boolean;
  chatTarget?: DevtoolsChatTarget;
  references: InspectorObjectRef[];
  value: Record<string, unknown>;
}

export interface VisibleInspectorRow {
  row: InspectorRowRecord;
  isContextOnly: boolean;
}

export interface FilteredInspectorResult {
  visibleRows: VisibleInspectorRow[];
  matchCount: number;
  matchedKeys: Set<string>;
  contextKeys: Set<string>;
}

function compactPreview(raw: string, maxLen = 96): string {
  const cleaned = prettifyPlainTextMentions(raw, { mode: 'name-only' })
    .replace(/\s+/g, ' ')
    .trim();
  if (!cleaned) return '—';
  if (cleaned.length <= maxLen) return cleaned;
  return `${cleaned.slice(0, maxLen - 1)}…`;
}

function formatRowTime(raw: string): string {
  return formatLocalTime(raw);
}

function runEventInspectorType(kind: RunToolEvent['kind']): string {
  switch (kind) {
    case 'thought':
      return 'block/thought';
    case 'response':
      return 'block/response';
    case 'tool':
      return 'tool/call';
    case 'blob':
      return 'blob/io';
    case 'mail':
      return 'mail/dispatch';
  }
}

function statusToken(status: string): string {
  switch (status) {
    case 'completed':
      return 'ok';
    case 'running':
      return 'running';
    case 'failed':
      return 'error';
    case 'cancelled':
      return 'aborted';
    default:
      return status;
  }
}

export interface ParsedHarnessFrame {
  type: string;
  summary: string;
  parsed: unknown;
}

function safeTimestampDeltaMs(
  laterIso?: string,
  earlierIso?: string,
): number | null {
  if (!laterIso || !earlierIso) return null;
  const later = Date.parse(laterIso);
  const earlier = Date.parse(earlierIso);
  if (!Number.isFinite(later) || !Number.isFinite(earlier)) return null;
  return Math.max(0, Math.round(later - earlier));
}

export function parseHarnessFrame(frame: ThreadRunFrame): ParsedHarnessFrame {
  const trimmed = frame.rawJson.trim();
  if (!trimmed) {
    return { type: 'harness/frame', summary: '(empty frame)', parsed: null };
  }
  let obj: Record<string, unknown> | null = null;
  if (trimmed.startsWith('{')) {
    try {
      const parsed = JSON.parse(trimmed);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        obj = parsed as Record<string, unknown>;
      }
    } catch {
      obj = null;
    }
  }
  if (!obj) {
    return {
      type: 'harness/text',
      summary: compactPreview(trimmed),
      parsed: frame.rawJson,
    };
  }

  const evName =
    typeof obj.event === 'string' ? obj.event.trim().toLowerCase() : '';
  if (evName === 'init') {
    const initObj =
      obj.init && typeof obj.init === 'object'
        ? (obj.init as Record<string, unknown>)
        : null;
    const convId =
      (typeof obj.conversation_id === 'string' && obj.conversation_id) ||
      (initObj && typeof initObj.conversation_id === 'string'
        ? initObj.conversation_id
        : '');
    const cwd =
      initObj && typeof initObj.cwd === 'string' ? initObj.cwd : '';
    return {
      type: 'harness/init',
      summary: compactPreview(
        `session ${convId ? convId.slice(0, 8) : 'started'}${cwd ? ` · cwd ${cwd}` : ''}`,
      ),
      parsed: obj,
    };
  }

  if (evName === 'step_update') {
    const su =
      obj.step_update && typeof obj.step_update === 'object'
        ? (obj.step_update as Record<string, unknown>)
        : {};
    const stepType =
      typeof su.step_type === 'string' ? su.step_type : 'step';
    const state = typeof su.state === 'string' ? su.state : '';
    const stepIndex =
      typeof su.step_index === 'number' ? `#${su.step_index}` : '';
    const durSec =
      typeof su.duration_seconds === 'number'
        ? ` · ${su.duration_seconds.toFixed(2)}s`
        : '';

    if (stepType === 'tool') {
      const toolName =
        (typeof su.tool_name === 'string' && su.tool_name) ||
        (su.tool_info &&
        typeof su.tool_info === 'object' &&
        typeof (su.tool_info as Record<string, unknown>).name === 'string'
          ? String((su.tool_info as Record<string, unknown>).name)
          : 'tool');
      return {
        type: 'harness/tool',
        summary: compactPreview(
          `${toolName} [${state || 'active'}] ${stepIndex}${durSec}`,
        ),
        parsed: obj,
      };
    }

    if (
      stepType === 'thought' ||
      stepType === 'thinking' ||
      stepType === 'reasoning'
    ) {
      const text =
        (typeof su.thought === 'string' && su.thought) ||
        (typeof su.response === 'string' && su.response) ||
        (typeof su.text === 'string' && su.text) ||
        (typeof su.thought_delta === 'string' && su.thought_delta) ||
        (typeof su.text_delta === 'string' && su.text_delta) ||
        (typeof su.delta === 'string' && su.delta) ||
        '';
      return {
        type: 'harness/thought',
        summary: compactPreview(
          `[${state || 'step'}] ${stepIndex}${durSec}${text ? ` · ${text}` : ''}`,
        ),
        parsed: obj,
      };
    }

    if (stepType === 'agent_response' || stepType === 'assistant_message') {
      const resp =
        (typeof su.response === 'string' && su.response) ||
        (typeof su.text === 'string' && su.text) ||
        (typeof su.text_delta === 'string' && su.text_delta) ||
        (typeof su.delta === 'string' && su.delta) ||
        '';
      const usageObj =
        su.usage && typeof su.usage === 'object'
          ? (su.usage as Record<string, unknown>)
          : null;
      const outTok =
        usageObj && typeof usageObj.output_tokens === 'number'
          ? ` (${usageObj.output_tokens} out)`
          : '';
      return {
        type: 'harness/response',
        summary: compactPreview(
          `[${state || 'step'}] ${stepIndex}${outTok}${durSec}${resp ? ` · ${resp}` : ''}`,
        ),
        parsed: obj,
      };
    }

    if (stepType === 'user_input') {
      return {
        type: 'harness/input',
        summary: compactPreview(
          `user_input [${state || 'done'}] ${stepIndex}${durSec}`,
        ),
        parsed: obj,
      };
    }

    if (stepType === 'system_message') {
      return {
        type: 'harness/system',
        summary: compactPreview(
          `system_message [${state || 'done'}] ${stepIndex}${durSec}`,
        ),
        parsed: obj,
      };
    }

    return {
      type: `harness/${stepType}`,
      summary: compactPreview(
        `${stepType} [${state || 'step'}] ${stepIndex}${durSec}`,
      ),
      parsed: obj,
    };
  }

  if (evName === 'result') {
    const resObj =
      obj.result && typeof obj.result === 'object'
        ? (obj.result as Record<string, unknown>)
        : {};
    const status = typeof resObj.status === 'string' ? resObj.status : 'done';
    const preview =
      typeof resObj.response === 'string'
        ? resObj.response
        : typeof resObj.error === 'string'
          ? resObj.error
          : '';
    return {
      type: 'harness/result',
      summary: compactPreview(`[${status}]${preview ? ` · ${preview}` : ''}`),
      parsed: obj,
    };
  }

  const methodOrType =
    (typeof obj.method === 'string' && obj.method) ||
    (typeof obj.type === 'string' && obj.type) ||
    evName;
  if (methodOrType) {
    const lower = methodOrType.toLowerCase();
    const params =
      obj.params && typeof obj.params === 'object'
        ? (obj.params as Record<string, unknown>)
        : obj;
    if (lower === 'turn/started' || lower === 'thread/started') {
      return {
        type: 'harness/init',
        summary: compactPreview(`${methodOrType}`),
        parsed: obj,
      };
    }
    if (lower === 'turn/completed') {
      return {
        type: 'harness/result',
        summary: compactPreview(`${methodOrType}`),
        parsed: obj,
      };
    }
    if (lower.endsWith('/delta') || lower.includes('delta')) {
      const deltaText =
        typeof params.delta === 'string'
          ? params.delta
          : typeof obj.delta === 'string'
            ? obj.delta
            : '';
      return {
        type: 'harness/delta',
        summary: compactPreview(
          `${methodOrType}${deltaText ? ` · ${deltaText}` : ''}`,
        ),
        parsed: obj,
      };
    }
    if (lower.startsWith('item/')) {
      const item =
        params.item && typeof params.item === 'object'
          ? (params.item as Record<string, unknown>)
          : null;
      const itemType =
        item && typeof item.type === 'string' ? item.type : '';
      const mapped =
        itemType.includes('command') ||
        itemType.includes('tool') ||
        itemType.includes('mcp')
          ? 'harness/tool'
          : itemType.includes('reason')
            ? 'harness/thought'
            : itemType.includes('agent') || itemType.includes('message')
              ? 'harness/response'
              : `harness/${itemType || 'item'}`;
      return {
        type: mapped,
        summary: compactPreview(
          `${methodOrType}${itemType ? ` (${itemType})` : ''}`,
        ),
        parsed: obj,
      };
    }
    return {
      type: `harness/${methodOrType}`,
      summary: compactPreview(`${methodOrType}`),
      parsed: obj,
    };
  }

  return {
    type: 'harness/frame',
    summary: compactPreview(trimmed),
    parsed: obj,
  };
}

/**
 * Builds the virtualized Raw Session Log row hierarchy modeled after
 * `@deepseek-ai/dsh-experimental-session-inspector`, omitting `id`, `type`,
 * `location`, and `time` from `summary` so adjacent columns avoid duplication.
 */
export function buildSessionLogRows(
  thread: Thread,
  mailHolds: MailGateHold[],
): InspectorRowRecord[] {
  const rows: InspectorRowRecord[] = [];
  let seqIndex = 1;
  const nextIndex = () => `#${seqIndex++}`;

  const postsBySeq = new Map<number, ThreadPostItem>();
  const runsById = new Map<string, ThreadRunItem>();
  const runsByTriggerSeq = new Map<number, ThreadRunItem[]>();
  const holdsByRunId = new Map<string, MailGateHold[]>();
  const holdsByTriggerSeq = new Map<number, MailGateHold[]>();
  const eventsById = new Map<string, ThreadEventItem>();
  const accountedRunIds = new Set<string>();
  const accountedHoldIds = new Set<string>();
  const accountedPostSeqs = new Set<number>();

  for (const item of thread.items) {
    if (item.type === 'post') {
      postsBySeq.set(item.seq, item);
    } else if (item.type === 'run') {
      runsById.set(item.runId, item);
      const bucket = runsByTriggerSeq.get(item.triggeredBySeq) ?? [];
      bucket.push(item);
      runsByTriggerSeq.set(item.triggeredBySeq, bucket);
    } else if (item.type === 'event') {
      eventsById.set(item.id, item);
    }
  }

  for (const hold of mailHolds) {
    if (hold.threadId !== thread.id) continue;
    if (hold.runId) {
      const list = holdsByRunId.get(hold.runId) ?? [];
      list.push(hold);
      holdsByRunId.set(hold.runId, list);
    }
    const seqList = holdsByTriggerSeq.get(hold.triggeredBySeq) ?? [];
    seqList.push(hold);
    holdsByTriggerSeq.set(hold.triggeredBySeq, seqList);
  }

  const pushRow = (draft: Omit<InspectorRowRecord, 'hasChildren'>) => {
    rows.push({ ...draft, hasChildren: false });
  };

  let turnCounter = 0;

  for (const item of thread.items) {
    if (item.type === 'event') {
      pushRow({
        key: `log:event:${item.id}`,
        indexLabel: nextIndex(),
        type: 'thread/event',
        location: '-',
        time: formatRowTime(item.createdAt),
        summary: compactPreview(`${formatVisibleAddress(item.actor)} · ${item.action}${item.detail ? ` — ${item.detail}` : ''}`),
        depth: 0,
        parentKey: null,
        defaultCollapsed: false,
        chatTarget: { eventId: item.id },
        references: [],
        value: {
          id: item.id,
          actor: item.actor,
          action: item.action,
          detail: item.detail ?? null,
          createdAt: item.createdAt,
        },
      });
      continue;
    }

    if (item.type === 'run') {
      // Runs belonging to a known triggering post are emitted inside that post's Turn block;
      // orphan runs still render cleanly below if their trigger post wasn't found.
      if (!postsBySeq.has(item.triggeredBySeq) && !accountedRunIds.has(item.runId)) {
        accountedRunIds.add(item.runId);
        turnCounter += 1;
        const turnLoc = `T${turnCounter}`;
        const runKey = `log:orphan-run:${item.runId}`;
        pushRow({
          key: runKey,
          indexLabel: nextIndex(),
          type: 'step/orphan',
          location: `${turnLoc}/S1`,
          time: formatRowTime(item.startedAt),
          summary: compactPreview(
            `${formatVisibleAddress(item.agent)} · ${statusToken(item.status)}${item.deliveryStage ? ` · stage:${item.deliveryStage}` : ''} · ${item.duration}${(item.lastFrameSeq ?? item.rawFrames?.length) ? ` · ${item.lastFrameSeq ?? item.rawFrames?.length} frames` : ''}`,
          ),
          depth: 0,
          parentKey: null,
          defaultCollapsed: item.status !== 'running',
          chatTarget: { runId: item.runId, postSeq: item.producedPostSeq },
          references: [],
          value: { ...item },
        });
      }
      continue;
    }

    // item.type === 'post'
    const post = item;
    if (accountedPostSeqs.has(post.seq)) {
      continue;
    }
    const postRuns = (runsByTriggerSeq.get(post.seq) ?? []).filter(
      (r) => !accountedRunIds.has(r.runId),
    );
    const postHolds = (holdsByTriggerSeq.get(post.seq) ?? []).filter(
      (h) => !accountedHoldIds.has(h.id) && !(h.runId && postRuns.some((r) => r.runId === h.runId)),
    );

    if (postRuns.length === 0 && postHolds.length === 0) {
      accountedPostSeqs.add(post.seq);
      pushRow({
        key: `log:post:${post.seq}`,
        indexLabel: nextIndex(),
        type: post.inReplyTo !== null ? 'chat/reply' : 'chat/post',
        location: `P${post.seq}`,
        time: formatRowTime(post.createdAt),
        summary: compactPreview(`${formatVisibleAddress(post.author)} · ${post.body}`),
        depth: 0,
        parentKey: null,
        defaultCollapsed: false,
        chatTarget: { postSeq: post.seq },
        references:
          post.inReplyTo !== null
            ? [
                {
                  label: `#${post.inReplyTo}`,
                  kind: 'node',
                  identity: `#${post.inReplyTo}`,
                  targetRowKey: `log:post:${post.inReplyTo}`,
                  chatTarget: { postSeq: post.inReplyTo },
                  data: postsBySeq.get(post.inReplyTo) ?? { seq: post.inReplyTo },
                },
              ]
            : [],
        value: {
          seq: post.seq,
          author: post.author,
          inReplyTo: post.inReplyTo,
          mentions: post.mentions,
          attachments: post.attachments,
          body: post.body,
          createdAt: post.createdAt,
        },
      });
      continue;
    }

    // Full Turn container
    turnCounter += 1;
    const turnLoc = `T${turnCounter}`;
    const turnKey = `log:turn:${turnCounter}`;
    const hasRunningStep = postRuns.some((r) => r.status === 'running');
    const isLatestTurn = post.seq >= Math.max(...Array.from(runsByTriggerSeq.keys(), (k) => k), 0);

    accountedPostSeqs.add(post.seq);
    pushRow({
      key: turnKey,
      indexLabel: nextIndex(),
      type: 'turn/start',
      location: turnLoc,
      time: formatRowTime(post.createdAt),
      summary: compactPreview(`${formatVisibleAddress(post.author)} · ${postRuns.length} step${postRuns.length === 1 ? '' : 's'} · ${post.body}`),
      collapsedSummary: compactPreview(`#${post.seq} ${formatVisibleAddress(post.author)} (${postRuns.length} steps)`),
      depth: 0,
      parentKey: null,
      defaultCollapsed: !hasRunningStep && !isLatestTurn,
      chatTarget: { postSeq: post.seq },
      references: [],
      value: {
        turn: turnCounter,
        triggerSeq: post.seq,
        author: post.author,
        stepCount: postRuns.length,
        holdCount: postHolds.length,
        createdAt: post.createdAt,
      },
    });

    pushRow({
      key: `log:post:${post.seq}`,
      indexLabel: nextIndex(),
      type: 'user/post',
      location: turnLoc,
      time: formatRowTime(post.createdAt),
      summary: compactPreview(`${formatVisibleAddress(post.author)} · ${post.body}`),
      depth: 1,
      parentKey: turnKey,
      defaultCollapsed: false,
      chatTarget: { postSeq: post.seq },
      references: [],
      value: {
        seq: post.seq,
        author: post.author,
        inReplyTo: post.inReplyTo,
        mentions: post.mentions,
        attachments: post.attachments,
        body: post.body,
      },
    });

    postRuns.forEach((run, sIdx) => {
      accountedRunIds.add(run.runId);
      const stepNum = sIdx + 1;
      const stepLoc = `${turnLoc}/S${stepNum}`;
      const stepKey = `log:step:${run.runId}`;
      const runHolds = holdsByRunId.get(run.runId) ?? [];

      const stageBadge = run.deliveryStage ? ` · stage:${run.deliveryStage}` : '';
      const workerTag =
        run.workerId || run.harness
          ? ` · ${[run.harness, run.workerId].filter(Boolean).join('@')}`
          : '';
      const framesTotal = run.lastFrameSeq ?? run.rawFrames?.length ?? 0;
      const framesTag = framesTotal > 0 ? ` · ${framesTotal} frames` : '';

      pushRow({
        key: stepKey,
        indexLabel: nextIndex(),
        type: 'step/start',
        location: stepLoc,
        time: formatRowTime(run.startedAt),
        summary: compactPreview(
          `${formatVisibleAddress(run.agent)} · ${statusToken(run.status)}${stageBadge}${workerTag} · ${run.duration}${framesTag}`,
        ),
        collapsedSummary: compactPreview(
          `${formatVisibleAddress(run.agent)} · ${run.duration} (${framesTotal || run.events.length} events)`,
        ),
        depth: 1,
        parentKey: turnKey,
        defaultCollapsed: run.status !== 'running' && !isLatestTurn,
        chatTarget: { runId: run.runId, postSeq: run.triggeredBySeq },
        references: [],
        value: {
          runId: run.runId,
          turnId: run.turnId ?? null,
          attemptId: run.attemptId ?? null,
          agent: run.agent,
          status: run.status,
          deliveryStage: run.deliveryStage ?? null,
          turnStatus: run.turnStatus ?? null,
          attemptStatus: run.attemptStatus ?? null,
          workerId: run.workerId ?? null,
          harness: run.harness ?? null,
          sessionId: run.sessionId ?? null,
          lastCheckpointSeq: run.lastCheckpointSeq ?? null,
          lastFrameSeq: run.lastFrameSeq ?? null,
          triggeredBySeq: run.triggeredBySeq,
          startedAt: run.startedAt,
          claimedAt: run.claimedAt ?? null,
          finishedAt: run.finishedAt ?? null,
          leaseExpiresAt: run.leaseExpiresAt ?? null,
          cancelRequestedAt: run.cancelRequestedAt ?? null,
        },
      });

      const claimLatencyMs = safeTimestampDeltaMs(run.claimedAt, run.startedAt);
      const firstFrameLatencyMs = safeTimestampDeltaMs(
        run.rawFrames?.[0]?.createdAt,
        run.startedAt,
      );
      const totalDurationMs = safeTimestampDeltaMs(run.finishedAt, run.startedAt);
      const traceParts = [
        `[${run.deliveryStage ?? run.turnStatus ?? run.status}]`,
        `worker=${run.workerId ?? 'unclaimed'}`,
        claimLatencyMs !== null ? `claim=+${claimLatencyMs}ms` : null,
        firstFrameLatencyMs !== null ? `firstFrame=+${firstFrameLatencyMs}ms` : null,
        typeof run.lastCheckpointSeq === 'number' ? `chk=${run.lastCheckpointSeq}` : null,
        `frames=${run.rawFrames?.length ?? 0}/${framesTotal}`,
      ].filter(Boolean);

      pushRow({
        key: `log:trace:${run.runId}`,
        indexLabel: nextIndex(),
        type: 'trace/lifecycle',
        location: stepLoc,
        time: formatRowTime(run.claimedAt ?? run.startedAt),
        summary: compactPreview(traceParts.join(' · ')),
        depth: 2,
        parentKey: stepKey,
        defaultCollapsed: false,
        chatTarget: { runId: run.runId, postSeq: run.triggeredBySeq },
        references: [],
        value: {
          runId: run.runId,
          turnId: run.turnId ?? null,
          attemptId: run.attemptId ?? null,
          status: run.status,
          deliveryStage: run.deliveryStage ?? null,
          turnStatus: run.turnStatus ?? null,
          attemptStatus: run.attemptStatus ?? null,
          workerId: run.workerId ?? null,
          harness: run.harness ?? null,
          sessionId: run.sessionId ?? null,
          lastCheckpointSeq: run.lastCheckpointSeq ?? null,
          lastFrameSeq: run.lastFrameSeq ?? null,
          loadedFramesCount: run.rawFrames?.length ?? 0,
          startedAt: run.startedAt,
          claimedAt: run.claimedAt ?? null,
          finishedAt: run.finishedAt ?? null,
          leaseExpiresAt: run.leaseExpiresAt ?? null,
          cancelRequestedAt: run.cancelRequestedAt ?? null,
          claimLatencyMs,
          firstFrameLatencyMs,
          totalDurationMs,
        },
      });

      if (run.rawFrames && run.rawFrames.length > 0) {
        for (const frame of run.rawFrames) {
          const parsedFrame = parseHarnessFrame(frame);
          pushRow({
            key: `log:frame:${run.runId}:${frame.frameSeq}`,
            indexLabel: nextIndex(),
            type: parsedFrame.type,
            location: `${stepLoc}#F${frame.frameSeq}`,
            time: formatRowTime(frame.createdAt ?? run.startedAt),
            summary: compactPreview(`#${frame.frameSeq} ${parsedFrame.summary}`),
            depth: 2,
            parentKey: stepKey,
            defaultCollapsed: true,
            chatTarget: { runId: run.runId, postSeq: run.triggeredBySeq },
            references: [],
            value: {
              runId: run.runId,
              turnId: run.turnId ?? null,
              attemptId: run.attemptId ?? null,
              frameSeq: frame.frameSeq,
              createdAt: frame.createdAt ?? null,
              parsed: parsedFrame.parsed,
              rawJson: frame.rawJson,
            },
          });
        }
      }

      run.events.forEach((ev, eIdx) => {
        const isThought = ev.kind === 'thought';
        pushRow({
          key: `log:ev:${run.runId}:${eIdx}`,
          indexLabel: nextIndex(),
          type: runEventInspectorType(ev.kind),
          location: stepLoc,
          time: formatRowTime(ev.time),
          summary: compactPreview(`${ev.label} · ${ev.detail}`),
          collapsedSummary: isThought ? compactPreview(`blockType: reasoning · ${ev.detail}`) : undefined,
          depth: 2,
          parentKey: stepKey,
          defaultCollapsed: isThought && run.status !== 'running',
          chatTarget: { runId: run.runId },
          references: [],
          value: {
            runId: run.runId,
            agent: run.agent,
            eventIndex: eIdx,
            kind: ev.kind,
            label: ev.label,
            detail: ev.detail,
            time: ev.time,
          },
        });
      });

      for (const hold of runHolds) {
        accountedHoldIds.add(hold.id);
        pushRow({
          key: `log:hold:${hold.id}`,
          indexLabel: nextIndex(),
          type: 'gate/hold',
          location: stepLoc,
          time: formatRowTime(hold.createdAt),
          summary: compactPreview(`${formatVisibleAddress(hold.sender)} → ${formatVisibleAddress(hold.recipient)} [${hold.status}] · ${hold.payloadPreview || hold.reason}`),
          depth: 2,
          parentKey: stepKey,
          defaultCollapsed: false,
          chatTarget: { holdId: hold.id, postSeq: hold.triggeredBySeq },
          references: [],
          value: { ...hold },
        });
      }

      if (run.producedPostSeq !== undefined) {
        const produced = postsBySeq.get(run.producedPostSeq);
        if (produced) {
          accountedPostSeqs.add(produced.seq);
          pushRow({
            key: `log:post:${produced.seq}`,
            indexLabel: nextIndex(),
            type: 'assistant/post',
            location: stepLoc,
            time: formatRowTime(produced.createdAt),
            summary: compactPreview(`${formatVisibleAddress(produced.author)} · #${produced.seq} · ${produced.body}`),
            depth: 2,
            parentKey: stepKey,
            defaultCollapsed: false,
            chatTarget: { postSeq: produced.seq, runId: run.runId },
            references: [],
            value: {
              seq: produced.seq,
              author: produced.author,
              inReplyTo: produced.inReplyTo,
              attachments: produced.attachments,
              body: produced.body,
            },
          });
        }
      }

      pushRow({
        key: `log:step-end:${run.runId}`,
        indexLabel: nextIndex(),
        type: 'step/end',
        location: stepLoc,
        time: formatRowTime(run.startedAt),
        summary: compactPreview(`${statusToken(run.status)} · ${run.duration} · ${run.summary}`),
        depth: 2,
        parentKey: stepKey,
        defaultCollapsed: false,
        chatTarget: { runId: run.runId },
        references: [],
        value: {
          runId: run.runId,
          turnId: run.turnId ?? null,
          attemptId: run.attemptId ?? null,
          workerId: run.workerId ?? null,
          harness: run.harness ?? null,
          lastCheckpointSeq: run.lastCheckpointSeq ?? null,
          lastFrameSeq: run.lastFrameSeq ?? null,
          status: run.status,
          duration: run.duration,
          finishedAt: run.finishedAt ?? null,
          summary: run.summary,
          usage: run.usage ?? null,
          producedPostSeq: run.producedPostSeq ?? null,
        },
      });
    });

    for (const hold of postHolds) {
      accountedHoldIds.add(hold.id);
      pushRow({
        key: `log:hold:${hold.id}`,
        indexLabel: nextIndex(),
        type: 'gate/hold',
        location: turnLoc,
        time: formatRowTime(hold.createdAt),
        summary: compactPreview(`${formatVisibleAddress(hold.sender)} → ${formatVisibleAddress(hold.recipient)} [${hold.status}] · ${hold.payloadPreview || hold.reason}`),
        depth: 1,
        parentKey: turnKey,
        defaultCollapsed: false,
        chatTarget: { holdId: hold.id, postSeq: hold.triggeredBySeq },
        references: [],
        value: { ...hold },
      });
    }

    pushRow({
      key: `log:turn-end:${turnCounter}`,
      indexLabel: nextIndex(),
      type: 'turn/end',
      location: turnLoc,
      time: formatRowTime(post.createdAt),
      summary: compactPreview(
        `${hasRunningStep ? 'running' : 'completed'} · ${postRuns.length} step(s)`,
      ),
      depth: 1,
      parentKey: turnKey,
      defaultCollapsed: false,
      chatTarget: { postSeq: post.seq },
      references: [],
      value: {
        turn: turnCounter,
        status: hasRunningStep ? 'running' : 'completed',
        stepIds: postRuns.map((r) => r.runId),
      },
    });
  }

  // Mark branch parents
  const childParents = new Set<string>();
  for (const row of rows) {
    if (row.parentKey) childParents.add(row.parentKey);
  }
  for (const row of rows) {
    row.hasChildren = childParents.has(row.key);
  }

  // Keep reference target validation clean
  const allKeys = new Set(rows.map((r) => r.key));
  for (const row of rows) {
    row.references = row.references.filter((ref) => !ref.targetRowKey || allKeys.has(ref.targetRowKey));
  }

  void eventsById;
  void runsById;
  return rows;
}

/**
 * Builds the Chat Group / Node hierarchy matching the main thread's Reddit comment tree,
 * including clickable Object Tree references for parent posts, triggered runs, and gate holds.
 */
export function buildChatNodeRows(
  thread: Thread,
  mailHolds: MailGateHold[],
): InspectorRowRecord[] {
  const tree = buildRedditCommentTree(
    thread,
    mailHolds.filter((h) => h.threadId === thread.id),
  );
  const rows: InspectorRowRecord[] = [];
  let seqIndex = 1;
  const nextIndex = () => `#${seqIndex++}`;

  const postKey = (seq: number) => `chat:post:${seq}`;

  const pushNode = (node: RedditCommentNode, parentKey: string | null, depth: number) => {
    const { post } = node;
    const key = postKey(post.seq);
    const refs: InspectorObjectRef[] = [];

    if (post.inReplyTo !== null) {
      const parentPost = tree.postsBySeq.get(post.inReplyTo);
      refs.push({
        label: `ReplyTo #${post.inReplyTo}`,
        kind: 'node',
        identity: `#${post.inReplyTo}`,
        targetRowKey: parentPost ? postKey(parentPost.seq) : undefined,
        chatTarget: { postSeq: post.inReplyTo },
        data: parentPost ?? { seq: post.inReplyTo },
      });
    }

    for (const r of node.runs) {
      refs.push({
        label: `Run ${r.runId}`,
        kind: 'run',
        identity: r.runId,
        targetRowKey: `chat:run:${r.runId}`,
        chatTarget: { runId: r.runId, postSeq: post.seq },
        data: r,
      });
    }

    for (const h of node.holds) {
      refs.push({
        label: `Gate ${h.id}`,
        kind: 'hold',
        identity: h.id,
        targetRowKey: `chat:hold:${h.id}`,
        chatTarget: { holdId: h.id, postSeq: h.triggeredBySeq },
        data: h,
      });
    }

    for (const att of post.attachments) {
      refs.push({
        label: att.name,
        kind: 'attachment',
        identity: att.path,
        data: att,
      });
    }

    rows.push({
      key,
      indexLabel: nextIndex(),
      type: post.inReplyTo === null ? 'chat/root' : 'chat/reply',
      location: `#${post.seq}`,
      time: formatRowTime(post.createdAt),
      summary: compactPreview(`${formatVisibleAddress(post.author)} · ${post.body}`),
      collapsedSummary: compactPreview(`#${post.seq} · ${node.descendantCount} replies`),
      depth,
      parentKey,
      defaultCollapsed: false,
      hasChildren: false,
      chatTarget: { postSeq: post.seq },
      references: refs,
      value: {
        seq: post.seq,
        author: post.author,
        inReplyTo: post.inReplyTo,
        mentions: post.mentions,
        attachmentsCount: post.attachments.length,
        triggeredRuns: post.triggeredRuns,
        body: post.body,
      },
    });

    for (const run of node.runs) {
      rows.push({
        key: `chat:run:${run.runId}`,
        indexLabel: nextIndex(),
        type: 'chat/run',
        location: `#${post.seq}`,
        time: formatRowTime(run.startedAt),
        summary: compactPreview(
          `${formatVisibleAddress(run.agent)} · ${statusToken(run.status)}${run.deliveryStage ? ` · stage:${run.deliveryStage}` : ''} · ${run.duration}${(run.lastFrameSeq ?? run.rawFrames?.length) ? ` · ${run.lastFrameSeq ?? run.rawFrames?.length} frames` : ''}`,
        ),
        depth: depth + 1,
        parentKey: key,
        defaultCollapsed: false,
        hasChildren: false,
        chatTarget: { runId: run.runId, postSeq: post.seq },
        references:
          run.producedPostSeq !== undefined
            ? [
                {
                  label: `Output #${run.producedPostSeq}`,
                  kind: 'node',
                  identity: `#${run.producedPostSeq}`,
                  targetRowKey: postKey(run.producedPostSeq),
                  chatTarget: { postSeq: run.producedPostSeq },
                  data: tree.postsBySeq.get(run.producedPostSeq) ?? { seq: run.producedPostSeq },
                },
              ]
            : [],
        value: { ...run },
      });
    }

    for (const hold of node.holds) {
      rows.push({
        key: `chat:hold:${hold.id}`,
        indexLabel: nextIndex(),
        type: 'chat/hold',
        location: `#${post.seq}`,
        time: formatRowTime(hold.createdAt),
        summary: compactPreview(`${formatVisibleAddress(hold.sender)} → ${formatVisibleAddress(hold.recipient)} [${hold.status}]`),
        depth: depth + 1,
        parentKey: key,
        defaultCollapsed: false,
        hasChildren: false,
        chatTarget: { holdId: hold.id, postSeq: hold.triggeredBySeq },
        references: [],
        value: { ...hold },
      });
    }

    for (const ev of node.events) {
      rows.push({
        key: `chat:ev:${ev.id}`,
        indexLabel: nextIndex(),
        type: 'chat/event',
        location: `#${post.seq}`,
        time: formatRowTime(ev.createdAt),
        summary: compactPreview(`${formatVisibleAddress(ev.actor)} · ${ev.action}`),
        depth: depth + 1,
        parentKey: key,
        defaultCollapsed: false,
        hasChildren: false,
        chatTarget: { eventId: ev.id, postSeq: post.seq },
        references: [],
        value: { ...ev },
      });
    }

    for (const child of node.children) {
      pushNode(child, key, depth + 1);
    }
  };

  for (const ev of tree.leadingEvents) {
    rows.push({
      key: `chat:ev:${ev.id}`,
      indexLabel: nextIndex(),
      type: 'chat/event',
      location: '-',
      time: formatRowTime(ev.createdAt),
      summary: compactPreview(`${formatVisibleAddress(ev.actor)} · ${ev.action}`),
      depth: 0,
      parentKey: null,
      defaultCollapsed: false,
      hasChildren: false,
      chatTarget: { eventId: ev.id },
      references: [],
      value: { ...ev },
    });
  }

  for (const root of tree.roots) {
    pushNode(root, null, 0);
  }

  for (const hold of tree.orphanHolds) {
    rows.push({
      key: `chat:hold:${hold.id}`,
      indexLabel: nextIndex(),
      type: 'chat/hold',
      location: `#${hold.triggeredBySeq}`,
      time: formatRowTime(hold.createdAt),
      summary: compactPreview(`${formatVisibleAddress(hold.sender)} → ${formatVisibleAddress(hold.recipient)} [${hold.status}]`),
      depth: 0,
      parentKey: null,
      defaultCollapsed: false,
      hasChildren: false,
      chatTarget: { holdId: hold.id, postSeq: hold.triggeredBySeq },
      references: [],
      value: { ...hold },
    });
  }

  const parents = new Set<string>();
  for (const r of rows) {
    if (r.parentKey) parents.add(r.parentKey);
  }
  for (const r of rows) {
    r.hasChildren = parents.has(r.key);
  }

  return rows;
}

function normalizeTypePattern(query: string): string {
  return query.trim().replace(/^\*+|\*+$/g, '').toLowerCase();
}

/**
 * Case-insensitive containment filter (`*delta*` / `delta`) preserving ancestor context rows.
 */
export function filterInspectorRows(
  rows: readonly InspectorRowRecord[],
  typeQuery: string,
): FilteredInspectorResult {
  const needle = normalizeTypePattern(typeQuery);
  if (!needle) {
    return {
      visibleRows: rows.map((row) => ({ row, isContextOnly: false })),
      matchCount: rows.length,
      matchedKeys: new Set(rows.map((r) => r.key)),
      contextKeys: new Set<string>(),
    };
  }

  const byKey = new Map(rows.map((r) => [r.key, r]));
  const matchedKeys = new Set<string>();
  const contextKeys = new Set<string>();

  for (const row of rows) {
    if (row.type.toLowerCase().includes(needle)) {
      matchedKeys.add(row.key);
      let parentKey = row.parentKey;
      while (parentKey) {
        if (!matchedKeys.has(parentKey)) {
          contextKeys.add(parentKey);
        }
        parentKey = byKey.get(parentKey)?.parentKey ?? null;
      }
    }
  }

  const visibleRows: VisibleInspectorRow[] = [];
  for (const row of rows) {
    if (matchedKeys.has(row.key)) {
      visibleRows.push({ row, isContextOnly: false });
    } else if (contextKeys.has(row.key)) {
      visibleRows.push({ row, isContextOnly: true });
    }
  }

  return {
    visibleRows,
    matchCount: matchedKeys.size,
    matchedKeys,
    contextKeys,
  };
}

export function suggestInspectorTypes(
  rows: readonly InspectorRowRecord[],
  draftQuery: string,
): string[] {
  const counts = new Map<string, number>();
  for (const row of rows) {
    counts.set(row.type, (counts.get(row.type) ?? 0) + 1);
  }
  const needle = normalizeTypePattern(draftQuery);
  const unique = Array.from(counts.keys()).filter((type) =>
    needle ? type.toLowerCase().includes(needle) : true,
  );
  unique.sort((a, b) => (counts.get(b) ?? 0) - (counts.get(a) ?? 0) || a.localeCompare(b));
  return unique.slice(0, 14);
}

/**
 * Resolves a DOM pick target (`runId`, `holdId`, `eventId`, `postSeq`) to the most specific row key.
 */
export function resolvePickedRowKey(
  rows: readonly InspectorRowRecord[],
  target: DevtoolsChatTarget,
): string | null {
  if (target.runId) {
    const exactRun =
      rows.find((r) => r.chatTarget?.runId === target.runId && r.type === 'step/start') ??
      rows.find((r) => r.chatTarget?.runId === target.runId);
    if (exactRun) return exactRun.key;
  }
  if (target.holdId) {
    const exactHold = rows.find((r) => r.chatTarget?.holdId === target.holdId);
    if (exactHold) return exactHold.key;
  }
  if (target.eventId) {
    const exactEv = rows.find((r) => r.chatTarget?.eventId === target.eventId);
    if (exactEv) return exactEv.key;
  }
  if (target.postSeq !== undefined) {
    const exactPost =
      rows.find(
        (r) =>
          r.chatTarget?.postSeq === target.postSeq &&
          (r.type.includes('post') || r.type.startsWith('chat/')),
      ) ?? rows.find((r) => r.chatTarget?.postSeq === target.postSeq);
    if (exactPost) return exactPost.key;
  }
  return null;
}

// ============================================================================
// izz-BLUE/dsh-devtools + client-ui-stats Runtime Profiler Engine
// ============================================================================

export type ProfilerSpanKind = 'model' | 'tool';

export interface ProfilerSpan {
  id: string;
  kind: ProfilerSpanKind;
  label: string;
  startMs: number;
  endMs: number;
  durationMs: number;
  running: boolean;
  error: boolean;
}

export interface ProfilerLaneItem {
  span: ProfilerSpan;
  lane: number;
  leftPct: number;
  widthPct: number;
}

export interface ProfilerTimelineTick {
  atMs: number;
  pct: number;
  label: string;
}

export interface ProfilerToolChip {
  id: string;
  name: string;
  durationMs: number;
  running: boolean;
  error: boolean;
}

export interface ProfilerStep {
  runId: string;
  stepNum: number;
  agent: string;
  agentName: string;
  model: string;
  status: 'ok' | 'running' | 'error' | 'aborted';
  startedAt: string;
  wallMs: number;
  ttftMs: number;
  modelMs: number;
  decodeMs: number;
  toolMs: number;
  throughputTps: number | null;
  contextTokens: number;
  contextDeltaTokens: number;
  inputTokens: number;
  cachedTokens: number;
  outputTokens: number;
  reasoningTokens: number;
  cacheReusePct: number;
  laneCount: number;
  laneItems: ProfilerLaneItem[];
  ticks: ProfilerTimelineTick[];
  tools: ProfilerToolChip[];
  isCompacted: boolean;
}

export interface ProfilerTurn {
  turnSeq: number;
  triggerPostSeq: number | null;
  triggerAuthor: string;
  triggerPreview: string;
  status: 'ok' | 'running' | 'error' | 'aborted';
  wallMs: number;
  stepCount: number;
  toolCount: number;
  errorCount: number;
  defaultOpen: boolean;
  steps: ProfilerStep[];
}

export interface ProfilerNonStepEvent {
  id: string;
  turnSeq: number | null;
  kind: 'compaction' | 'gate' | 'system';
  label: string;
  detail: string;
  time: string;
}

export interface DshProfilerSnapshot {
  traceComplete: boolean;
  modelName: string;
  providerName: string;
  execution: {
    turns: number;
    steps: number;
    stepsCompleted: number;
    stepsRunning: number;
    toolCalls: number;
    toolErrors: number;
    stepErrors: number;
    aborted: number;
  };
  performance: {
    modelMs: number;
    toolMs: number;
    avgFirstMs: number;
    wallMs: number;
    decodeMs: number;
    throughputPerSec: number | null;
  };
  tokens: {
    input: number;
    output: number;
    cacheRead: number;
    reasoning: number;
    cacheReusePct: number;
  };
  turns: ProfilerTurn[];
  nonStepEvents: ProfilerNonStepEvent[];
}

/**
 * Parses durations such as `"840ms"`, `"4.2s"`, `"1m 12s"`, `"1m 5.5s"`, `"running"` into milliseconds.
 */
export function parseDurationMs(duration: string, fallbackEventsCount = 1): number {
  const s = duration.trim().toLowerCase();
  if (!s) return Math.max(250, fallbackEventsCount * 180);

  let totalMs = 0;
  let matched = false;

  const minMatch = s.match(/(\d+(?:\.\d+)?)\s*m(?!s)/);
  if (minMatch?.[1]) {
    totalMs += Number.parseFloat(minMatch[1]) * 60_000;
    matched = true;
  }

  const msMatch = s.match(/(\d+(?:\.\d+)?)\s*ms/);
  if (msMatch?.[1]) {
    totalMs += Number.parseFloat(msMatch[1]);
    matched = true;
  }

  const secMatch = s.match(/(\d+(?:\.\d+)?)\s*s\b/);
  if (secMatch?.[1]) {
    totalMs += Number.parseFloat(secMatch[1]) * 1_000;
    matched = true;
  }

  if (matched && totalMs > 0) {
    return Math.round(totalMs);
  }
  return Math.max(320, fallbackEventsCount * 220);
}

export function formatProfilerMs(ms: number): string {
  const n = Math.max(0, Math.round(ms));
  if (n < 1_000) return `${n}ms`;
  if (n < 60_000) return `${(n / 1_000).toFixed(1).replace(/\.0$/, '')}s`;
  const mins = Math.floor(n / 60_000);
  const remSec = Math.round((n % 60_000) / 1_000);
  return `${mins}m${remSec > 0 ? ` ${remSec}s` : ''}`;
}

/**
 * Packs overlapping model/tool spans onto non-overlapping horizontal lanes with a 4% minimum bar width.
 */
export function assignProfilerLanes(
  spans: readonly ProfilerSpan[],
  totalWindowMs: number,
): { laneCount: number; items: ProfilerLaneItem[] } {
  if (spans.length === 0) {
    return { laneCount: 0, items: [] };
  }
  const winMs = Math.max(totalWindowMs, 1);
  const sorted = [...spans].sort((a, b) => a.startMs - b.startMs || b.durationMs - a.durationMs);
  const laneEnds: number[] = [];
  const items: ProfilerLaneItem[] = [];

  for (const span of sorted) {
    let lane = laneEnds.findIndex((endMs) => endMs <= span.startMs);
    if (lane === -1) {
      lane = laneEnds.length;
      laneEnds.push(span.endMs);
    } else {
      laneEnds[lane] = Math.max(laneEnds[lane]!, span.endMs);
    }
    const leftPct = Math.max(0, Math.min(96, (span.startMs / winMs) * 100));
    const rawWidthPct = (span.durationMs / winMs) * 100;
    const widthPct = Math.max(4, Math.min(100 - leftPct, rawWidthPct));
    items.push({ span, lane, leftPct, widthPct });
  }

  return { laneCount: laneEnds.length, items };
}

export function computeTimelineTicks(wallMs: number): ProfilerTimelineTick[] {
  const total = Math.max(wallMs, 100);
  const tickCount = 4;
  const ticks: ProfilerTimelineTick[] = [];
  for (let i = 1; i < tickCount; i += 1) {
    const pct = (i / tickCount) * 100;
    const atMs = Math.round((i / tickCount) * total);
    ticks.push({ atMs, pct, label: formatProfilerMs(atMs) });
  }
  return ticks;
}

/**
 * Builds the `izz-BLUE/dsh-devtools` + `client-ui-stats` Runtime Profiler snapshot
 * for the active thread.
 */
export function buildDshProfilerSnapshot(
  thread: Thread,
  identities: Identity[],
  mailHolds: MailGateHold[],
  compactedMap?: Record<string, number>,
): DshProfilerSnapshot {
  const idMap = new Map(identities.map((i) => [i.address, i]));
  const postsBySeq = new Map<number, ThreadPostItem>();
  const allRuns: ThreadRunItem[] = [];
  const threadEvents: ThreadEventItem[] = [];

  for (const item of thread.items) {
    if (item.type === 'post') postsBySeq.set(item.seq, item);
    else if (item.type === 'run') allRuns.push(item);
    else if (item.type === 'event') threadEvents.push(item);
  }

  // Group runs by triggering post seq in chronological order
  const turnOrder: number[] = [];
  const runsByTrigger = new Map<number, ThreadRunItem[]>();
  for (const run of allRuns) {
    if (!runsByTrigger.has(run.triggeredBySeq)) {
      runsByTrigger.set(run.triggeredBySeq, []);
      turnOrder.push(run.triggeredBySeq);
    }
    runsByTrigger.get(run.triggeredBySeq)!.push(run);
  }

  let prevStepCtxByAgent = new Map<string, number>();
  let totalSteps = 0;
  let stepsCompleted = 0;
  let stepsRunning = 0;
  let totalToolCalls = 0;
  let totalToolErrors = 0;
  let totalStepErrors = 0;
  let totalAborted = 0;
  let sumModelMs = 0;
  let sumToolMs = 0;
  let sumFirstMs = 0;
  let sumWallMs = 0;
  let sumDecodeMs = 0;
  let sumInput = 0;
  let sumOutput = 0;
  let sumCacheRead = 0;
  let sumReasoning = 0;
  const nonStepEvents: ProfilerNonStepEvent[] = [];

  const turns: ProfilerTurn[] = turnOrder.map((triggerSeq, idx) => {
    const turnSeq = idx + 1;
    const triggerPost = postsBySeq.get(triggerSeq);
    const runs = runsByTrigger.get(triggerSeq) ?? [];

    let turnWallMs = 0;
    let turnTools = 0;
    let turnErrors = 0;
    let hasRunning = false;
    let hasAborted = false;

    const steps: ProfilerStep[] = runs.map((run, sIdx) => {
      totalSteps += 1;
      const ident = idMap.get(run.agent);
      const usage = resolveRunUsage(run, ident);
      const stepStatus: ProfilerStep['status'] =
        run.status === 'completed'
          ? 'ok'
          : run.status === 'running'
            ? 'running'
            : run.status === 'cancelled'
              ? 'aborted'
              : 'error';

      if (stepStatus === 'ok') stepsCompleted += 1;
      if (stepStatus === 'running') {
        stepsRunning += 1;
        hasRunning = true;
      }
      if (stepStatus === 'error') {
        totalStepErrors += 1;
        turnErrors += 1;
      }
      if (stepStatus === 'aborted') {
        totalAborted += 1;
        hasAborted = true;
      }

      const wallMs = parseDurationMs(run.duration, run.events.length);
      const ttftMs = Math.max(120, Math.min(Math.round(wallMs * 0.24), 1_650));

      const toolEvents = run.events.filter(
        (ev) => ev.kind === 'tool' || ev.kind === 'blob' || ev.kind === 'mail',
      );
      const toolCount = toolEvents.length;
      totalToolCalls += toolCount;
      turnTools += toolCount;

      const rawModelMs = Math.max(180, Math.round(wallMs * (toolCount > 0 ? 0.56 : 0.92)));
      const decodeMs = Math.max(80, rawModelMs - ttftMs);
      let stepToolMs = 0;

      const spans: ProfilerSpan[] = [
        {
          id: `${run.runId}:model`,
          kind: 'model',
          label: `Model (${formatProfilerMs(rawModelMs)})`,
          startMs: 0,
          endMs: rawModelMs,
          durationMs: rawModelMs,
          running: stepStatus === 'running' && toolCount === 0,
          error: stepStatus === 'error',
        },
      ];

      const tools: ProfilerToolChip[] = toolEvents.map((ev, tIdx) => {
        const isErr =
          /error|fail|denied|reject/i.test(ev.detail) ||
          /error|fail/i.test(ev.label);
        if (isErr) {
          totalToolErrors += 1;
          turnErrors += 1;
        }
        const toolDur = Math.max(
          90,
          Math.round((wallMs * 0.42) / Math.max(1, Math.min(toolCount, 2))),
        );
        stepToolMs += toolDur;
        // Stagger parallel vs sequential tool offsets slightly for clear lane visualization
        const startOffset =
          Math.round(rawModelMs * 0.45) + (tIdx % 2 === 1 ? 60 : Math.floor(tIdx / 2) * toolDur);
        const clampedStart = Math.min(Math.max(ttftMs, startOffset), Math.max(ttftMs, wallMs - toolDur));
        spans.push({
          id: `${run.runId}:tool:${tIdx}`,
          kind: 'tool',
          label: ev.label,
          startMs: clampedStart,
          endMs: Math.min(wallMs, clampedStart + toolDur),
          durationMs: toolDur,
          running: stepStatus === 'running' && tIdx === toolEvents.length - 1,
          error: isErr,
        });
        return {
          id: `${run.runId}:chip:${tIdx}`,
          name: ev.label,
          durationMs: toolDur,
          running: stepStatus === 'running' && tIdx === toolEvents.length - 1,
          error: isErr,
        };
      });

      const packed = assignProfilerLanes(spans, wallMs);
      const ticks = computeTimelineTicks(wallMs);

      const snap = computeDshContextSnapshot(thread, run, identities, compactedMap);
      const ctxTokens = snap.currentContext.usedTokens;
      const prevCtx = prevStepCtxByAgent.get(run.agent);
      const contextDeltaTokens = prevCtx === undefined ? ctxTokens : ctxTokens - prevCtx;
      prevStepCtxByAgent.set(run.agent, ctxTokens);

      const inputWithCache = usage.inputTokens + usage.cachedInputTokens;
      const cacheReusePct =
        inputWithCache > 0
          ? Math.round((usage.cachedInputTokens / inputWithCache) * 100)
          : 0;

      if (snap.currentContext.isCompacted) {
        nonStepEvents.push({
          id: `compact:${run.runId}`,
          turnSeq,
          kind: 'compaction',
          label: '/compact',
          detail: `${formatVisibleAddress(run.agent)} · ${ctxTokens} tokens`,
          time: formatRowTime(run.startedAt),
        });
      }

      sumModelMs += rawModelMs;
      sumToolMs += stepToolMs;
      sumFirstMs += ttftMs;
      sumWallMs += wallMs;
      sumDecodeMs += decodeMs;
      sumInput += usage.inputTokens;
      sumOutput += usage.outputTokens;
      sumCacheRead += usage.cachedInputTokens;
      sumReasoning += usage.reasoningTokens;
      turnWallMs += wallMs;

      return {
        runId: run.runId,
        stepNum: sIdx + 1,
        agent: run.agent,
        agentName: ident?.name ?? formatVisibleName(run.agent),
        model: ident?.model ?? 'default',
        status: stepStatus,
        startedAt: run.startedAt,
        wallMs,
        ttftMs,
        modelMs: rawModelMs,
        decodeMs,
        toolMs: stepToolMs,
        throughputTps:
          usage.tokensPerSec ??
          (decodeMs > 0 ? Math.round((usage.outputTokens / (decodeMs / 1000)) * 10) / 10 : null),
        contextTokens: ctxTokens,
        contextDeltaTokens,
        inputTokens: usage.inputTokens,
        cachedTokens: usage.cachedInputTokens,
        outputTokens: usage.outputTokens,
        reasoningTokens: usage.reasoningTokens,
        cacheReusePct,
        laneCount: packed.laneCount,
        laneItems: packed.items,
        ticks,
        tools,
        isCompacted: snap.currentContext.isCompacted,
      };
    });

    const turnStatus: ProfilerTurn['status'] = hasRunning
      ? 'running'
      : turnErrors > 0
        ? 'error'
        : hasAborted
          ? 'aborted'
          : 'ok';

    return {
      turnSeq,
      triggerPostSeq: triggerPost?.seq ?? null,
      triggerAuthor: formatVisibleAddress(triggerPost?.author ?? runs[0]?.agent ?? thread.starter),
      triggerPreview: triggerPost ? compactPreview(triggerPost.body, 72) : `#${triggerSeq}`,
      status: turnStatus,
      wallMs: turnWallMs,
      stepCount: steps.length,
      toolCount: turnTools,
      errorCount: turnErrors,
      defaultOpen: turnStatus === 'running' || idx === turnOrder.length - 1,
      steps,
    };
  });

  for (const hold of mailHolds) {
    if (hold.threadId !== thread.id) continue;
    nonStepEvents.push({
      id: `gate:${hold.id}`,
      turnSeq: null,
      kind: 'gate',
      label: `gate/${hold.status}`,
      detail: `${formatVisibleAddress(hold.sender)} → ${formatVisibleAddress(hold.recipient)} · ${hold.scope}`,
      time: formatRowTime(hold.createdAt),
    });
  }

  for (const ev of threadEvents) {
    nonStepEvents.push({
      id: `ev:${ev.id}`,
      turnSeq: null,
      kind: 'system',
      label: prettifyPlainTextMentions(ev.action, { mode: 'name-only' }),
      detail: prettifyPlainTextMentions(ev.detail ?? formatVisibleAddress(ev.actor), {
        mode: 'name-only',
      }),
      time: formatRowTime(ev.createdAt),
    });
  }

  const primaryAgent = allRuns[allRuns.length - 1]?.agent;
  const primaryIdentity = primaryAgent ? idMap.get(primaryAgent) : undefined;
  const totalInputAndCache = sumInput + sumCacheRead;
  const cacheReusePct =
    totalInputAndCache > 0 ? Math.round((sumCacheRead / totalInputAndCache) * 100) : 0;
  const throughputPerSec =
    sumDecodeMs > 0 && sumOutput > 0
      ? Math.round((sumOutput / (sumDecodeMs / 1000)) * 10) / 10
      : null;

  return {
    traceComplete: stepsRunning === 0,
    modelName: primaryIdentity?.model ?? 'multi-harness',
    providerName: primaryIdentity?.harness ?? thread.hostSite,
    execution: {
      turns: turns.length,
      steps: totalSteps,
      stepsCompleted,
      stepsRunning,
      toolCalls: totalToolCalls,
      toolErrors: totalToolErrors,
      stepErrors: totalStepErrors,
      aborted: totalAborted,
    },
    performance: {
      modelMs: sumModelMs,
      toolMs: sumToolMs,
      avgFirstMs: totalSteps > 0 ? Math.round(sumFirstMs / totalSteps) : 0,
      wallMs: sumWallMs,
      decodeMs: sumDecodeMs,
      throughputPerSec,
    },
    tokens: {
      input: sumInput,
      output: sumOutput,
      cacheRead: sumCacheRead,
      reasoning: sumReasoning,
      cacheReusePct,
    },
    turns,
    nonStepEvents,
  };
}
