import { describe, expect, it } from 'vitest';
import { INITIAL_IDENTITIES, INITIAL_MAIL_HOLDS, INITIAL_THREADS } from '../api/demoData';
import {
  assignProfilerLanes,
  buildChatNodeRows,
  buildDshProfilerSnapshot,
  buildSessionLogRows,
  filterInspectorRows,
  parseDurationMs,
  parseHarnessFrame,
  resolvePickedRowKey,
  suggestInspectorTypes,
} from './dshDevtools';

describe('dshDevtools models', () => {
  const thread = INITIAL_THREADS[0]!;
  const holds = INITIAL_MAIL_HOLDS;

  it('builds Raw Session Log and Chat Group row hierarchies without duplicating location/type in summaries', () => {
    const logRows = buildSessionLogRows(thread, holds);
    expect(logRows.length).toBeGreaterThan(4);
    expect(logRows.some((r) => r.type === 'turn/start')).toBe(true);
    expect(logRows.some((r) => r.type === 'step/start')).toBe(true);
    expect(logRows.some((r) => r.type === 'tool/call' || r.type === 'block/thought')).toBe(true);

    const chatRows = buildChatNodeRows(thread, holds);
    expect(chatRows.some((r) => r.type === 'chat/root')).toBe(true);
    expect(chatRows.some((r) => r.type === 'chat/reply')).toBe(true);
    expect(chatRows.some((r) => r.references.length > 0)).toBe(true);
  });

  it('filters inspector rows case-insensitively with ancestor context preservation and wildcard stripping', () => {
    const logRows = buildSessionLogRows(thread, holds);
    const filtered = filterInspectorRows(logRows, '*step*');
    expect(filtered.matchCount).toBeGreaterThan(0);
    expect(filtered.visibleRows.some((entry) => entry.isContextOnly && entry.row.type === 'turn/start')).toBe(true);

    const suggestions = suggestInspectorTypes(logRows, 'step');
    expect(suggestions.every((s) => s.toLowerCase().includes('step'))).toBe(true);
  });

  it('resolves DOM crosshair pick targets back to exact rows', () => {
    const logRows = buildSessionLogRows(thread, holds);
    const firstRun = thread.items.find((i) => i.type === 'run');
    if (firstRun && firstRun.type === 'run') {
      const key = resolvePickedRowKey(logRows, { runId: firstRun.runId });
      expect(key).toBe(`log:step:${firstRun.runId}`);
    }
    const postKey = resolvePickedRowKey(logRows, { postSeq: 1 });
    expect(postKey).toBe('log:post:1');
  });

  it('parses step durations and packs overlapping spans onto separate lanes cleanly', () => {
    expect(parseDurationMs('840ms')).toBe(840);
    expect(parseDurationMs('4.2s')).toBe(4200);
    expect(parseDurationMs('1m 12s')).toBe(72000);

    const packed = assignProfilerLanes(
      [
        {
          id: 'm1',
          kind: 'model',
          label: 'Model',
          startMs: 0,
          endMs: 1000,
          durationMs: 1000,
          running: false,
          error: false,
        },
        {
          id: 't1',
          kind: 'tool',
          label: 'read_file',
          startMs: 400,
          endMs: 900,
          durationMs: 500,
          running: false,
          error: false,
        },
      ],
      1000,
    );
    expect(packed.laneCount).toBe(2);
    expect(packed.items).toHaveLength(2);
    expect(packed.items[1]!.lane).toBe(1);
  });

  it('builds a full izz-BLUE/dsh-devtools Runtime Profiler snapshot with execution/performance/token metrics', () => {
    const snap = buildDshProfilerSnapshot(thread, INITIAL_IDENTITIES, holds);
    expect(snap.execution.turns).toBeGreaterThan(0);
    expect(snap.execution.steps).toBeGreaterThan(0);
    expect(snap.performance.wallMs).toBeGreaterThan(0);
    expect(snap.tokens.input + snap.tokens.output + snap.tokens.cacheRead).toBeGreaterThan(0);
    expect(snap.turns[snap.turns.length - 1]!.defaultOpen).toBe(true);
  });

  it('parses agy, codex, and generic harness frames and emits lifecycle + frame rows in Session Log', () => {
    const initParsed = parseHarnessFrame({
      frameSeq: 1,
      rawJson: JSON.stringify({
        event: 'init',
        conversation_id: '92f8fb49-8819-41aa-8efc-d93b8da69ac1',
        init: { cwd: '/tmp/ws' },
      }),
    });
    expect(initParsed.type).toBe('harness/init');
    expect(initParsed.summary).toContain('/tmp/ws');

    const toolParsed = parseHarnessFrame({
      frameSeq: 2,
      rawJson: JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 5,
          state: 'ACTIVE',
          step_type: 'tool',
          tool_name: 'run_command',
        },
      }),
    });
    expect(toolParsed.type).toBe('harness/tool');
    expect(toolParsed.summary).toContain('run_command');

    const codexDelta = parseHarnessFrame({
      frameSeq: 3,
      rawJson: JSON.stringify({
        method: 'item/agentMessage/delta',
        params: { delta: 'checking build' },
      }),
    });
    expect(codexDelta.type).toBe('harness/delta');
    expect(codexDelta.summary).toContain('checking build');

    const agyRespDelta = parseHarnessFrame({
      frameSeq: 4,
      rawJson: JSON.stringify({
        event: 'step_update',
        step_update: {
          step_index: 9,
          state: 'ACTIVE',
          step_type: 'agent_response',
          text_delta: 'streaming agy response',
        },
      }),
    });
    expect(agyRespDelta.type).toBe('harness/response');
    expect(agyRespDelta.summary).toContain('streaming agy response');

    const traceThread = {
      ...thread,
      items: [
        ...thread.items.slice(0, 1),
        {
          type: 'run' as const,
          id: 'run-live-1',
          runId: 'r-live1',
          turnId: 't-live1',
          attemptId: 'att-live1',
          agent: 'agy-relay@local~1111',
          triggeredBySeq: 1,
          status: 'running' as const,
          deliveryStage: 'running' as const,
          turnStatus: 'running',
          attemptStatus: 'running',
          workerId: 'local-agy',
          harness: 'agy',
          sessionId: 'sid-1',
          lastCheckpointSeq: 3,
          lastFrameSeq: 2,
          startedAt: '2026-12-17T10:00:00.000Z',
          claimedAt: '2026-12-17T10:00:00.015Z',
          duration: '6s',
          summary: 'Running',
          events: [],
          rawFrames: [
            {
              frameSeq: 1,
              createdAt: '2026-12-17T10:00:05.000Z',
              rawJson: JSON.stringify({
                event: 'init',
                conversation_id: 'sid-1',
                init: { cwd: '/tmp/ws' },
              }),
            },
            {
              frameSeq: 2,
              createdAt: '2026-12-17T10:00:05.500Z',
              rawJson: JSON.stringify({
                event: 'step_update',
                step_update: {
                  step_index: 1,
                  state: 'ACTIVE',
                  step_type: 'tool',
                  tool_name: 'read_file',
                },
              }),
            },
          ],
        },
      ],
    };

    const rows = buildSessionLogRows(traceThread, []);
    const traceRow = rows.find((r) => r.key === 'log:trace:r-live1');
    expect(traceRow).toBeDefined();
    expect(traceRow!.type).toBe('trace/lifecycle');
    expect(traceRow!.value.claimLatencyMs).toBe(15);
    expect(traceRow!.value.firstFrameLatencyMs).toBe(5000);
    expect(traceRow!.value.workerId).toBe('local-agy');

    const frameRows = rows.filter((r) => r.key.startsWith('log:frame:r-live1:'));
    expect(frameRows.map((r) => r.type)).toEqual(['harness/init', 'harness/tool']);
    expect(frameRows[1]!.summary).toContain('read_file');
  });
});
