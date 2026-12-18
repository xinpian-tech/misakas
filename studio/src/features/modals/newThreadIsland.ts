import type { WorkerResource } from '../../types/models';

export const NT_LINE_HEIGHT = 22;
export const NT_MIN_WIDTH = 300;
export const NT_MIN_HEIGHT = 180;
export const NT_DEFAULT_WIDTH = 680;
export const NT_DEFAULT_HEIGHT = 340;
export const NT_VIEWPORT_MARGIN = 16;
export const NT_AUTO_GROW_LINES = 5;

export interface IslandRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

export type ResizeDir = 'n' | 's' | 'e' | 'w' | 'nw' | 'ne' | 'sw' | 'se';

export interface MentionToken {
  query: string;
  start: number;
  end: number;
}

const MENTION_TOKEN_RE = /(?:^|\s)(@([A-Za-z0-9._~@-]*))$/;

/**
 * Clamps width/height to the viewport and returns a centered floating island rect.
 */
export function computeCenteredIslandRect(
  width: number,
  height: number,
  viewportW: number,
  viewportH: number,
): IslandRect {
  const maxW = Math.max(160, viewportW - NT_VIEWPORT_MARGIN * 2);
  const maxH = Math.max(120, viewportH - NT_VIEWPORT_MARGIN * 2);
  const minW = Math.min(NT_MIN_WIDTH, maxW);
  const minH = Math.min(NT_MIN_HEIGHT, maxH);
  const w = Math.round(Math.max(minW, Math.min(width, maxW)));
  const h = Math.round(Math.max(minH, Math.min(height, maxH)));
  return {
    left: Math.round((viewportW - w) / 2),
    top: Math.round((viewportH - h) / 2),
    width: w,
    height: h,
  };
}

/**
 * Computes a symmetric, centered resize from a border drag so the dragged edge tracks 1:1.
 */
export function computeSymmetricResize(
  startW: number,
  startH: number,
  dx: number,
  dy: number,
  dir: ResizeDir,
  viewportW: number,
  viewportH: number,
): IslandRect {
  let width = startW;
  let height = startH;

  if (dir.includes('e')) {
    width = startW + dx * 2;
  } else if (dir.includes('w')) {
    width = startW - dx * 2;
  }

  if (dir.includes('s')) {
    height = startH + dy * 2;
  } else if (dir.includes('n')) {
    height = startH - dy * 2;
  }

  return computeCenteredIslandRect(width, height, viewportW, viewportH);
}

/**
 * Expands the island height in 5-line steps when content reaches the last visible line.
 * Never shrinks the island automatically when content becomes shorter.
 */
export function computeAutoGrowHeight(
  currentHeight: number,
  contentLines: number,
  visibleLines: number,
  viewportH: number,
): number {
  if (contentLines < visibleLines) {
    return currentHeight;
  }
  const maxH = Math.max(NT_MIN_HEIGHT, viewportH - NT_VIEWPORT_MARGIN * 2);
  const steps = Math.ceil((contentLines - visibleLines + 1) / NT_AUTO_GROW_LINES);
  const nextHeight = currentHeight + steps * NT_AUTO_GROW_LINES * NT_LINE_HEIGHT;
  return Math.min(maxH, nextHeight);
}

/**
 * Computes inline dialog dimensions strictly smaller than the prompt input bounds.
 */
export function computeInlineDialogSize(
  promptW: number,
  promptH: number,
  maxWidth: number,
): { width: number; maxHeight: number } {
  const pw = Math.floor(promptW);
  const ph = Math.floor(promptH);
  const width = Math.min(maxWidth, Math.max(120, pw - 24), Math.max(1, pw - 8));
  const maxHeight = Math.max(1, Math.min(ph - 20, ph - 8));
  return { width, maxHeight };
}

/**
 * Detects an active `@query` mention token immediately preceding the caret.
 */
export function findMentionToken(value: string, cursor: number): MentionToken | null {
  const clampedCursor = Math.max(0, Math.min(cursor, value.length));
  const before = value.slice(0, clampedCursor);
  const match = before.match(MENTION_TOKEN_RE);
  if (!match) {
    return null;
  }
  const fullToken = match[1] ?? '';
  const query = match[2] ?? '';
  return {
    query,
    start: clampedCursor - fullToken.length,
    end: clampedCursor,
  };
}

/**
 * Chooses `'below'` or `'above'` relative to the caret, flipping when space below is tight.
 */
export function computeMentionPlacement(
  caretTop: number,
  caretBottom: number,
  viewportH: number,
): 'above' | 'below' {
  const spaceBelow = viewportH - caretBottom - 12;
  const spaceAbove = caretTop - 12;
  return spaceBelow < 200 && spaceAbove > spaceBelow ? 'above' : 'below';
}

/**
 * Orders completion keys so `'create'` always sits on the side closest to the cursor.
 */
export function buildOrderedMentionKeys(
  placement: 'above' | 'below',
  matchAddresses: string[],
): string[] {
  return placement === 'below' ? ['create', ...matchAddresses] : [...matchAddresses, 'create'];
}

/**
 * Picks the default local worker resource for auto-spawning a thread's initial agent.
 * Prefers online workers on `viewerSite` that `viewerAddress` is allowed to spawn from.
 */
export function pickDefaultThreadWorker(
  workers: readonly WorkerResource[],
  viewerSite: string,
  viewerAddress: string,
): WorkerResource | null {
  if (!viewerSite) return null;
  const localUsable = workers.filter(
    (w) =>
      w.site === viewerSite &&
      (w.sharable || w.owners.length === 0 || w.owners.includes(viewerAddress)),
  );
  if (localUsable.length === 0) return null;
  return localUsable.find((w) => w.status === 'online') ?? localUsable[0] ?? null;
}
