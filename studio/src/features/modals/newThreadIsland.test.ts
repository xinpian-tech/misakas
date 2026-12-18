import { describe, expect, it } from 'vitest';
import {
  buildOrderedMentionKeys,
  computeAutoGrowHeight,
  computeCenteredIslandRect,
  computeInlineDialogSize,
  computeMentionPlacement,
  computeSymmetricResize,
  findMentionToken,
  NT_AUTO_GROW_LINES,
  NT_DEFAULT_HEIGHT,
  NT_DEFAULT_WIDTH,
  NT_LINE_HEIGHT,
  NT_MIN_HEIGHT,
  NT_MIN_WIDTH,
  NT_VIEWPORT_MARGIN,
  pickDefaultThreadWorker,
} from './newThreadIsland';

describe('newThreadIsland helpers', () => {
  it('centers and clamps island geometry across normal and small viewports', () => {
    const normal = computeCenteredIslandRect(NT_DEFAULT_WIDTH, NT_DEFAULT_HEIGHT, 1280, 800);
    expect(normal).toEqual({
      left: 300,
      top: 230,
      width: 680,
      height: 340,
    });

    const tiny = computeCenteredIslandRect(NT_DEFAULT_WIDTH, NT_DEFAULT_HEIGHT, 320, 240);
    expect(tiny.width).toBe(320 - NT_VIEWPORT_MARGIN * 2);
    expect(tiny.height).toBe(240 - NT_VIEWPORT_MARGIN * 2);
    expect(tiny.left).toBe(NT_VIEWPORT_MARGIN);
    expect(tiny.top).toBe(NT_VIEWPORT_MARGIN);

    const belowMin = computeCenteredIslandRect(100, 80, 1280, 800);
    expect(belowMin.width).toBe(NT_MIN_WIDTH);
    expect(belowMin.height).toBe(NT_MIN_HEIGHT);
    expect(belowMin.left).toBe(Math.round((1280 - NT_MIN_WIDTH) / 2));
    expect(belowMin.top).toBe(Math.round((800 - NT_MIN_HEIGHT) / 2));
  });

  it('resizes symmetrically on edges and corners while staying centered', () => {
    const east = computeSymmetricResize(600, 300, 25, 0, 'e', 1200, 800);
    expect(east.width).toBe(650);
    expect(east.height).toBe(300);
    expect(east.left).toBe(Math.round((1200 - 650) / 2));

    const westShrink = computeSymmetricResize(600, 300, 30, 0, 'w', 1200, 800);
    expect(westShrink.width).toBe(540);
    expect(westShrink.left).toBe(Math.round((1200 - 540) / 2));

    const north = computeSymmetricResize(600, 300, 0, -20, 'n', 1200, 800);
    expect(north.height).toBe(340);
    expect(north.top).toBe(Math.round((800 - 340) / 2));

    const seCorner = computeSymmetricResize(600, 300, 20, 15, 'se', 1200, 800);
    expect(seCorner.width).toBe(640);
    expect(seCorner.height).toBe(330);
    expect(seCorner.left).toBe(Math.round((1200 - 640) / 2));
    expect(seCorner.top).toBe(Math.round((800 - 330) / 2));
  });

  it('grows height in 5-line increments on last line and never auto-shrinks', () => {
    const grew = computeAutoGrowHeight(340, 12, 12, 900);
    expect(grew).toBe(340 + NT_AUTO_GROW_LINES * NT_LINE_HEIGHT);

    const grewMulti = computeAutoGrowHeight(340, 18, 12, 900);
    expect(grewMulti).toBe(340 + NT_AUTO_GROW_LINES * 2 * NT_LINE_HEIGHT);

    const clamped = computeAutoGrowHeight(340, 80, 12, 500);
    expect(clamped).toBe(500 - NT_VIEWPORT_MARGIN * 2);

    const unchanged = computeAutoGrowHeight(450, 2, 17, 900);
    expect(unchanged).toBe(450);
  });

  it('keeps inline dialogs strictly smaller than the prompt input box', () => {
    const normal = computeInlineDialogSize(680, 340, 420);
    expect(normal.width).toBeLessThan(680);
    expect(normal.maxHeight).toBeLessThan(340);
    expect(normal.width).toBe(420);

    const tight = computeInlineDialogSize(300, 180, 420);
    expect(tight.width).toBeLessThan(300);
    expect(tight.maxHeight).toBeLessThan(180);

    const tiny = computeInlineDialogSize(140, 90, 420);
    expect(tiny.width).toBeLessThan(140);
    expect(tiny.maxHeight).toBeLessThan(90);
  });

  it('parses @ mention tokens cleanly and ignores mid-word @', () => {
    expect(findMentionToken('@', 1)).toEqual({ query: '', start: 0, end: 1 });
    expect(findMentionToken('hello @codex', 12)).toEqual({ query: 'codex', start: 6, end: 12 });
    expect(findMentionToken('line1\n@agy-nova@local', 21)).toEqual({
      query: 'agy-nova@local',
      start: 6,
      end: 21,
    });
    expect(findMentionToken('email foo@bar', 13)).toBeNull();
    expect(findMentionToken('hello world', 11)).toBeNull();
  });

  it('positions mention popup and keeps create item closest to cursor', () => {
    expect(computeMentionPlacement(100, 122, 800)).toBe('below');
    expect(computeMentionPlacement(680, 702, 800)).toBe('above');

    expect(buildOrderedMentionKeys('below', ['a@local', 'b@local'])).toEqual([
      'create',
      'a@local',
      'b@local',
    ]);
    expect(buildOrderedMentionKeys('above', ['a@local', 'b@local'])).toEqual([
      'a@local',
      'b@local',
      'create',
    ]);
  });

  it('picks an online usable local worker as default thread agent worker', () => {
    const workers = [
      {
        id: 'w-remote',
        address: 'remote-agy@peer',
        name: 'remote-agy',
        site: 'peer',
        harness: 'agy',
        status: 'online' as const,
        description: '',
        owners: [],
        sharable: true,
      },
      {
        id: 'w-private',
        address: 'priv@local',
        name: 'priv',
        site: 'local',
        harness: 'codex',
        status: 'online' as const,
        description: '',
        owners: ['bob@local~2'],
        sharable: false,
      },
      {
        id: 'w-idle',
        address: 'idle@local',
        name: 'idle',
        site: 'local',
        harness: 'codex',
        status: 'idle' as const,
        description: '',
        owners: [],
        sharable: true,
      },
      {
        id: 'w-online',
        address: 'online@local',
        name: 'online',
        site: 'local',
        harness: 'agy',
        status: 'online' as const,
        description: '',
        owners: [],
        sharable: true,
      },
    ];

    expect(pickDefaultThreadWorker(workers, 'local', 'alice@local~1')?.address).toBe(
      'online@local',
    );
    expect(pickDefaultThreadWorker(workers, 'local', 'bob@local~2')?.address).toBe('priv@local');
    expect(pickDefaultThreadWorker([workers[2]!], 'local', 'alice@local~1')?.address).toBe(
      'idle@local',
    );
    expect(pickDefaultThreadWorker([workers[0]!, workers[1]!], 'local', 'alice@local~1')).toBeNull();
    expect(pickDefaultThreadWorker(workers, '', 'alice@local~1')).toBeNull();
  });
});
