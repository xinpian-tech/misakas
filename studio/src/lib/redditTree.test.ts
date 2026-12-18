import { describe, expect, it } from 'vitest';
import { INITIAL_MAIL_HOLDS, INITIAL_THREADS } from '../api/demoData';
import {
  ancestorSeqsOf,
  buildRedditCommentTree,
  isSeqVisibleInPage,
  latestPageRootForThread,
  maxRelativeDepthForWidth,
  pageRootForSeq,
  previousLevelSeqForFocus,
  relativeDepthInPage,
} from './redditTree';

describe('buildRedditCommentTree', () => {
  it('nests th-42 branch replies under #2 and attaches pending mail gate holds', () => {
    const thread42 = INITIAL_THREADS.find((t) => t.id === 'th-42');
    expect(thread42).toBeDefined();

    const tree = buildRedditCommentTree(thread42!, INITIAL_MAIL_HOLDS);
    expect(tree.roots.map((r) => r.post.seq)).toEqual([1]);

    const root = tree.roots[0]!;
    expect(root.descendantCount).toBe(6);
    expect(root.children.map((c) => c.post.seq)).toEqual([2]);

    const node2 = root.children[0]!;
    expect(node2.children.map((c) => c.post.seq)).toEqual([3, 6]);

    const branch3 = node2.children[0]!;
    const branch6 = node2.children[1]!;

    // Older resolved sub-branch collapses by default while the active branch with pending hold stays open.
    expect(branch3.subtreeMaxSeq).toBe(5);
    expect(branch3.subtreeHasPendingHold).toBe(false);
    expect(branch3.defaultCollapsed).toBe(true);

    expect(branch6.subtreeMaxSeq).toBe(7);
    expect(branch6.subtreeHasPendingHold).toBe(true);
    expect(branch6.defaultCollapsed).toBe(false);
    const node7 = branch6.children[0]!;
    expect(node7.post.seq).toBe(7);
    expect(node7.holds.some((h) => h.id === 'hold-42-01' && h.status === 'pending')).toBe(
      true,
    );
  });

  it('computes ancestor chain for jump expansion without cycles', () => {
    const thread42 = INITIAL_THREADS.find((t) => t.id === 'th-42')!;
    const tree = buildRedditCommentTree(thread42, INITIAL_MAIL_HOLDS);
    expect(ancestorSeqsOf(tree.parentBySeq, 5)).toEqual([4, 3, 2, 1]);
    expect(ancestorSeqsOf(tree.parentBySeq, 7)).toEqual([6, 2, 1]);
    expect(ancestorSeqsOf(tree.parentBySeq, 1)).toEqual([]);
  });

  it('computes responsive depth limits and paginates deep reply chains symmetrically', () => {
    expect(maxRelativeDepthForWidth(375)).toBe(3);
    expect(maxRelativeDepthForWidth(390)).toBe(3);
    expect(maxRelativeDepthForWidth(519)).toBe(3);
    expect(maxRelativeDepthForWidth(520)).toBe(4);
    expect(maxRelativeDepthForWidth(779)).toBe(4);
    expect(maxRelativeDepthForWidth(780)).toBe(6);
    expect(maxRelativeDepthForWidth(1280)).toBe(6);

    // 10-deep linear chain: 1 -> 2 -> ... -> 10
    const parentBySeq = new Map<number, number | null>();
    for (let seq = 1; seq <= 10; seq++) {
      parentBySeq.set(seq, seq === 1 ? null : seq - 1);
    }

    // Page 1 (focus = null) shows #1..#4 (depths 0..3)
    expect(isSeqVisibleInPage(parentBySeq, null, 1, 3)).toBe(true);
    expect(isSeqVisibleInPage(parentBySeq, null, 4, 3)).toBe(true);
    expect(isSeqVisibleInPage(parentBySeq, null, 5, 3)).toBe(false);

    // Page 2 (focus = 4) shows #4..#7
    expect(isSeqVisibleInPage(parentBySeq, 4, 3, 3)).toBe(false);
    expect(isSeqVisibleInPage(parentBySeq, 4, 4, 3)).toBe(true);
    expect(isSeqVisibleInPage(parentBySeq, 4, 7, 3)).toBe(true);
    expect(isSeqVisibleInPage(parentBySeq, 4, 8, 3)).toBe(false);

    // Page 3 (focus = 7) shows #7..#10
    expect(isSeqVisibleInPage(parentBySeq, 7, 7, 3)).toBe(true);
    expect(isSeqVisibleInPage(parentBySeq, 7, 10, 3)).toBe(true);

    // pageRootForSeq maps targets to the exact focus root
    expect(pageRootForSeq(parentBySeq, 1, 3)).toBeNull();
    expect(pageRootForSeq(parentBySeq, 4, 3)).toBeNull();
    expect(pageRootForSeq(parentBySeq, 5, 3)).toBe(4);
    expect(pageRootForSeq(parentBySeq, 6, 3)).toBe(4);
    expect(pageRootForSeq(parentBySeq, 7, 3)).toBe(7);
    expect(pageRootForSeq(parentBySeq, 9, 3)).toBe(7);
    expect(pageRootForSeq(parentBySeq, 10, 3)).toBe(10);

    // previousLevelSeqForFocus steps back symmetrically by maxRelativeDepth
    expect(previousLevelSeqForFocus(parentBySeq, null, 3)).toBeNull();
    expect(previousLevelSeqForFocus(parentBySeq, 4, 3)).toBeNull();
    expect(previousLevelSeqForFocus(parentBySeq, 7, 3)).toBe(4);
    expect(previousLevelSeqForFocus(parentBySeq, 10, 3)).toBe(7);

    // latestPageRootForThread jumps to the full last page containing maxSeq
    expect(latestPageRootForThread(parentBySeq, 1, 3)).toBeNull();
    expect(latestPageRootForThread(parentBySeq, 4, 3)).toBeNull();
    expect(latestPageRootForThread(parentBySeq, 5, 3)).toBe(4);
    expect(latestPageRootForThread(parentBySeq, 7, 3)).toBe(4);
    expect(latestPageRootForThread(parentBySeq, 8, 3)).toBe(7);
    expect(latestPageRootForThread(parentBySeq, 10, 3)).toBe(7);
    expect(latestPageRootForThread(parentBySeq, 0, 3)).toBeNull();

    // relativeDepthInPage returns 0-based indentation depth within the focused page
    expect(relativeDepthInPage(parentBySeq, null, null, 3)).toBe(0);
    expect(relativeDepthInPage(parentBySeq, null, 1, 3)).toBe(0);
    expect(relativeDepthInPage(parentBySeq, null, 3, 3)).toBe(2);
    expect(relativeDepthInPage(parentBySeq, null, 5, 3)).toBe(3);
    expect(relativeDepthInPage(parentBySeq, 4, 4, 3)).toBe(0);
    expect(relativeDepthInPage(parentBySeq, 4, 6, 3)).toBe(2);
    expect(relativeDepthInPage(parentBySeq, 4, 7, 3)).toBe(3);
    expect(relativeDepthInPage(parentBySeq, 4, 2, 3)).toBe(0);
  });
});
