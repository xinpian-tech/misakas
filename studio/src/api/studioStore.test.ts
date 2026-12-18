import { describe, expect, it } from 'vitest';
import {
  INITIAL_FILES_BY_THREAD,
  INITIAL_IDENTITIES,
  INITIAL_MAIL_HOLDS,
  INITIAL_PROJECTS,
  INITIAL_SITES,
  INITIAL_THREADS,
  INITIAL_USER_PINNED_THREADS,
  INITIAL_USER_THREAD_DIRS,
  INITIAL_USER_VIRTUAL_DIRS,
  INITIAL_WIKI_BY_PROJECT,
} from './demoData';
import {
  assignThreadToVirtualDirHelper,
  buildCreatePostWirePayloadHelper,
  buildCreateThreadWirePayloadHelper,
  canManageProjectHelper,
  canPinProjectThreadHelper,
  canViewProjectHelper,
  deleteThreadDraftHelper,
  deleteVirtualDirHelper,
  getSameSiteShareTargetsHelper,
  getThreadAccessHelper,
  getThreadWorkspaceSlugHelper,
  isThreadUserPinnedHelper,
  isVirtualDirDescendantHelper,
  mergeThreadPreservingLiveRuns,
  moveVirtualDirHelper,
  resolveSelectedRunHelper,
  toggleUserPinnedListHelper,
  updateVirtualDirStyleHelper,
  upsertThreadDraftHelper,
} from './studioStore';
import { prettifyComposerText } from '../lib/identityPrettifier';
import { computeWakePlan, extractMentions, parseIdentityAddress } from './wakePlan';

function requireItem<T>(item: T | undefined, label: string): T {
  if (item === undefined) {
    throw new Error(`Missing test fixture: ${label}`);
  }
  return item;
}

describe('demoData integrity', () => {
  it('provides the 4 federated sites and 8 identities', () => {
    expect(INITIAL_SITES.map((s) => s.id)).toEqual(['laptop', 'idc', 'eu-gpu', 'tokyo-lab']);
    expect(INITIAL_IDENTITIES.map((i) => i.address)).toEqual([
      'alice@laptop',
      'bob@laptop',
      'carol@idc',
      'dave@eu-gpu',
      'codex-5.3@laptop',
      'claude-opus@idc',
      'gemini-pro@eu-gpu',
      'qwen-coder@laptop',
    ]);
  });

  it('provides the 3 projects and 6 threads with expected invariants', () => {
    expect(INITIAL_PROJECTS.map((p) => p.id)).toEqual(['proj-axi', 'proj-fed', 'proj-sec']);
    expect(INITIAL_THREADS.map((t) => t.id)).toEqual([
      'th-42',
      'th-41',
      'th-19',
      'th-44',
      'th-37',
      'th-39',
    ]);

    const th42 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-42'),
      'th-42',
    );
    const th42Posts = th42.items.filter((i) => i.type === 'post');
    expect(th42Posts.length).toBeGreaterThanOrEqual(7);
    const post6 = requireItem(
      th42Posts.find((p) => p.seq === 6),
      'th-42 post #6',
    );
    expect(post6.inReplyTo).toBe(2);

    const th41 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-41'),
      'th-41',
    );
    expect(
      th41.participants.some((p) => p.triggerPolicy === 'auto'),
    ).toBe(true);

    const th19 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-19'),
      'th-19',
    );
    expect(th19.status).toBe('closed');

    const th44 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-44'),
      'th-44',
    );
    const th37 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-37'),
      'th-37',
    );
    expect(th44.projectId).toBeNull();
    expect(th37.projectId).toBeNull();

    const th39 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-39'),
      'th-39',
    );
    expect(th39.projectId).toBe('proj-sec');

    const th42Files = requireItem(INITIAL_FILES_BY_THREAD['th-42'], 'th-42 files').map(
      (f) => f.path,
    );
    expect(th42Files).toContain('rtl/cache_ctrl.sv');
    expect(th42Files).toContain('patches/fix_axi_backpressure.diff');
    expect(th42Files).toContain('tb/axi_stress_tb.py');
    expect(th42Files).toContain('README.md');
  });
});

describe('extractMentions', () => {
  it('matches full @name@site and shorthand @name mentions and deduplicates', () => {
    const result = extractMentions(
      'Hey @codex-5.3@laptop, please coordinate with @claude-opus and @codex-5.3.',
      INITIAL_IDENTITIES,
    );
    expect(result).toEqual(['codex-5.3@laptop', 'claude-opus@idc']);
  });

  it('handles surrounding punctuation safely without false positives', () => {
    const result = extractMentions(
      '(@alice), check with @bob. Also ignore @alice@other-site, @alice.foo, and email user@carol@idc.',
      INITIAL_IDENTITIES,
    );
    expect(result).toEqual(['alice@laptop', 'bob@laptop']);
  });

  it('ignores mentions inside inline code and fenced code blocks', () => {
    const text = [
      'Ping `@alice@laptop` in inline code.',
      '```ts',
      'const who = "@bob@laptop @qwen-coder";',
      '```',
      'Real ping for @gemini-pro@eu-gpu!',
    ].join('\n');
    expect(extractMentions(text, INITIAL_IDENTITIES)).toEqual(['gemini-pro@eu-gpu']);
  });

  it('matches longest identity names first when one name is a prefix of another', () => {
    const identities = [
      ...INITIAL_IDENTITIES,
      {
        address: 'codex@laptop',
        name: 'codex',
        site: 'laptop',
        kind: 'agent' as const,
        displayName: 'Codex Base',
        role: 'Base agent',
        status: 'online' as const,
      },
    ];
    expect(extractMentions('Ask @codex-5.3 and @codex', identities)).toEqual([
      'codex-5.3@laptop',
      'codex@laptop',
    ]);
  });
});

describe('computeWakePlan', () => {
  const th42 = requireItem(
    INITIAL_THREADS.find((t) => t.id === 'th-42'),
    'th-42',
  );

  it('wakes free-policy agents and subscribed humans while excluding authorAddress', () => {
    // In th-42: alice@laptop (sub), bob@laptop (unsub), carol@idc (sub),
    // codex-5.3@laptop (mention), claude-opus@idc (free), qwen-coder@laptop (mention)
    const plan = computeWakePlan(th42, 'Status update without mentions', 'alice@laptop', INITIAL_IDENTITIES);

    expect(plan.agents).toEqual([
      { address: 'claude-opus@idc', reason: 'auto-subscribe', skipped: false },
    ]);
    // alice@laptop is author -> MUST be excluded even though subscribed
    expect(plan.humans).toEqual([
      { address: 'carol@idc', reason: 'subscriber', skipped: false },
    ]);
  });

  it('includes explicitly mentioned mention-only agents and mentioned humans without duplicating free subscribers', () => {
    const plan = computeWakePlan(
      th42,
      '@alice @codex-5.3 @bob@laptop @claude-opus@idc please review',
      'alice@laptop',
      INITIAL_IDENTITIES,
    );

    expect(plan.agents).toEqual([
      { address: 'codex-5.3@laptop', reason: 'mention', skipped: false },
      { address: 'claude-opus@idc', reason: 'mention', skipped: false },
    ]);
    // alice@laptop excluded even when self-mentioned; bob@laptop included via mention; carol@idc via subscriber
    expect(plan.humans).toEqual([
      { address: 'bob@laptop', reason: 'mention', skipped: false },
      { address: 'carol@idc', reason: 'subscriber', skipped: false },
    ]);
  });

  it('marks skipped targets according to skippedMap', () => {
    const plan = computeWakePlan(
      th42,
      '@codex-5.3@laptop @bob@laptop check this',
      'alice@laptop',
      INITIAL_IDENTITIES,
      {
        'claude-opus@idc': true,
        'carol@idc': true,
      },
    );

    expect(plan.agents).toEqual([
      { address: 'codex-5.3@laptop', reason: 'mention', skipped: false },
      { address: 'claude-opus@idc', reason: 'auto-subscribe', skipped: true },
    ]);
    expect(plan.humans).toEqual([
      { address: 'bob@laptop', reason: 'mention', skipped: false },
      { address: 'carol@idc', reason: 'subscriber', skipped: true },
    ]);
  });

  it('wakes all subscribed mention-policy agents when replying while keeping auto/mention reasons and skip flags', () => {
    const plan = computeWakePlan(
      th42,
      '@codex-5.3@laptop replying here',
      'alice@laptop',
      INITIAL_IDENTITIES,
      { 'qwen-coder@laptop': true },
      { isReply: true },
    );

    expect(plan.agents).toEqual([
      { address: 'codex-5.3@laptop', reason: 'mention', skipped: false },
      { address: 'claude-opus@idc', reason: 'auto-subscribe', skipped: false },
      { address: 'qwen-coder@laptop', reason: 'thread-reply', skipped: true },
    ]);
  });
});

describe('project & thread access helpers', () => {
  const projAxi = requireItem(
    INITIAL_PROJECTS.find((p) => p.id === 'proj-axi'),
    'proj-axi',
  );
  const projSec = requireItem(
    INITIAL_PROJECTS.find((p) => p.id === 'proj-sec'),
    'proj-sec',
  );
  const th42 = requireItem(
    INITIAL_THREADS.find((t) => t.id === 'th-42'),
    'th-42',
  );
  const th39 = requireItem(
    INITIAL_THREADS.find((t) => t.id === 'th-39'),
    'th-39',
  );
  const th44 = requireItem(
    INITIAL_THREADS.find((t) => t.id === 'th-44'),
    'th-44',
  );

  it('enforces project view and creator management permissions', () => {
    expect(canViewProjectHelper(projAxi, 'alice@laptop')).toBe(true);
    expect(canManageProjectHelper(projAxi, 'alice@laptop')).toBe(true);

    expect(canViewProjectHelper(projAxi, 'bob@laptop')).toBe(true);
    expect(canManageProjectHelper(projAxi, 'bob@laptop')).toBe(false);

    expect(canViewProjectHelper(projAxi, 'carol@idc')).toBe(true);
    expect(canManageProjectHelper(projAxi, 'carol@idc')).toBe(false);

    expect(canViewProjectHelper(projAxi, 'dave@eu-gpu')).toBe(false);
  });

  it('hides private security project proj-sec and thread th-39 from alice@laptop while granting carol@idc creator access', () => {
    expect(canViewProjectHelper(projSec, 'alice@laptop')).toBe(false);
    expect(canManageProjectHelper(projSec, 'alice@laptop')).toBe(false);

    expect(canViewProjectHelper(projSec, 'carol@idc')).toBe(true);
    expect(canManageProjectHelper(projSec, 'carol@idc')).toBe(true);

    expect(getThreadAccessHelper(th39, projSec, 'alice@laptop')).toEqual({
      canRead: false,
      canTalk: false,
      roleLabel: 'No access',
      isCreator: false,
      project: projSec,
    });

    expect(getThreadAccessHelper(th39, projSec, 'carol@idc')).toEqual({
      canRead: true,
      canTalk: true,
      roleLabel: 'Creator',
      isCreator: true,
      project: projSec,
    });

    expect(getThreadAccessHelper(th39, projSec, 'dave@eu-gpu')).toEqual({
      canRead: true,
      canTalk: true,
      roleLabel: 'Member · Talk',
      isCreator: false,
      project: projSec,
    });

    expect(getThreadAccessHelper(th39, projSec, 'bob@laptop')).toEqual({
      canRead: true,
      canTalk: false,
      roleLabel: 'Member · Read-only',
      isCreator: false,
      project: projSec,
    });
  });

  it('computes read, talk, creator, and direct-thread access via getThreadAccessHelper', () => {
    expect(getThreadAccessHelper(th42, projAxi, 'alice@laptop')).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Creator',
      isCreator: true,
    });
    expect(getThreadAccessHelper(th42, projAxi, 'bob@laptop')).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Member · Talk',
      isCreator: false,
    });
    expect(getThreadAccessHelper(th42, projAxi, 'carol@idc')).toMatchObject({
      canRead: true,
      canTalk: false,
      roleLabel: 'Member · Read-only',
      isCreator: false,
    });
    expect(getThreadAccessHelper(th42, projAxi, 'dave@eu-gpu')).toMatchObject({
      canRead: false,
      canTalk: false,
      roleLabel: 'No access',
      isCreator: false,
    });

    // Direct thread (projectId: null) — strictly private to starter, explicit participants, or site admin
    expect(getThreadAccessHelper(th44, null, 'alice@laptop')).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Creator',
      isCreator: true,
      project: null,
    });
    expect(getThreadAccessHelper(th44, null, 'bob@laptop')).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Member · Talk',
      isCreator: false,
      project: null,
    });
    expect(getThreadAccessHelper(th44, null, 'dave@eu-gpu')).toMatchObject({
      canRead: false,
      canTalk: false,
      roleLabel: 'No access',
      isCreator: false,
      project: null,
    });

    // Mentioning a non-participant in a private unassigned thread must NOT grant read access
    const mentionedNonParticipantThread = {
      ...th44,
      participants: [{ address: 'alice@laptop', subscribed: true }],
      items: th44.items.map((item) =>
        item.type === 'post' && item.seq === 1
          ? { ...item, mentions: [...item.mentions, 'dave@eu-gpu'] }
          : item,
      ),
    };
    expect(getThreadAccessHelper(mentionedNonParticipantThread, null, 'dave@eu-gpu')).toMatchObject({
      canRead: false,
      canTalk: false,
      roleLabel: 'No access',
      isCreator: false,
      project: null,
    });

    // isSiteAdmin override grants admin access across private projects and unassigned threads
    expect(canViewProjectHelper(projSec, 'dave@eu-gpu', true)).toBe(true);
    expect(canManageProjectHelper(projSec, 'dave@eu-gpu', true)).toBe(true);
    expect(getThreadAccessHelper(th39, projSec, 'alice@laptop', true)).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Admin',
    });
    expect(getThreadAccessHelper(mentionedNonParticipantThread, null, 'dave@eu-gpu', true)).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Admin',
    });
  });

  it('normalizes thread workspace slugs safely', () => {
    expect(getThreadWorkspaceSlugHelper(th42)).toBe('th-42');
    expect(
      getThreadWorkspaceSlugHelper({
        ...th42,
        id: 'thread.01j9k2@laptop',
      }),
    ).toBe('thread.01j9k2_at_laptop');
  });

  it('grants Admin project management, talk access, wiki fixtures, pinned threads, and pending mail holds', () => {
    const projFed = requireItem(
      INITIAL_PROJECTS.find((p) => p.id === 'proj-fed'),
      'proj-fed',
    );
    const th41 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-41'),
      'th-41',
    );

    expect(canManageProjectHelper(projFed, 'alice@laptop')).toBe(true);
    expect(canViewProjectHelper(projFed, 'alice@laptop')).toBe(true);
    expect(getThreadAccessHelper(th41, projFed, 'alice@laptop')).toMatchObject({
      canRead: true,
      canTalk: true,
      roleLabel: 'Admin',
      isCreator: false,
      project: projFed,
    });

    expect(th42.pinned).toBe(true);
    expect(th41.pinned).toBe(true);
    expect((INITIAL_WIKI_BY_PROJECT['proj-axi'] ?? []).length).toBeGreaterThan(0);
    expect((INITIAL_WIKI_BY_PROJECT['proj-fed'] ?? []).length).toBeGreaterThan(0);
    expect(INITIAL_MAIL_HOLDS.some((h) => h.threadId === 'th-42' && h.status === 'pending')).toBe(
      true,
    );
    expect(INITIAL_MAIL_HOLDS.some((h) => h.threadId === 'th-41' && h.status === 'pending')).toBe(
      true,
    );
  });

  it('decouples project pinning from per-user left-sidebar pinning', () => {
    const projAxi = requireItem(
      INITIAL_PROJECTS.find((p) => p.id === 'proj-axi'),
      'proj-axi',
    );
    const projFed = requireItem(
      INITIAL_PROJECTS.find((p) => p.id === 'proj-fed'),
      'proj-fed',
    );
    const th42 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-42'),
      'th-42',
    );
    const th41 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-41'),
      'th-41',
    );
    const th44 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-44'),
      'th-44',
    );

    // Project pinning only applies inside projects and only for Creator / Admin
    expect(canPinProjectThreadHelper(th42, projAxi, 'alice@laptop')).toBe(true);
    expect(canPinProjectThreadHelper(th42, projAxi, 'bob@laptop')).toBe(false);
    expect(canPinProjectThreadHelper(th42, projAxi, 'carol@idc')).toBe(false);
    expect(canPinProjectThreadHelper(th41, projFed, 'alice@laptop')).toBe(true);
    expect(canPinProjectThreadHelper(th44, null, 'alice@laptop')).toBe(false);

    // Personal left-sidebar pins are per-user and independent of project-level thread.pinned
    expect(isThreadUserPinnedHelper(INITIAL_USER_PINNED_THREADS, 'alice@laptop', 'th-44')).toBe(
      true,
    );
    expect(isThreadUserPinnedHelper(INITIAL_USER_PINNED_THREADS, 'alice@laptop', 'th-42')).toBe(
      false,
    );
    expect(isThreadUserPinnedHelper(INITIAL_USER_PINNED_THREADS, 'alice@laptop', 'th-41')).toBe(
      false,
    );
    expect(isThreadUserPinnedHelper(INITIAL_USER_PINNED_THREADS, 'bob@laptop', 'th-37')).toBe(true);

    const afterPin = toggleUserPinnedListHelper(INITIAL_USER_PINNED_THREADS['alice@laptop'] ?? [], 'th-19');
    expect(afterPin).toEqual(['th-19', 'th-44']);
    const afterUnpin = toggleUserPinnedListHelper(afterPin, 'th-44');
    expect(afterUnpin).toEqual(['th-19']);
  });

  it('resolves selected agent run with explicit, active-running, latest, and empty fallbacks', () => {
    const th42 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-42'),
      'th-42',
    );
    const th41 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-41'),
      'th-41',
    );
    const th19 = requireItem(
      INITIAL_THREADS.find((t) => t.id === 'th-19'),
      'th-19',
    );

    // Explicit runId selects the exact matching run
    expect(resolveSelectedRunHelper(th42, 'r-101')?.runId).toBe('r-101');
    // Unset or stale runId prefers the latest running run in th-42 (r-103)
    expect(resolveSelectedRunHelper(th42, null)?.runId).toBe('r-103');
    expect(resolveSelectedRunHelper(th42, 'missing-run')?.runId).toBe('r-103');

    // When no runs are currently running, falls back to the latest run
    expect(resolveSelectedRunHelper(th41, null)?.runId).toBe('r-201');
    // When a thread has no runs at all, returns null
    expect(resolveSelectedRunHelper(th19, null)).toBeNull();
  });

  it('manages per-user virtual directories: move threads, nest/promote dirs, reject cycles, and reparent on delete', () => {
    const aliceDirs = INITIAL_USER_VIRTUAL_DIRS['alice@laptop'] ?? [];
    const aliceMap = INITIAL_USER_THREAD_DIRS['alice@laptop'] ?? {};

    // Assign unfiled thread th-37 into vdir-alice-hw, and unassign th-42 back to root
    const withTh37 = assignThreadToVirtualDirHelper(aliceMap, 'th-37', 'vdir-alice-hw');
    expect(withTh37['th-37']).toBe('vdir-alice-hw');
    const backToRoot = assignThreadToVirtualDirHelper(withTh37, 'th-42', null);
    expect(backToRoot['th-42']).toBeUndefined();

    // Nest vdir-alice-arch under vdir-alice-hw
    const nestedDirs = moveVirtualDirHelper(aliceDirs, 'vdir-alice-arch', 'vdir-alice-hw');
    expect(nestedDirs.find((d) => d.id === 'vdir-alice-arch')?.parentId).toBe('vdir-alice-hw');
    expect(isVirtualDirDescendantHelper(nestedDirs, 'vdir-alice-arch', 'vdir-alice-hw')).toBe(true);

    // Reject cycles (moving parent into self or descendant)
    const selfCycle = moveVirtualDirHelper(nestedDirs, 'vdir-alice-hw', 'vdir-alice-hw');
    expect(selfCycle.find((d) => d.id === 'vdir-alice-hw')?.parentId).toBeNull();
    const descendantCycle = moveVirtualDirHelper(nestedDirs, 'vdir-alice-hw', 'vdir-alice-arch');
    expect(descendantCycle.find((d) => d.id === 'vdir-alice-hw')?.parentId).toBeNull();

    // Deleting nested parent reparents its threads & child folders to its parent cleanly
    const withSubchild = [
      ...nestedDirs,
      { id: 'vdir-leaf', name: 'Leaf', parentId: 'vdir-alice-arch', collapsed: false },
    ];
    const mapWithNested = { ...withTh37, 'th-37': 'vdir-alice-arch' };
    const afterDelete = deleteVirtualDirHelper(withSubchild, mapWithNested, 'vdir-alice-arch');
    expect(afterDelete.dirs.some((d) => d.id === 'vdir-alice-arch')).toBe(false);
    expect(afterDelete.dirs.find((d) => d.id === 'vdir-leaf')?.parentId).toBe('vdir-alice-hw');
    expect(afterDelete.threadDirMap['th-37']).toBe('vdir-alice-hw');
    expect(afterDelete.threadDirMap['th-19']).toBe('vdir-alice-hw');

    // Deleting a root folder unfiles its direct threads without losing them
    const afterRootDelete = deleteVirtualDirHelper(
      afterDelete.dirs,
      afterDelete.threadDirMap,
      'vdir-alice-hw',
    );
    expect(afterRootDelete.dirs.find((d) => d.id === 'vdir-leaf')?.parentId).toBeNull();
    expect(afterRootDelete.threadDirMap['th-42']).toBeUndefined();
    expect(afterRootDelete.threadDirMap['th-37']).toBeUndefined();
  });

  it('updates virtual directory icon and color cleanly with reset support', () => {
    const aliceDirs = INITIAL_USER_VIRTUAL_DIRS['alice@laptop'] ?? [];
    const withIcon = updateVirtualDirStyleHelper(aliceDirs, 'vdir-alice-hw', {
      icon: 'flame',
      color: '#ef4444',
    });
    const updatedHw = requireItem(
      withIcon.find((d) => d.id === 'vdir-alice-hw'),
      'vdir-alice-hw updated',
    );
    expect(updatedHw.icon).toBe('flame');
    expect(updatedHw.color).toBe('#ef4444');
    // Unrelated directory stays untouched
    expect(withIcon.find((d) => d.id === 'vdir-alice-arch')?.icon).toBe('archive');

    // Passing color: null resets color back to default (undefined) while keeping icon
    const clearedColor = updateVirtualDirStyleHelper(withIcon, 'vdir-alice-hw', { color: null });
    const resetHw = requireItem(
      clearedColor.find((d) => d.id === 'vdir-alice-hw'),
      'vdir-alice-hw cleared color',
    );
    expect(resetHw.icon).toBe('flame');
    expect(resetHw.color).toBeUndefined();
  });

  it('manages per-user new-thread drafts: prepend new, update & move existing to top, and delete', () => {
    const first = {
      id: 'draft-1',
      title: 'Draft One',
      prompt: 'Prompt one',
      projectId: 'proj-axi',
      summaryAgent: null,
      updatedAt: '10:00:00',
    };
    const second = {
      id: 'draft-2',
      title: 'Draft Two',
      prompt: 'Prompt two',
      projectId: 'proj-fed',
      summaryAgent: 'codex-5.3@laptop',
      updatedAt: '10:05:00',
    };

    const list1 = upsertThreadDraftHelper([], first);
    const list2 = upsertThreadDraftHelper(list1, second);
    expect(list2.map((d) => d.id)).toEqual(['draft-2', 'draft-1']);

    const updatedFirst = { ...first, title: 'Draft One Edited', updatedAt: '10:10:00' };
    const list3 = upsertThreadDraftHelper(list2, updatedFirst);
    expect(list3.map((d) => d.id)).toEqual(['draft-1', 'draft-2']);
    expect(list3[0]?.title).toBe('Draft One Edited');

    const afterDelete = deleteThreadDraftHelper(list3, 'draft-1');
    expect(afterDelete.map((d) => d.id)).toEqual(['draft-2']);
  });
});

describe('parseIdentityAddress, ~uuid mentions, and same-site sharing', () => {
  const bobUuid = '550e8400-e29b-41d4-a716-446655440000';
  const bobOtherUuid = '99999999-e29b-41d4-a716-446655440000';
  const aliceUuid = '11111111-e29b-41d4-a716-446655440001';
  const timUuid = '22222222-e29b-41d4-a716-446655440002';

  const federatedIdentities = [
    {
      address: `bob@us-site-03~${bobUuid}`,
      name: 'bob',
      site: 'us-site-03',
      kind: 'human' as const,
      displayName: 'Bob',
      role: 'Engineer',
      status: 'online' as const,
    },
    {
      address: `alice@us-site-03~${aliceUuid}`,
      name: 'alice',
      site: 'us-site-03',
      kind: 'human' as const,
      displayName: 'Alice',
      role: 'Architect',
      status: 'online' as const,
    },
    {
      address: `tim@us-site-02~${timUuid}`,
      name: 'tim',
      site: 'us-site-02',
      kind: 'human' as const,
      displayName: 'Tim',
      role: 'Partner Engineer',
      status: 'online' as const,
    },
    {
      address: 'codex-5.3@us-site-03',
      name: 'codex-5.3',
      site: 'us-site-03',
      kind: 'agent' as const,
      displayName: 'Codex 5.3',
      role: 'Code agent',
      status: 'online' as const,
    },
  ];

  it('parses v2 <name>@<site>~<id>, legacy v1 <name>~<uuid>@<site>, and <name>@<site> addresses cleanly', () => {
    expect(parseIdentityAddress(`bob@us-site-03~${bobUuid}`)).toEqual({
      canonical: `bob@us-site-03~${bobUuid}`,
      name: 'bob',
      uuid: bobUuid,
      site: 'us-site-03',
      shortAtSite: 'bob@us-site-03',
    });

    expect(parseIdentityAddress(`@alice@us-site-03~${aliceUuid}`)).toEqual({
      canonical: `alice@us-site-03~${aliceUuid}`,
      name: 'alice',
      uuid: aliceUuid,
      site: 'us-site-03',
      shortAtSite: 'alice@us-site-03',
    });

    // Legacy v1 fallback
    expect(parseIdentityAddress(`bob~${bobUuid}@us-site-03`)).toEqual({
      canonical: `bob~${bobUuid}@us-site-03`,
      name: 'bob',
      uuid: bobUuid,
      site: 'us-site-03',
      shortAtSite: 'bob@us-site-03',
    });

    expect(parseIdentityAddress('bob@us-site-03')).toEqual({
      canonical: 'bob@us-site-03',
      name: 'bob',
      uuid: null,
      site: 'us-site-03',
      shortAtSite: 'bob@us-site-03',
    });
  });

  it('extracts v2 @name@site~<id> mentions and supports short/bare fallback', () => {
    const exact = extractMentions(
      `Check @bob@us-site-03~${bobUuid} and @codex-5.3@us-site-03.`,
      federatedIdentities,
    );
    expect(exact).toEqual([`bob@us-site-03~${bobUuid}`, 'codex-5.3@us-site-03']);

    // Unknown ~id must not falsely match @bob
    const unknownUuid = extractMentions(
      `Ignore @bob@us-site-03~${bobOtherUuid} but ping @alice@us-site-03 and @tim.`,
      federatedIdentities,
    );
    expect(unknownUuid).toEqual([
      `alice@us-site-03~${aliceUuid}`,
      `tim@us-site-02~${timUuid}`,
    ]);

    // Disambiguates colliding shortAtSite identities by exact ~id
    const colliding = [
      ...federatedIdentities,
      {
        address: `bob@us-site-03~${bobOtherUuid}`,
        name: 'bob',
        site: 'us-site-03',
        kind: 'human' as const,
        displayName: 'Bob Two',
        role: 'Verifier',
        status: 'online' as const,
      },
    ];
    expect(extractMentions(`Ping @bob@us-site-03~${bobOtherUuid}`, colliding)).toEqual([
      `bob@us-site-03~${bobOtherUuid}`,
    ]);
  });

  it('restricts same-site resource share targets to humans on the exact same site', () => {
    const bobTargets = getSameSiteShareTargetsHelper(
      federatedIdentities,
      `bob@us-site-03~${bobUuid}`,
    );
    expect(bobTargets.map((t) => t.address)).toEqual([`alice@us-site-03~${aliceUuid}`]);

    // Tim on us-site-02 has no other humans on us-site-02
    const timTargets = getSameSiteShareTargetsHelper(
      federatedIdentities,
      `tim@us-site-02~${timUuid}`,
    );
    expect(timTargets).toEqual([]);

    // Works cleanly with demoData identities
    const aliceDemoTargets = getSameSiteShareTargetsHelper(INITIAL_IDENTITIES, 'alice@laptop');
    expect(aliceDemoTargets.map((t) => t.address)).toEqual(['bob@laptop']);
  });

  it('prevents stale queued post responses from regressing claimed/running deliveryStage and preserves rawFrames', () => {
    const baseThread = requireItem(INITIAL_THREADS[0], 'th-42');
    const liveRun = {
      type: 'run' as const,
      id: 'run-live',
      runId: 'r-live',
      turnId: 'turn-live',
      attemptId: 'att-live',
      agent: 'agy-relay@local~1111',
      triggeredBySeq: 99,
      status: 'running' as const,
      deliveryStage: 'running' as const,
      turnStatus: 'running',
      workerId: 'local-agy',
      harness: 'agy',
      lastCheckpointSeq: 2,
      lastFrameSeq: 2,
      claimedAt: '2026-12-17T10:00:00.010Z',
      startedAt: '2026-12-17T10:00:00.000Z',
      duration: '5s',
      summary: 'Running',
      events: [],
      rawFrames: [
        { frameSeq: 1, rawJson: '{"event":"init"}', createdAt: '2026-12-17T10:00:05.000Z' },
        { frameSeq: 2, rawJson: '{"event":"step_update"}', createdAt: '2026-12-17T10:00:05.200Z' },
      ],
    };
    const staleServerRun = {
      type: 'run' as const,
      id: 'run-live',
      runId: 'r-live',
      turnId: 'turn-live',
      agent: 'agy-relay@local~1111',
      triggeredBySeq: 99,
      status: 'running' as const,
      deliveryStage: 'queued' as const,
      startedAt: '2026-12-17T10:00:00.000Z',
      duration: '0s',
      summary: 'Running',
      events: [],
    };

    const merged = mergeThreadPreservingLiveRuns(
      { ...baseThread, items: [liveRun] },
      { ...baseThread, items: [staleServerRun] },
    );
    const mergedRun = merged.items[0];
    expect(mergedRun?.type).toBe('run');
    if (mergedRun?.type === 'run') {
      expect(mergedRun.deliveryStage).toBe('running');
      expect(mergedRun.turnStatus).toBe('running');
      expect(mergedRun.workerId).toBe('local-agy');
      expect(mergedRun.rawFrames).toHaveLength(2);
      expect(mergedRun.lastFrameSeq).toBe(2);
    }
  });

  it('canonicalizes @name@site mentions on wire payloads for submitPost and createThread while keeping drafts pretty', () => {
    const agyUuid = '11111111-1111-4111-8111-111111111111';
    const bobUuid = '22222222-2222-4222-8222-222222222222';
    const archivedUuid = '33333333-3333-4333-8333-333333333333';
    const wireIdentities = [
      {
        address: `agy-delta-302@local~${agyUuid}`,
        name: 'agy-delta-302',
        site: 'local',
        kind: 'agent' as const,
        displayName: 'Agy Delta 302',
        role: 'Agent',
        status: 'online' as const,
        archived: false,
      },
      {
        address: `bob@local~${bobUuid}`,
        name: 'bob',
        site: 'local',
        kind: 'human' as const,
        displayName: 'Bob',
        role: 'Reviewer',
        status: 'online' as const,
      },
      {
        address: `legacy@local~${archivedUuid}`,
        name: 'legacy',
        site: 'local',
        kind: 'agent' as const,
        displayName: 'Legacy',
        role: 'Agent',
        status: 'archived' as const,
      },
    ];

    // Composer draft stays visually pretty without ~<uuid>
    const prettyDraft = prettifyComposerText(
      `Hi @agy-delta-302@local~${agyUuid}, check user@example.com and \`@agy-delta-302@local\``,
    );
    expect(prettyDraft).toBe('Hi @agy-delta-302@local, check user@example.com and `@agy-delta-302@local`');

    const postWire = buildCreatePostWirePayloadHelper(
      {
        body: [
          prettyDraft,
          `Already canonical @bob@local~${bobUuid} and archived @legacy@local.`,
          '~~~bash',
          '@agy-delta-302@local',
          '~~~',
        ].join('\n'),
        inReplyTo: 1,
        attachments: [],
        skippedTargets: [],
      },
      wireIdentities,
    );
    expect(postWire.body).toBe(
      [
        `Hi @agy-delta-302@local~${agyUuid}, check user@example.com and \`@agy-delta-302@local\``,
        `Already canonical @bob@local~${bobUuid} and archived @legacy@local.`,
        '~~~bash',
        '@agy-delta-302@local',
        '~~~',
      ].join('\n'),
    );

    const threadWire = buildCreateThreadWirePayloadHelper(
      {
        title: 'Check @agy-delta-302@local',
        prompt: 'Please review @AGY-DELTA-302@LOCAL and `@bob@local`, mail user@example.com.',
        projectId: null,
        summaryAgent: null,
      },
      wireIdentities,
    );
    expect(threadWire.title).toBe('Check @agy-delta-302@local');
    expect(threadWire.prompt).toBe(
      `Please review @agy-delta-302@local~${agyUuid} and \`@bob@local\`, mail user@example.com.`,
    );
  });

  it('preserves live SSE status events and streamPreview when stale thread snapshot arrives', () => {
    const baseThread = requireItem(INITIAL_THREADS[0], 'th-42');
    const liveRun = {
      type: 'run' as const,
      id: 'run-live-ev',
      runId: 'r-live-ev',
      turnId: 'turn-live-ev',
      attemptId: 'att-live-ev',
      agent: 'agy-relay@local~1111',
      triggeredBySeq: 99,
      status: 'running' as const,
      deliveryStage: 'running' as const,
      startedAt: '2026-12-17T10:00:00.000Z',
      duration: '5s',
      summary: 'Running',
      streamPreview: 'run_command: cargo test',
      events: [
        {
          id: 'agy-step-2',
          time: '2026-12-17T10:00:02.000Z',
          kind: 'tool' as const,
          status: 'running' as const,
          label: 'run_command',
          detail: 'cargo test',
        },
      ],
    };
    const staleServerRun = {
      type: 'run' as const,
      id: 'run-live-ev',
      runId: 'r-live-ev',
      turnId: 'turn-live-ev',
      agent: 'agy-relay@local~1111',
      triggeredBySeq: 99,
      status: 'running' as const,
      deliveryStage: 'running' as const,
      startedAt: '2026-12-17T10:00:00.000Z',
      duration: '0s',
      summary: 'Running',
      events: [],
    };

    const merged = mergeThreadPreservingLiveRuns(
      { ...baseThread, items: [liveRun] },
      { ...baseThread, items: [staleServerRun] },
    );
    const mergedRun = merged.items[0];
    expect(mergedRun?.type).toBe('run');
    if (mergedRun?.type === 'run') {
      expect(mergedRun.events).toHaveLength(1);
      expect(mergedRun.events[0]?.label).toBe('run_command');
      expect(mergedRun.streamPreview).toBe('run_command: cargo test');
    }
  });
});
