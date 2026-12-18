import type {
  MailGateHold,
  Thread,
  ThreadEventItem,
  ThreadPostItem,
  ThreadRunItem,
} from '../types/models';

export interface RedditCommentNode {
  post: ThreadPostItem;
  depth: number;
  parentSeq: number | null;
  children: RedditCommentNode[];
  runs: ThreadRunItem[];
  events: ThreadEventItem[];
  holds: MailGateHold[];
  descendantCount: number;
  subtreeMaxSeq: number;
  subtreeHasPendingHold: boolean;
  subtreeHasRunningRun: boolean;
  defaultCollapsed: boolean;
}

export interface RedditTreeData {
  roots: RedditCommentNode[];
  leadingEvents: ThreadEventItem[];
  orphanRuns: ThreadRunItem[];
  orphanHolds: MailGateHold[];
  postsBySeq: Map<number, ThreadPostItem>;
  parentBySeq: Map<number, number | null>;
  allBranchSeqs: number[];
  maxSeq: number;
}

function finalizeNode(
  node: RedditCommentNode,
  depth: number,
  siblingMaxSeq: number,
  totalPosts: number,
): void {
  node.depth = depth;
  let descendants = 0;
  let maxSeq = node.post.seq;
  let hasPending = node.holds.some((h) => h.status === 'pending');
  let hasRunning = node.runs.some((r) => r.status === 'running');

  let maxChildSeq = 0;
  for (const child of node.children) {
    // Temporary pass to discover child maxSeq for branch collapse heuristics.
    maxChildSeq = Math.max(maxChildSeq, child.post.seq);
  }

  for (const child of node.children) {
    finalizeNode(child, depth + 1, maxChildSeq, totalPosts);
    descendants += 1 + child.descendantCount;
    maxSeq = Math.max(maxSeq, child.subtreeMaxSeq);
    hasPending = hasPending || child.subtreeHasPendingHold;
    hasRunning = hasRunning || child.subtreeHasRunningRun;
  }

  node.descendantCount = descendants;
  node.subtreeMaxSeq = maxSeq;
  node.subtreeHasPendingHold = hasPending;
  node.subtreeHasRunningRun = hasRunning;

  // Compute sibling-level max after recursive finalization to evaluate older fork branches.
  let maxChildSubtreeSeq = 0;
  for (const child of node.children) {
    maxChildSubtreeSeq = Math.max(maxChildSubtreeSeq, child.subtreeMaxSeq);
  }
  if (node.children.length > 1) {
    for (const child of node.children) {
      if (
        totalPosts >= 6 &&
        !child.subtreeHasPendingHold &&
        child.subtreeMaxSeq < maxChildSubtreeSeq
      ) {
        child.defaultCollapsed = true;
      }
    }
  }

  // Also allow older sibling roots in long threads to collapse by default if inactive.
  if (
    depth === 0 &&
    totalPosts >= 10 &&
    !hasPending &&
    maxSeq < siblingMaxSeq
  ) {
    node.defaultCollapsed = true;
  }
}

/**
 * Builds a nested Reddit-style comment tree from linear thread timeline items and active mail holds.
 */
export function buildRedditCommentTree(
  thread: Thread,
  holds: MailGateHold[] = [],
): RedditTreeData {
  const posts: ThreadPostItem[] = [];
  const runsBySeq = new Map<number, ThreadRunItem[]>();
  const orphanRuns: ThreadRunItem[] = [];
  const eventsBySeq = new Map<number, ThreadEventItem[]>();
  const leadingEvents: ThreadEventItem[] = [];
  const holdsBySeq = new Map<number, MailGateHold[]>();
  const orphanHolds: MailGateHold[] = [];

  let lastSeenPostSeq: number | null = null;
  for (const item of thread.items) {
    if (item.type === 'post') {
      posts.push(item);
      lastSeenPostSeq = item.seq;
    } else if (item.type === 'run') {
      const list = runsBySeq.get(item.triggeredBySeq) ?? [];
      list.push(item);
      runsBySeq.set(item.triggeredBySeq, list);
    } else if (item.type === 'event') {
      if (lastSeenPostSeq === null) {
        leadingEvents.push(item);
      } else {
        const list = eventsBySeq.get(lastSeenPostSeq) ?? [];
        list.push(item);
        eventsBySeq.set(lastSeenPostSeq, list);
      }
    }
  }

  const postsBySeq = new Map<number, ThreadPostItem>();
  const nodesBySeq = new Map<number, RedditCommentNode>();
  let maxSeq = 0;

  for (const post of posts) {
    postsBySeq.set(post.seq, post);
    maxSeq = Math.max(maxSeq, post.seq);
    nodesBySeq.set(post.seq, {
      post,
      depth: 0,
      parentSeq: null,
      children: [],
      runs: runsBySeq.get(post.seq) ?? [],
      events: eventsBySeq.get(post.seq) ?? [],
      holds: [],
      descendantCount: 0,
      subtreeMaxSeq: post.seq,
      subtreeHasPendingHold: false,
      subtreeHasRunningRun: false,
      defaultCollapsed: false,
    });
  }

  for (const [seq, runs] of runsBySeq.entries()) {
    if (!nodesBySeq.has(seq)) {
      orphanRuns.push(...runs);
    }
  }

  for (const hold of holds) {
    if (hold.threadId !== thread.id) continue;
    const node = nodesBySeq.get(hold.triggeredBySeq);
    if (node) {
      node.holds.push(hold);
      const list = holdsBySeq.get(hold.triggeredBySeq) ?? [];
      list.push(hold);
      holdsBySeq.set(hold.triggeredBySeq, list);
    } else {
      orphanHolds.push(hold);
    }
  }

  const roots: RedditCommentNode[] = [];
  const parentBySeq = new Map<number, number | null>();

  for (const post of posts) {
    const node = nodesBySeq.get(post.seq);
    if (!node) continue;
    const parentSeq =
      typeof post.inReplyTo === 'number' &&
      post.inReplyTo < post.seq &&
      nodesBySeq.has(post.inReplyTo)
        ? post.inReplyTo
        : null;
    node.parentSeq = parentSeq;
    parentBySeq.set(post.seq, parentSeq);

    if (parentSeq !== null) {
      nodesBySeq.get(parentSeq)!.children.push(node);
    } else {
      roots.push(node);
    }
  }

  for (const root of roots) {
    finalizeNode(root, 0, maxSeq, posts.length);
  }

  const allBranchSeqs = posts
    .filter((p) => {
      const node = nodesBySeq.get(p.seq);
      return Boolean(node && node.children.length > 0);
    })
    .map((p) => p.seq);

  return {
    roots,
    leadingEvents,
    orphanRuns,
    orphanHolds,
    postsBySeq,
    parentBySeq,
    allBranchSeqs,
    maxSeq,
  };
}

/**
 * Returns all ancestor post sequences from nearest parent up to the root so jumps auto-expand collapsed branches.
 */
export function ancestorSeqsOf(
  parentBySeq: Map<number, number | null>,
  seq: number,
): number[] {
  const ancestors: number[] = [];
  let cursor = parentBySeq.get(seq) ?? null;
  const visited = new Set<number>([seq]);
  while (cursor !== null && !visited.has(cursor)) {
    visited.add(cursor);
    ancestors.push(cursor);
    cursor = parentBySeq.get(cursor) ?? null;
  }
  return ancestors;
}

/**
 * Returns the maximum relative nesting depth rendered inline before paginating to a child page.
 */
export function maxRelativeDepthForWidth(containerWidth: number): number {
  if (containerWidth < 520) return 3;
  if (containerWidth < 780) return 4;
  return 6;
}

/**
 * Returns true if `seq` is rendered inline on the page rooted at `focusSeq` (or full view when null).
 */
export function isSeqVisibleInPage(
  parentBySeq: Map<number, number | null>,
  focusSeq: number | null,
  seq: number,
  maxRelativeDepth: number,
): boolean {
  const limit = Math.max(1, maxRelativeDepth);
  if (focusSeq === null) {
    return ancestorSeqsOf(parentBySeq, seq).length <= limit;
  }
  if (focusSeq === seq) {
    return true;
  }
  const idx = ancestorSeqsOf(parentBySeq, seq).indexOf(focusSeq);
  return idx !== -1 && idx + 1 <= limit;
}

/**
 * Returns the focus root seq needed to display `seq` within `maxRelativeDepth`, or null for top-level.
 */
export function pageRootForSeq(
  parentBySeq: Map<number, number | null>,
  seq: number,
  maxRelativeDepth: number,
): number | null {
  const step = Math.max(1, maxRelativeDepth);
  const ancestors = ancestorSeqsOf(parentBySeq, seq);
  if (ancestors.length <= step) return null;
  const chain = [...ancestors].reverse();
  chain.push(seq);
  const pageIndex = Math.floor(ancestors.length / step) * step;
  return chain[pageIndex] ?? null;
}

/**
 * Returns the previous page focus seq when stepping up by `maxRelativeDepth` levels, or null for top-level.
 */
export function previousLevelSeqForFocus(
  parentBySeq: Map<number, number | null>,
  focusSeq: number | null,
  maxRelativeDepth: number,
): number | null {
  if (focusSeq === null) return null;
  const step = Math.max(1, maxRelativeDepth);
  const ancestors = ancestorSeqsOf(parentBySeq, focusSeq);
  if (ancestors.length <= step) return null;
  return ancestors[step - 1] ?? null;
}

/**
 * Returns the focus root seq of the last page containing `maxSeq` (or null when already on page 1).
 * Unlike `pageRootForSeq`, a post sitting exactly on a page boundary stays on the full page ending at it
 * instead of opening a single-post trailing page.
 */
export function latestPageRootForThread(
  parentBySeq: Map<number, number | null>,
  maxSeq: number,
  maxRelativeDepth: number,
): number | null {
  if (maxSeq <= 0 || !parentBySeq.has(maxSeq)) return null;
  const step = Math.max(1, maxRelativeDepth);
  const ancestors = ancestorSeqsOf(parentBySeq, maxSeq);
  if (ancestors.length <= step) return null;
  const chain = [...ancestors].reverse();
  chain.push(maxSeq);
  const pageIndex = Math.floor((ancestors.length - 1) / step) * step;
  return pageIndex <= 0 ? null : (chain[pageIndex] ?? null);
}

/**
 * Returns the 0-based relative indentation depth of `seq` within the current page rooted at `focusSeq`,
 * clamped to `[0, maxRelativeDepth]`, or 0 when `seq` is null or outside the active page.
 */
export function relativeDepthInPage(
  parentBySeq: Map<number, number | null>,
  focusSeq: number | null,
  seq: number | null,
  maxRelativeDepth: number,
): number {
  if (seq === null || !parentBySeq.has(seq)) return 0;
  const limit = Math.max(0, maxRelativeDepth);
  if (focusSeq === null) {
    return Math.min(ancestorSeqsOf(parentBySeq, seq).length, limit);
  }
  if (focusSeq === seq) {
    return 0;
  }
  const idx = ancestorSeqsOf(parentBySeq, seq).indexOf(focusSeq);
  if (idx === -1) return 0;
  return Math.min(idx + 1, limit);
}
