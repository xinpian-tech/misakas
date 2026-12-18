import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import type {
  AgentTriggerPolicy,
  ApprovalHistoryItem,
  Attachment,
  CenterViewMode,
  Identity,
  IdentityPopoverState,
  MailGateHold,
  MailGatePolicy,
  MailGateScope,
  NewThreadDraft,
  PeerPairingRequest,
  Project,
  ProjectPermission,
  ProjectWikiPage,
  ReplyTarget,
  ResourceShare,
  ResourceSharePolicy,
  RightPanelMode,
  RunToolEvent,
  SettingsSection,
  SidebarThreadFilter,
  SiteInfo,
  SpawnAgentInput,
  ThemeMode,
  Thread,
  ThreadAccessInfo,
  ThreadEventItem,
  ThreadPostItem,
  ThreadRunFrame,
  ThreadRunItem,
  ThreadTimelineItem,
  TimelineFilter,
  UpdateAgentInput,
  VirtualDirIconKey,
  VirtualThreadDirectory,
  WakePlan,
  WorkerResource,
  WorkspaceFile,
  WorkspaceGitRepo,
} from '../types/models';
import { normalizeTriggerPolicy } from '../types/models';
import {
  INITIAL_APPROVAL_HISTORY,
  INITIAL_FILES_BY_THREAD,
  INITIAL_GIT_BY_THREAD,
  INITIAL_IDENTITIES,
  INITIAL_MAIL_GATE_POLICY,
  INITIAL_MAIL_HOLDS,
  INITIAL_PROJECTS,
  INITIAL_RESOURCE_SHARES,
  INITIAL_SITES,
  INITIAL_THREADS,
  INITIAL_USER_PINNED_THREADS,
  INITIAL_USER_THREAD_DIRS,
  INITIAL_USER_THREAD_DRAFTS,
  INITIAL_USER_VIRTUAL_DIRS,
  INITIAL_WIKI_BY_PROJECT,
  INITIAL_WORKER_RESOURCES,
} from './demoData';
import {
  ApiError,
  apiAddProjectMember,
  apiArchiveStudioAgent,
  apiArchiveUserThread,
  apiAssignThreadDirectory,
  apiCancelStudioRun,
  apiCreatePost,
  apiCreateProject,
  apiCreateResourceShare,
  apiCreateThread,
  apiCreateThreadDraft,
  apiCreateVirtualDirectory,
  apiCreateWikiPage,
  apiCreateWorkspaceFolder,
  apiDecidePeerRequest,
  apiDecideStudioHold,
  apiDeleteResourceShare,
  apiDeleteThreadDraft,
  apiDeleteVirtualDirectory,
  apiDeleteWikiPage,
  apiDeleteWorkspaceEntries,
  apiGetTurnFrames,
  apiGetWorkspaceGitStatus,
  apiHandleAllMentions,
  apiListWorkspaceFiles,
  apiMarkAllRead,
  apiMarkMentionHandled,
  apiMarkThreadRead,
  apiPauseGateSender,
  apiPinThread,
  apiPinUserThread,
  apiPutWorkspaceFile,
  apiReconcileStudioRun,
  apiRefreshThreadSummary,
  apiRemoveProjectMember,
  apiRemoveThreadParticipant,
  apiRenameWorkspaceEntry,
  apiRequestPeerPairing,
  apiResumeGateSender,
  apiSetInboundGatePolicy,
  apiSetResourceSharePolicy,
  apiSetThreadSummaryAgent,
  apiSpawnStudioAgent,
  apiSteerStudioRun,
  apiUnarchiveUserThread,
  apiUnpinThread,
  apiUnpinUserThread,
  apiUpdatePreferences,
  apiUpdateProject,
  apiUpdateProjectMember,
  apiUpdateStudioAgent,
  apiUpdateThread,
  apiUpdateThreadDraft,
  apiUpdateThreadSummary,
  apiUpdateVirtualDirectory,
  apiUpsertThreadParticipant,
  apiUpsertWikiPage,
  fetchStudioBootstrap,
  mapHumanUser,
  openStudioEventStream,
  type AncestorHoldWarningDetails,
  type StudioBootstrapResponse,
} from './httpClient';
import { parseFileLink } from '../files/paths';
import {
  canonicalizeMentionsForWire,
  formatMentionHandle,
  prettifyComposerText,
  prettifyPlainTextMentions,
  replaceAgentMentionHandles,
} from '../lib/identityPrettifier';
import {
  buildStudioUrl,
  parseStudioLocation,
  resolveThreadFromRef,
} from '../lib/studioRouter';
import { isMobileViewport } from '../lib/panelSizing';
import { StudioContext } from './studioContext';
import type {
  MailGateDecisionOptions,
  MailGateDecisionResult,
  StudioAuthState,
  StudioContextValue,
} from './studioContext';
import { computeWakePlan, extractMentions, parseIdentityAddress } from './wakePlan';

function nowTime(): string {
  return new Date().toISOString();
}

function defaultRightPanelOpen(): boolean {
  return !(typeof window !== 'undefined' && isMobileViewport(window.innerWidth));
}

function sameIdentity(a?: string | null, b?: string | null): boolean {
  if (!a || !b) return false;
  if (a === b) return true;
  const pa = parseIdentityAddress(a);
  const pb = parseIdentityAddress(b);
  if (pa.uuid && pb.uuid) {
    return (
      pa.site.toLowerCase() === pb.site.toLowerCase() &&
      pa.uuid.toLowerCase() === pb.uuid.toLowerCase()
    );
  }
  return (
    pa.shortAtSite.toLowerCase() === pb.shortAtSite.toLowerCase() &&
    pa.shortAtSite.includes('@')
  );
}

function isAncestorHoldWarningDetails(
  details: unknown,
): details is AncestorHoldWarningDetails {
  if (!details || typeof details !== 'object') return false;
  const d = details as Partial<AncestorHoldWarningDetails>;
  return (
    (d.code === 'unapproved_ancestor_holds' ||
      d.code === 'rejected_ancestor_holds') &&
    Array.isArray(d.ancestor_holds)
  );
}

function mergeRunFrames(
  existing: ThreadRunFrame[] | undefined,
  incoming: ThreadRunFrame[],
  resetExisting = false,
): { rawFrames: ThreadRunFrame[]; lastFrameSeq: number } {
  const bySeq = new Map<number, { rawJson: string; createdAt?: string }>();
  if (!resetExisting && existing) {
    for (const f of existing) {
      bySeq.set(f.frameSeq, { rawJson: f.rawJson, createdAt: f.createdAt });
    }
  }
  for (const f of incoming) {
    const prev = bySeq.get(f.frameSeq);
    bySeq.set(f.frameSeq, {
      rawJson: f.rawJson,
      createdAt: f.createdAt ?? prev?.createdAt,
    });
  }
  const rawFrames = Array.from(bySeq.entries())
    .sort((a, b) => a[0] - b[0])
    .map(([frameSeq, entry]) => ({
      frameSeq,
      rawJson: entry.rawJson,
      ...(entry.createdAt ? { createdAt: entry.createdAt } : {}),
    }));
  const lastFrameSeq = rawFrames[rawFrames.length - 1]?.frameSeq ?? 0;
  return { rawFrames, lastFrameSeq };
}

const DELIVERY_STAGE_RANK: Record<
  NonNullable<ThreadRunItem['deliveryStage']>,
  number
> = {
  queued: 1,
  claimed: 2,
  running: 3,
  reconciling: 4,
};

export function mergeThreadPreservingLiveRuns(
  prevThread: Thread | undefined,
  nextThread: Thread,
): Thread {
  if (!prevThread) return nextThread;
  const prevRunsById = new Map<string, ThreadRunItem>();
  for (const item of prevThread.items) {
    if (item.type === 'run') {
      prevRunsById.set(item.runId, item);
    }
  }
  if (prevRunsById.size === 0) return nextThread;

  let changed = false;
  const mergedItems = nextThread.items.map((item) => {
    if (item.type !== 'run') return item;
    const prevRun = prevRunsById.get(item.runId);
    if (!prevRun) return item;

    const sameAttempt =
      !item.attemptId || !prevRun.attemptId || item.attemptId === prevRun.attemptId;

    const mergedRawFrames =
      item.rawFrames && item.rawFrames.length > 0
        ? item.rawFrames
        : sameAttempt
          ? prevRun.rawFrames
          : undefined;
    const mergedLastFrameSeq = Math.max(
      item.lastFrameSeq ?? 0,
      sameAttempt ? (prevRun.lastFrameSeq ?? 0) : 0,
    );
    const preserveLiveEvents =
      item.status === 'running' &&
      prevRun.status === 'running' &&
      sameAttempt &&
      item.events.length === 0 &&
      prevRun.events.length > 0;
    const mergedEvents = preserveLiveEvents ? prevRun.events : item.events;
    const mergedStreamPreview =
      item.streamPreview !== undefined
        ? item.streamPreview
        : preserveLiveEvents
          ? prevRun.streamPreview
          : undefined;

    let mergedStage = item.deliveryStage;
    let preservedStaleMetadata = false;
    if (item.status === 'running' && prevRun.status === 'running') {
      const nextRank = item.deliveryStage
        ? DELIVERY_STAGE_RANK[item.deliveryStage]
        : 0;
      const prevRank = prevRun.deliveryStage
        ? DELIVERY_STAGE_RANK[prevRun.deliveryStage]
        : 0;
      if (
        prevRun.deliveryStage &&
        prevRank > nextRank &&
        !(
          prevRun.deliveryStage === 'reconciling' &&
          item.deliveryStage === 'running'
        )
      ) {
        mergedStage = prevRun.deliveryStage;
        preservedStaleMetadata = true;
      }
      if (
        mergedRawFrames &&
        mergedRawFrames.length > 0 &&
        (mergedStage === 'queued' || mergedStage === 'claimed' || !mergedStage)
      ) {
        mergedStage = 'running';
      }
    }

    if (
      mergedRawFrames === item.rawFrames &&
      mergedLastFrameSeq === (item.lastFrameSeq ?? 0) &&
      mergedEvents === item.events &&
      mergedStreamPreview === item.streamPreview &&
      mergedStage === item.deliveryStage &&
      !preservedStaleMetadata
    ) {
      return item;
    }

    changed = true;
    const mergedCheckpoint = Math.max(
      item.lastCheckpointSeq ?? 0,
      sameAttempt ? (prevRun.lastCheckpointSeq ?? 0) : 0,
    );
    return {
      ...item,
      deliveryStage: mergedStage,
      attemptId:
        item.attemptId ?? (preservedStaleMetadata ? prevRun.attemptId : undefined),
      turnStatus:
        preservedStaleMetadata && prevRun.turnStatus
          ? prevRun.turnStatus
          : item.turnStatus,
      attemptStatus:
        preservedStaleMetadata && prevRun.attemptStatus
          ? prevRun.attemptStatus
          : item.attemptStatus,
      workerId: item.workerId ?? prevRun.workerId,
      harness: item.harness ?? prevRun.harness,
      sessionId: item.sessionId ?? prevRun.sessionId,
      lastCheckpointSeq:
        mergedCheckpoint > 0 ? mergedCheckpoint : item.lastCheckpointSeq,
      claimedAt: item.claimedAt ?? prevRun.claimedAt,
      leaseExpiresAt:
        preservedStaleMetadata && prevRun.leaseExpiresAt
          ? prevRun.leaseExpiresAt
          : item.leaseExpiresAt,
      streamPreview: mergedStreamPreview,
      events: mergedEvents,
      rawFrames: mergedRawFrames,
      lastFrameSeq:
        mergedLastFrameSeq > 0 ? mergedLastFrameSeq : item.lastFrameSeq,
    };
  });

  if (!changed) return nextThread;
  return {
    ...nextThread,
    items: mergedItems,
  };
}

function computeExpiryIso(policy: ResourceSharePolicy): string | undefined {
  const days =
    policy === '1d'
      ? 1
      : policy === '1w'
        ? 7
        : policy === '1m'
          ? 30
          : policy === '3m'
            ? 90
            : policy === '1y'
              ? 365
              : 0;
  if (days <= 0) return undefined;
  return new Date(Date.now() + days * 24 * 60 * 60 * 1000).toISOString();
}

function isShareCurrentlyActive(share: ResourceShare): boolean {
  if (share.policy === 'always_ask') return false;
  if (share.policy === 'permanent') return true;
  if (share.expiresAt) {
    const ms = Date.parse(share.expiresAt);
    if (!Number.isNaN(ms)) return ms > Date.now();
  }
  return Boolean(share.active);
}

function shortHex(len = 6): string {
  const chars = '0123456789abcdef';
  let out = '';
  for (let i = 0; i < len; i++) {
    out += chars[Math.floor(Math.random() * chars.length)] ?? '0';
  }
  return out;
}

function deriveThreadTitle(prompt: string): string {
  const firstLine =
    prompt
      .split(/\r?\n/)
      .map((l) => l.trim())
      .find((l) => l.length > 0) ?? '';
  if (!firstLine) return '新建话题';
  const stripped =
    firstLine
      .replace(
        /^(?:@[A-Za-z0-9._-]+(?:~[A-Za-z0-9._-]+)?(?:@[A-Za-z0-9._-]+(?:~[A-Za-z0-9._-]+)?)?[\s,:;-]*)+/,
        '',
      )
      .trim() || firstLine;
  const capped = stripped.slice(0, 68).trim();
  if (!capped) return '新建话题';
  return capped.charAt(0).toUpperCase() + capped.slice(1);
}

function getMaxSeq(items: ThreadTimelineItem[]): number {
  let max = 0;
  for (const item of items) {
    if (item.type === 'post' && item.seq > max) {
      max = item.seq;
    }
  }
  return max;
}

function makeEventItem(actor: string, action: string, detail?: string): ThreadEventItem {
  return {
    type: 'event',
    id: `ev-${shortHex(6)}`,
    createdAt: nowTime(),
    actor,
    action,
    detail,
  };
}

function markPostsReadForViewer(items: ThreadTimelineItem[], viewerAddr: string): ThreadTimelineItem[] {
  let changed = false;
  const next = items.map((item) => {
    if (item.type !== 'post' || !item.unreadFor || !item.unreadFor.includes(viewerAddr)) {
      return item;
    }
    changed = true;
    return {
      ...item,
      unreadFor: item.unreadFor.filter((addr) => addr !== viewerAddr),
    };
  });
  return changed ? next : items;
}

export function getSameSiteShareTargetsHelper(
  identities: readonly Identity[],
  viewerAddress: string,
): Identity[] {
  const parsedViewer = parseIdentityAddress(viewerAddress);
  const viewerCanonical = parsedViewer.canonical;
  const viewerIdentity = identities.find((id) => id.address === viewerCanonical);
  const viewerSite = viewerIdentity?.site || parsedViewer.site;
  if (!viewerSite) return [];
  return identities.filter((id) => {
    if (id.kind !== 'human') return false;
    const idSite = id.site || parseIdentityAddress(id.address).site;
    if (idSite !== viewerSite) return false;
    return (
      id.address !== viewerCanonical &&
      parseIdentityAddress(id.address).canonical !== viewerCanonical
    );
  });
}

export function canViewProjectHelper(
  project: Project,
  viewerAddr: string,
  isSiteAdmin = false,
): boolean {
  if (isSiteAdmin) return true;
  if (sameIdentity(project.creator, viewerAddr)) return true;
  return project.members.some((m) => sameIdentity(m.address, viewerAddr));
}

export function canManageProjectHelper(
  project: Project,
  viewerAddr: string,
  isSiteAdmin = false,
): boolean {
  if (isSiteAdmin) return true;
  if (sameIdentity(project.creator, viewerAddr)) return true;
  return project.members.some(
    (m) => sameIdentity(m.address, viewerAddr) && m.permission === 'admin',
  );
}

export function canPinProjectThreadHelper(
  thread: Thread,
  project: Project | null,
  viewerAddr: string,
  isSiteAdmin = false,
): boolean {
  if (thread.projectId === null || !project) return false;
  return canManageProjectHelper(project, viewerAddr, isSiteAdmin);
}

export function isThreadUserPinnedHelper(
  userPinnedByViewer: Record<string, readonly string[]>,
  viewerAddr: string,
  threadId: string,
): boolean {
  return Boolean(userPinnedByViewer[viewerAddr]?.includes(threadId));
}

export function toggleUserPinnedListHelper(
  currentIds: readonly string[],
  threadId: string,
): string[] {
  return currentIds.includes(threadId)
    ? currentIds.filter((id) => id !== threadId)
    : [threadId, ...currentIds];
}

export function isVirtualDirDescendantHelper(
  dirs: readonly VirtualThreadDirectory[],
  candidateDescendantId: string,
  ancestorId: string,
): boolean {
  const byId = new Map(dirs.map((d) => [d.id, d]));
  let cur = byId.get(candidateDescendantId);
  const visited = new Set<string>();
  while (cur && cur.parentId) {
    if (cur.parentId === ancestorId) return true;
    if (visited.has(cur.parentId)) break;
    visited.add(cur.parentId);
    cur = byId.get(cur.parentId);
  }
  return false;
}

export function assignThreadToVirtualDirHelper(
  threadDirMap: Record<string, string>,
  threadId: string,
  targetDirId: string | null,
): Record<string, string> {
  if (targetDirId === null) {
    if (!(threadId in threadDirMap)) return threadDirMap;
    const next = { ...threadDirMap };
    delete next[threadId];
    return next;
  }
  if (threadDirMap[threadId] === targetDirId) return threadDirMap;
  return { ...threadDirMap, [threadId]: targetDirId };
}

export function moveVirtualDirHelper(
  dirs: readonly VirtualThreadDirectory[],
  dirId: string,
  targetParentId: string | null,
): VirtualThreadDirectory[] {
  if (targetParentId === dirId) return [...dirs];
  if (targetParentId !== null) {
    if (!dirs.some((d) => d.id === targetParentId)) return [...dirs];
    if (isVirtualDirDescendantHelper(dirs, targetParentId, dirId)) return [...dirs];
  }
  return dirs.map((d) => {
    if (d.id === dirId) {
      return { ...d, parentId: targetParentId };
    }
    if (targetParentId !== null && d.id === targetParentId && d.collapsed) {
      return { ...d, collapsed: false };
    }
    return d;
  });
}

export function deleteVirtualDirHelper(
  dirs: readonly VirtualThreadDirectory[],
  threadDirMap: Record<string, string>,
  dirId: string,
): {
  dirs: VirtualThreadDirectory[];
  threadDirMap: Record<string, string>;
} {
  const target = dirs.find((d) => d.id === dirId);
  if (!target) {
    return { dirs: [...dirs], threadDirMap };
  }
  const fallbackParentId = target.parentId;
  const nextDirs = dirs
    .filter((d) => d.id !== dirId)
    .map((d) => (d.parentId === dirId ? { ...d, parentId: fallbackParentId } : d));

  const nextMap: Record<string, string> = {};
  for (const [thId, assignedId] of Object.entries(threadDirMap)) {
    if (assignedId === dirId) {
      if (fallbackParentId !== null) {
        nextMap[thId] = fallbackParentId;
      }
    } else {
      nextMap[thId] = assignedId;
    }
  }
  return { dirs: nextDirs, threadDirMap: nextMap };
}

export function updateVirtualDirStyleHelper(
  dirs: readonly VirtualThreadDirectory[],
  dirId: string,
  patch: { icon?: VirtualDirIconKey; color?: string | null },
): VirtualThreadDirectory[] {
  return dirs.map((d) => {
    if (d.id !== dirId) return d;
    const nextColor =
      patch.color === undefined ? d.color : patch.color === null ? undefined : patch.color;
    return {
      ...d,
      icon: patch.icon !== undefined ? patch.icon : d.icon,
      color: nextColor,
    };
  });
}

export function upsertThreadDraftHelper(
  current: readonly NewThreadDraft[],
  draft: NewThreadDraft,
): NewThreadDraft[] {
  return [draft, ...current.filter((item) => item.id !== draft.id)];
}

export function deleteThreadDraftHelper(
  current: readonly NewThreadDraft[],
  draftId: string,
): NewThreadDraft[] {
  return current.filter((item) => item.id !== draftId);
}

export function getThreadAccessHelper(
  thread: Thread,
  project: Project | null,
  viewerAddr: string,
  isSiteAdmin = false,
): ThreadAccessInfo {
  if (thread.projectId !== null) {
    if (isSiteAdmin) {
      return {
        canRead: true,
        canTalk: true,
        roleLabel: 'Admin',
        isCreator: Boolean(project && sameIdentity(project.creator, viewerAddr)),
        project,
      };
    }
    if (!project) {
      return {
        canRead: false,
        canTalk: false,
        roleLabel: 'No access',
        isCreator: false,
        project: null,
      };
    }
    if (sameIdentity(project.creator, viewerAddr)) {
      return {
        canRead: true,
        canTalk: true,
        roleLabel: 'Creator',
        isCreator: true,
        project,
      };
    }
    const member = project.members.find((m) => sameIdentity(m.address, viewerAddr));
    if (!member) {
      return {
        canRead: false,
        canTalk: false,
        roleLabel: 'No access',
        isCreator: false,
        project,
      };
    }
    if (member.permission === 'admin') {
      return {
        canRead: true,
        canTalk: true,
        roleLabel: 'Admin',
        isCreator: false,
        project,
      };
    }
    if (member.permission === 'talk') {
      return {
        canRead: true,
        canTalk: true,
        roleLabel: 'Member · Talk',
        isCreator: false,
        project,
      };
    }
    return {
      canRead: true,
      canTalk: false,
      roleLabel: 'Member · Read-only',
      isCreator: false,
      project,
    };
  }

  if (isSiteAdmin) {
    return {
      canRead: true,
      canTalk: true,
      roleLabel: 'Admin',
      isCreator: sameIdentity(thread.starter, viewerAddr),
      project: null,
    };
  }

  if (sameIdentity(thread.starter, viewerAddr)) {
    return {
      canRead: true,
      canTalk: true,
      roleLabel: 'Creator',
      isCreator: true,
      project: null,
    };
  }

  const part = thread.participants.find((p) => sameIdentity(p.address, viewerAddr));
  if (part) {
    const canTalk = (part.triggerPolicy as string | undefined) !== 'read';
    return {
      canRead: true,
      canTalk,
      roleLabel: canTalk ? 'Member · Talk' : 'Member · Read-only',
      isCreator: false,
      project: null,
    };
  }

  return {
    canRead: false,
    canTalk: false,
    roleLabel: 'No access',
    isCreator: false,
    project: null,
  };
}

export function getThreadWorkspaceSlugHelper(thread: Thread): string {
  return thread.id.replace(/@/g, '_at_').replace(/[^A-Za-z0-9._-]/g, '_');
}

export function buildCreateThreadWirePayloadHelper(
  input: {
    title: string;
    prompt: string;
    projectId: string | null;
    summaryAgent: string | null;
    spawnAgent?: SpawnAgentInput;
  },
  identities: readonly Identity[],
): {
  title: string;
  prompt: string;
  projectId: string | null;
  summaryAgent: string | null;
  spawnAgent?: SpawnAgentInput;
} {
  return {
    title: input.title,
    prompt: canonicalizeMentionsForWire(input.prompt, identities),
    projectId: input.projectId,
    summaryAgent: input.summaryAgent,
    spawnAgent: input.spawnAgent,
  };
}

export function buildCreatePostWirePayloadHelper(
  input: {
    body: string;
    inReplyTo: number | null;
    attachments: Attachment[];
    skippedTargets: string[];
  },
  identities: readonly Identity[],
): {
  body: string;
  inReplyTo: number | null;
  attachments: Attachment[];
  skippedTargets: string[];
} {
  return {
    body: canonicalizeMentionsForWire(input.body, identities),
    inReplyTo: input.inReplyTo,
    attachments: input.attachments,
    skippedTargets: input.skippedTargets,
  };
}

export function resolveSelectedRunHelper(
  thread: Thread,
  selectedRunId?: string | null,
): ThreadRunItem | null {
  const runs = thread.items.filter((item): item is ThreadRunItem => item.type === 'run');
  if (runs.length === 0) return null;
  if (selectedRunId) {
    const matched = runs.find((run) => run.runId === selectedRunId || run.id === selectedRunId);
    if (matched) return matched;
  }
  for (let i = runs.length - 1; i >= 0; i -= 1) {
    if (runs[i]?.status === 'running') {
      return runs[i]!;
    }
  }
  return runs[runs.length - 1] ?? null;
}

function buildThreadSummaryMarkdown(thread: Thread): string {
  const posts = thread.items.filter((i): i is ThreadPostItem => i.type === 'post');
  const firstPost = posts[0];
  const latestPosts = posts.slice(-3);
  const subs = thread.participants
    .filter((p) => p.subscribed)
    .map((p) => formatMentionHandle(p.address));
  const lines: string[] = [];
  lines.push(
    `**目标：** ${
      firstPost
        ? prettifyPlainTextMentions(firstPost.body, { mode: 'name-only' })
            .replace(/\s+/g, ' ')
            .slice(0, 140)
        : thread.title
    }`,
  );
  if (subs.length > 0) {
    lines.push(`\n- **参与者：** ${subs.join('、')}`);
  }
  for (const post of latestPosts) {
    const cleanBody = prettifyPlainTextMentions(post.body, { mode: 'name-only' }).replace(/\s+/g, ' ');
    const snippet = cleanBody.slice(0, 120);
    lines.push(
      `- **#${post.seq} (${formatMentionHandle(post.author)})：** ${snippet}${cleanBody.length > 120 ? '...' : ''}`,
    );
  }
  const attachmentPaths = posts.flatMap((p) => p.attachments.map((a) => `\`${a.path}\``));
  if (attachmentPaths.length > 0) {
    lines.push(`- **产物：** ${attachmentPaths.join('、')}`);
  }
  return lines.join('\n');
}

export function StudioProvider({ children }: { children: ReactNode }) {
  const initialRoute = useMemo(
    () =>
      typeof window !== 'undefined'
        ? parseStudioLocation(window.location)
        : parseStudioLocation(null),
    [],
  );
  const initialRouteRef = useRef(initialRoute);
  const resolvedInitialThreadId = useMemo(() => {
    if (!initialRoute.threadRef) return 'th-42';
    return resolveThreadFromRef(INITIAL_THREADS, initialRoute.threadRef)?.id ?? initialRoute.threadRef;
  }, [initialRoute]);

  const [bootstrapSettled, setBootstrapSettled] = useState<boolean>(
    () => typeof window === 'undefined',
  );
  const [backendConnected, setBackendConnected] = useState<boolean>(false);
  const backendConnectedRef = useRef<boolean>(false);
  const [peeringEnabled, setPeeringEnabled] = useState<boolean>(false);
  const [authState, setAuthState] = useState<StudioAuthState>({ kind: 'ok' });
  const [sessionEpoch, setSessionEpoch] = useState<number>(0);
  const [isSiteAdmin, setIsSiteAdmin] = useState<boolean>(false);
  const [resourceShares, setResourceShares] = useState<ResourceShare[]>(INITIAL_RESOURCE_SHARES);
  const [approvalHistory, setApprovalHistory] = useState<ApprovalHistoryItem[]>(
    INITIAL_APPROVAL_HISTORY,
  );
  const [workerResources, setWorkerResources] = useState<WorkerResource[]>(
    INITIAL_WORKER_RESOURCES,
  );
  const [peerRequests, setPeerRequests] = useState<PeerPairingRequest[]>([]);

  const [theme, setThemeState] = useState<ThemeMode>('light');
  const [viewer, setViewerState] = useState<string>('alice@laptop');
  const [sites, setSites] = useState<SiteInfo[]>(INITIAL_SITES);
  const [identities, setIdentities] = useState<Identity[]>(INITIAL_IDENTITIES);
  const [projects, setProjects] = useState<Project[]>(INITIAL_PROJECTS);
  const [threads, setThreads] = useState<Thread[]>(INITIAL_THREADS);

  const [centerView, setCenterView] = useState<CenterViewMode>(initialRoute.centerView);
  const [settingsSection, setSettingsSection] = useState<SettingsSection>(
    () => initialRoute.settingsSection ?? 'general',
  );
  const [activeProjectId, setActiveProjectId] = useState<string | null>(initialRoute.projectId);
  const [activeThreadId, setActiveThreadId] = useState<string>(resolvedInitialThreadId);
  const [scrollTargetSeq, setScrollTargetSeq] = useState<{ seq: number; nonce: number } | null>(
    () =>
      initialRoute.postSeq !== undefined
        ? { seq: initialRoute.postSeq, nonce: 1 }
        : null,
  );
  const [threadFocusSeq, setThreadFocusSeqState] = useState<number | null>(
    () => initialRoute.focusSeq ?? null,
  );

  const [sidebarSearch, setSidebarSearchState] = useState<string>('');
  const [sidebarFilter, setSidebarFilterState] = useState<SidebarThreadFilter>('all');
  const [timelineFilter, setTimelineFilterState] = useState<TimelineFilter>('conversation');

  const [rightPanelOpen, setRightPanelOpen] = useState<boolean>(
    initialRoute.rightPanelOpen ?? defaultRightPanelOpen(),
  );
  const [rightPanelMode, setRightPanelMode] = useState<RightPanelMode>(
    initialRoute.rightPanelMode ?? 'info',
  );
  const [fileBrowserOpen, setFileBrowserOpenState] = useState<boolean>(
    initialRoute.fileBrowserOpen ?? false,
  );
  const [selectedRunIdByThread, setSelectedRunIdByThread] = useState<Record<string, string | null>>(
    {},
  );

  const [openTabsByThread, setOpenTabsByThread] = useState<Record<string, string[]>>(() =>
    initialRoute.editorFile ? { [resolvedInitialThreadId]: [initialRoute.editorFile] } : {},
  );
  const [previewTabByThread, setPreviewTabByThread] = useState<Record<string, string | null>>({});
  const [activeFileByThread, setActiveFileByThread] = useState<Record<string, string | null>>(() =>
    initialRoute.editorFile ? { [resolvedInitialThreadId]: initialRoute.editorFile } : {},
  );
  const [filesByThread, setFilesByThread] = useState<Record<string, WorkspaceFile[]>>(
    INITIAL_FILES_BY_THREAD,
  );
  const [foldersByThread, setFoldersByThread] = useState<Record<string, string[]>>({});
  const [gitByThread, setGitByThread] = useState<Record<string, WorkspaceGitRepo>>(
    INITIAL_GIT_BY_THREAD,
  );
  const [compareFileByThread, setCompareFileByThread] = useState<
    Record<string, Record<string, boolean>>
  >({});
  const [languageOverridesByThread, setLanguageOverridesByThread] = useState<
    Record<string, Record<string, string | undefined>>
  >({});
  const [markdownPreviewByThread, setMarkdownPreviewByThread] = useState<
    Record<string, Record<string, boolean>>
  >({});
  const [revealFileRequest, setRevealFileRequest] = useState<{
    threadId: string;
    path: string;
    nonce: number;
  } | null>(null);
  const [editorWordWrap, setEditorWordWrapState] = useState<boolean>(false);
  const [compareSideBySide, setCompareSideBySideState] = useState<boolean>(true);

  const [composerDraftByThread, setComposerDraftByThread] = useState<Record<string, string>>({});
  const [composerAttachmentsByThread, setComposerAttachmentsByThread] = useState<
    Record<string, Attachment[]>
  >({});
  const [replyTargetByThread, setReplyTargetByThread] = useState<Record<string, ReplyTarget | null>>(
    {},
  );
  const [skippedWakeByThread, setSkippedWakeByThread] = useState<
    Record<string, Record<string, boolean>>
  >({});
  const [collapsedGroupsByThread, setCollapsedGroupsByThread] = useState<
    Record<string, Record<string, boolean>>
  >({});
  const [collapsedNodesByThread, setCollapsedNodesByThread] = useState<
    Record<string, Record<number, boolean>>
  >({});
  const [compactedContextByThread, setCompactedContextByThread] = useState<
    Record<string, Record<string, number>>
  >({});
  const [wikiByProject, setWikiByProject] = useState<Record<string, ProjectWikiPage[]>>(
    INITIAL_WIKI_BY_PROJECT,
  );
  const [activeWikiSlugByProject, setActiveWikiSlugByProject] = useState<Record<string, string>>(
    () =>
      initialRoute.projectId && initialRoute.wikiSlug
        ? { [initialRoute.projectId]: initialRoute.wikiSlug }
        : {},
  );
  const [wikiDraftMode, setWikiDraftMode] = useState<'view' | 'edit' | 'new'>('view');
  const [wikiDraftGroup, setWikiDraftGroup] = useState('');
  const [wikiDraftTitle, setWikiDraftTitle] = useState('');
  const [wikiDraftBody, setWikiDraftBody] = useState('');
  const [userPinnedByViewer, setUserPinnedByViewer] = useState<Record<string, string[]>>(
    INITIAL_USER_PINNED_THREADS,
  );
  const [userArchivedByViewer, setUserArchivedByViewer] = useState<Record<string, string[]>>({});
  const [archivedThreadsOpen, setArchivedThreadsOpenState] = useState<boolean>(false);
  const [userVirtualDirsByViewer, setUserVirtualDirsByViewer] = useState<
    Record<string, VirtualThreadDirectory[]>
  >(INITIAL_USER_VIRTUAL_DIRS);
  const [userThreadDirByViewer, setUserThreadDirByViewer] = useState<
    Record<string, Record<string, string>>
  >(INITIAL_USER_THREAD_DIRS);
  const [userThreadDraftsByViewer, setUserThreadDraftsByViewer] = useState<
    Record<string, NewThreadDraft[]>
  >(INITIAL_USER_THREAD_DRAFTS);
  const [editingThreadDraftId, setEditingThreadDraftId] = useState<string | null>(null);
  const [mailHolds, setMailHolds] = useState<MailGateHold[]>(INITIAL_MAIL_HOLDS);
  const [mailGatePolicy, setMailGatePolicy] = useState<MailGatePolicy>(INITIAL_MAIL_GATE_POLICY);
  const mailGatePolicyRef = useRef<MailGatePolicy>(INITIAL_MAIL_GATE_POLICY);
  useEffect(() => {
    mailGatePolicyRef.current = mailGatePolicy;
  }, [mailGatePolicy]);

  const threadsRef = useRef<Thread[]>(threads);
  useEffect(() => {
    threadsRef.current = threads;
  }, [threads]);

  const projectsRef = useRef<Project[]>(projects);
  useEffect(() => {
    projectsRef.current = projects;
  }, [projects]);

  const viewerRef = useRef<string>(viewer);
  useEffect(() => {
    viewerRef.current = viewer;
  }, [viewer]);

  const isSiteAdminRef = useRef<boolean>(isSiteAdmin);
  useEffect(() => {
    isSiteAdminRef.current = isSiteAdmin;
  }, [isSiteAdmin]);

  const lastBootIdRef = useRef<string | null>(null);
  const lastEventSeqRef = useRef<number>(0);
  const inFlightFrameFetchesRef = useRef<Set<string>>(new Set());

  const [identityPopover, setIdentityPopoverState] = useState<IdentityPopoverState>(null);
  const [directoryOpen, setDirectoryOpenState] = useState<boolean>(false);
  const [newThreadModalOpen, setNewThreadModalOpen] = useState<boolean>(false);
  const [newThreadDefaultProjectId, setNewThreadDefaultProjectId] = useState<string | null>(null);
  const [spawnAgentModalOpen, setSpawnAgentModalOpen] = useState<boolean>(false);
  const [spawnAgentOriginThreadId, setSpawnAgentOriginThreadId] = useState<string | null>(null);
  const [lastAgentRename, setLastAgentRename] = useState<{
    fromAddress: string;
    toAddress: string;
    seq: number;
  } | null>(null);
  const [newProjectModalOpen, setNewProjectModalOpenState] = useState<boolean>(false);

  const scrollNonceRef = useRef(initialRoute.postSeq !== undefined ? 1 : 0);
  const timersRef = useRef<Set<ReturnType<typeof setTimeout>>>(new Set());
  const loadedWorkspacesRef = useRef<Set<string>>(new Set());
  const pendingArchiveOpsRef = useRef(0);
  const optimisticSwapRef = useRef(false);
  const skipNextHistoryWriteRef = useRef(false);
  const hasSyncedInitialUrlRef = useRef(false);
  const userNavigatedRef = useRef(false);
  const bootstrapSettledRef = useRef(bootstrapSettled);
  useEffect(() => {
    bootstrapSettledRef.current = bootstrapSettled;
  }, [bootstrapSettled]);
  const lastWrittenPathRef = useRef(
    typeof window !== 'undefined' ? window.location.pathname : '/',
  );
  const lastWrittenFocusRef = useRef<number | null>(initialRoute.focusSeq ?? null);
  const replaceNextFocusRef = useRef<boolean>(false);

  const applyBootstrap = useCallback((data: StudioBootstrapResponse) => {
    if (typeof data.peeringEnabled === 'boolean') {
      setPeeringEnabled(data.peeringEnabled);
    }
    const nextAdmin =
      typeof data.isSiteAdmin === 'boolean'
        ? data.isSiteAdmin
        : isSiteAdminRef.current;
    if (typeof data.isSiteAdmin === 'boolean') {
      isSiteAdminRef.current = data.isSiteAdmin;
      setIsSiteAdmin(data.isSiteAdmin);
    }
    if (data.viewer) {
      setViewerState(data.viewer);
    }
    if (Array.isArray(data.sites)) {
      setSites(data.sites);
    }
    if (Array.isArray(data.identities)) {
      setIdentities(data.identities);
    }
    if (Array.isArray(data.workerResources)) {
      setWorkerResources(data.workerResources);
    }
    if (Array.isArray(data.projects)) {
      setProjects(data.projects);
    }
    if (Array.isArray(data.threads)) {
      const normalizedThreads = data.threads.map((t) => ({
        ...t,
        participants: t.participants.map((p) => ({
          ...p,
          triggerPolicy: normalizeTriggerPolicy(p.triggerPolicy),
        })),
      }));
      setThreads((prevThreads) => {
        const prevById = new Map(prevThreads.map((pt) => [pt.id, pt]));
        return normalizedThreads.map((nt) =>
          mergeThreadPreservingLiveRuns(prevById.get(nt.id), nt),
        );
      });
      const nextProjects = Array.isArray(data.projects) ? data.projects : [];
      const nextViewer = data.viewer || 'alice@laptop';
      setActiveThreadId((prevId) => {
        const matched = resolveThreadFromRef(normalizedThreads, prevId);
        if (matched) {
          return matched.id;
        }
        const firstReadable = normalizedThreads.find((t) => {
          const p = t.projectId ? nextProjects.find((pr) => pr.id === t.projectId) ?? null : null;
          return getThreadAccessHelper(t, p, nextViewer, nextAdmin).canRead;
        });
        return firstReadable ? firstReadable.id : normalizedThreads[0]?.id ?? '';
      });
    }
    if (data.wikiByProject) {
      setWikiByProject(data.wikiByProject);
    }
    if (data.mailHolds) {
      setMailHolds(data.mailHolds);
    }
    if (data.mailGatePolicy) {
      setMailGatePolicy(data.mailGatePolicy);
    }
    if (data.resourceShares) {
      setResourceShares(data.resourceShares);
    }
    if (Array.isArray(data.approvalHistory)) {
      setApprovalHistory(data.approvalHistory);
    }
    if (data.peerRequests) {
      setPeerRequests(data.peerRequests);
    }
    if (data.filesByThread) {
      setFilesByThread((prev) => ({ ...prev, ...data.filesByThread }));
    }
    if (data.foldersByThread) {
      setFoldersByThread((prev) => ({ ...prev, ...data.foldersByThread }));
    }
    if (data.gitByThread) {
      setGitByThread((prev) => ({ ...prev, ...data.gitByThread }));
    }
    if (data.userPinnedByViewer) {
      setUserPinnedByViewer(data.userPinnedByViewer);
    } else if (data.userPinnedThreads && data.viewer) {
      setUserPinnedByViewer((prev) => ({ ...prev, [data.viewer]: data.userPinnedThreads! }));
    }
    if (pendingArchiveOpsRef.current === 0) {
      if (data.userArchivedByViewer) {
        setUserArchivedByViewer(data.userArchivedByViewer);
      } else if (data.userArchivedThreads && data.viewer) {
        setUserArchivedByViewer((prev) => ({ ...prev, [data.viewer]: data.userArchivedThreads! }));
      }
    }
    if (data.userVirtualDirsByViewer) {
      setUserVirtualDirsByViewer(data.userVirtualDirsByViewer);
    } else if (data.userVirtualDirs && data.viewer) {
      setUserVirtualDirsByViewer((prev) => ({ ...prev, [data.viewer]: data.userVirtualDirs! }));
    }
    if (data.userThreadDirByViewer) {
      setUserThreadDirByViewer(data.userThreadDirByViewer);
    } else if (data.userThreadDirs && data.viewer) {
      setUserThreadDirByViewer((prev) => ({ ...prev, [data.viewer]: data.userThreadDirs! }));
    }
    if (data.userThreadDraftsByViewer) {
      setUserThreadDraftsByViewer(data.userThreadDraftsByViewer);
    } else if (data.userThreadDrafts && data.viewer) {
      setUserThreadDraftsByViewer((prev) => ({
        ...prev,
        [data.viewer]: data.userThreadDrafts!,
      }));
    }
    if (data.preferences?.theme) {
      setThemeState(data.preferences.theme);
    }
    if (typeof data.preferences?.editorWordWrap === 'boolean') {
      setEditorWordWrapState(data.preferences.editorWordWrap);
    }
    if (typeof data.preferences?.compareSideBySide === 'boolean') {
      setCompareSideBySideState(data.preferences.compareSideBySide);
    }
  }, []);

  const refreshBootstrapFromBackend = useCallback(async () => {
    try {
      const data = await fetchStudioBootstrap();
      applyBootstrap(data);
    } catch {
      // Keep current state if transient refresh fails
    }
  }, [applyBootstrap]);

  const loadThreadWorkspace = useCallback(async (threadId: string, force = false) => {
    if (!backendConnectedRef.current || !threadId) return;
    if (!force && loadedWorkspacesRef.current.has(threadId)) return;
    loadedWorkspacesRef.current.add(threadId);
    const [filesRes, gitRes] = await Promise.allSettled([
      apiListWorkspaceFiles(threadId),
      apiGetWorkspaceGitStatus(threadId),
    ]);
    if (filesRes.status === 'fulfilled' && filesRes.value) {
      const serverFiles = filesRes.value.files ?? [];
      setFilesByThread((prev) => {
        const existing = prev[threadId] ?? [];
        const dirtyMap = new Map(
          existing.filter((f) => f.content !== f.savedContent).map((f) => [f.path, f]),
        );
        const merged = serverFiles.map((sf) => {
          const dirty = dirtyMap.get(sf.path);
          return dirty ? { ...sf, content: dirty.content } : sf;
        });
        return { ...prev, [threadId]: merged };
      });
      if (filesRes.value.folders) {
        setFoldersByThread((prev) => ({ ...prev, [threadId]: filesRes.value.folders! }));
      }
    }
    if (gitRes.status === 'fulfilled' && gitRes.value) {
      setGitByThread((prev) => ({ ...prev, [threadId]: gitRes.value }));
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    let closeSse: (() => void) | null = null;
    let refreshTimer: ReturnType<typeof setTimeout> | null = null;

    const scheduleRefresh = () => {
      if (cancelled || refreshTimer !== null) return;
      refreshTimer = setTimeout(() => {
        refreshTimer = null;
        if (!cancelled) {
          void refreshBootstrapFromBackend();
        }
      }, 150);
    };

    const reconcileInitialRoute = (
      authThreads: readonly Thread[],
      authProjects: readonly Project[],
      authViewer: string,
      authAdmin = false,
    ) => {
      if (userNavigatedRef.current) {
        setBootstrapSettled(true);
        return;
      }
      const init = initialRouteRef.current;
      if (init.centerView === 'thread') {
        const matched = resolveThreadFromRef(authThreads, init.threadRef);
        const proj = matched?.projectId
          ? (authProjects.find((pr) => pr.id === matched.projectId) ?? null)
          : null;
        if (matched && getThreadAccessHelper(matched, proj, authViewer, authAdmin).canRead) {
          setActiveThreadId(matched.id);
          if (init.editorFile) {
            const targetFile = init.editorFile;
            setOpenTabsByThread((prev) => {
              const cur = prev[matched.id] ?? [];
              if (cur.includes(targetFile)) return prev;
              return { ...prev, [matched.id]: [...cur, targetFile] };
            });
            setActiveFileByThread((prev) => ({
              ...prev,
              [matched.id]: prev[matched.id] ?? targetFile,
            }));
          }
          if (
            backendConnectedRef.current &&
            init.rightPanelMode === 'editor' &&
            (init.rightPanelOpen ?? true)
          ) {
            void loadThreadWorkspace(matched.id);
          }
        } else {
          setCenterView('dashboard');
        }
      } else if (init.centerView === 'project' || init.centerView === 'project-wiki') {
        const proj = init.projectId
          ? authProjects.find((p) => p.id === init.projectId)
          : undefined;
        if (!proj || !canViewProjectHelper(proj, authViewer, authAdmin)) {
          setCenterView('dashboard');
          setActiveProjectId(null);
        }
      }
      setBootstrapSettled(true);
    };

    void (async () => {
      try {
        const bootstrap = await fetchStudioBootstrap();
        if (cancelled) return;
        applyBootstrap(bootstrap);
        backendConnectedRef.current = true;
        setBackendConnected(true);
        reconcileInitialRoute(
          bootstrap.threads ?? [],
          bootstrap.projects ?? [],
          bootstrap.viewer || 'alice@laptop',
          Boolean(bootstrap.isSiteAdmin),
        );

        closeSse = openStudioEventStream((evt) => {
          if (cancelled) return;
          if (evt.type === 'hello' && evt.payload && typeof evt.payload === 'object') {
            const hello = evt.payload as { bootId?: string; currentSeq?: number };
            const prevBootId = lastBootIdRef.current;
            const prevSeq = lastEventSeqRef.current;
            if (hello.bootId) {
              lastBootIdRef.current = hello.bootId;
            }
            if (typeof hello.currentSeq === 'number') {
              if (
                (prevBootId !== null && hello.bootId && hello.bootId !== prevBootId) ||
                hello.currentSeq > prevSeq
              ) {
                scheduleRefresh();
              }
              lastEventSeqRef.current = Math.max(prevSeq, hello.currentSeq);
            } else if (prevBootId !== null && hello.bootId && hello.bootId !== prevBootId) {
              scheduleRefresh();
            }
            return;
          }

          if (evt.type === 'bootstrap' && evt.payload && typeof evt.payload === 'object' && 'threads' in evt.payload) {
            applyBootstrap(evt.payload as StudioBootstrapResponse);
            return;
          }

          let innerPayload: unknown = evt.payload;
          let eventThreadId: string | null = null;
          let eventEmittedAt: string | undefined;
          if (evt.payload && typeof evt.payload === 'object') {
            const env = evt.payload as {
              seq?: number;
              kind?: string;
              threadId?: string | null;
              emittedAt?: string;
              payload?: unknown;
            };
            if (typeof env.seq === 'number') {
              lastEventSeqRef.current = Math.max(lastEventSeqRef.current, env.seq);
            }
            if (typeof env.threadId === 'string') {
              eventThreadId = env.threadId;
            }
            if (typeof env.emittedAt === 'string') {
              eventEmittedAt = env.emittedAt;
            }
            if ('payload' in env && env.payload !== undefined) {
              innerPayload = env.payload;
            }
          }

          if (evt.type === 'run_frames' && innerPayload && typeof innerPayload === 'object') {
            const rf = innerPayload as {
              runId?: string;
              turnId?: string;
              attemptId?: string;
              firstFrameSeq?: number;
              lastFrameSeq?: number;
              rawFrames?: string[];
            };
            if (rf.runId && Array.isArray(rf.rawFrames) && rf.rawFrames.length > 0) {
              const baseSeq =
                typeof rf.firstFrameSeq === 'number' ? rf.firstFrameSeq : 1;
              const incoming: ThreadRunFrame[] = rf.rawFrames.map((rawJson, idx) => ({
                frameSeq: baseSeq + idx,
                rawJson,
                ...(eventEmittedAt ? { createdAt: eventEmittedAt } : {}),
              }));
              setThreads((prev) =>
                prev.map((t) => {
                  if (eventThreadId && t.id !== eventThreadId) return t;
                  let touched = false;
                  const nextItems = t.items.map((item) => {
                    if (item.type !== 'run' || item.runId !== rf.runId) {
                      return item;
                    }
                    touched = true;
                    const resetExisting = Boolean(
                      rf.attemptId && item.attemptId && rf.attemptId !== item.attemptId,
                    );
                    const merged = mergeRunFrames(item.rawFrames, incoming, resetExisting);
                    const promotedStage =
                      item.status === 'running' &&
                      (item.deliveryStage === 'queued' ||
                        item.deliveryStage === 'claimed' ||
                        !item.deliveryStage)
                        ? ('running' as const)
                        : item.deliveryStage;
                    return {
                      ...item,
                      turnId: rf.turnId ?? item.turnId,
                      attemptId: rf.attemptId ?? item.attemptId,
                      deliveryStage: promotedStage,
                      lastFrameSeq: Math.max(
                        merged.lastFrameSeq,
                        typeof rf.lastFrameSeq === 'number' ? rf.lastFrameSeq : 0,
                      ),
                      rawFrames: merged.rawFrames,
                    };
                  });
                  return touched ? { ...t, items: nextItems } : t;
                }),
              );
            }
            return;
          }

          if (evt.type === 'run_updated' && innerPayload && typeof innerPayload === 'object') {
            const ru = innerPayload as {
              threadId?: string;
              runId?: string;
              turnId?: string;
              attemptId?: string;
              status?: ThreadRunItem['status'];
              deliveryStage?: ThreadRunItem['deliveryStage'];
              turnStatus?: string;
              attemptStatus?: string;
              workerId?: string;
              harness?: string;
              sessionId?: string;
              lastCheckpointSeq?: number;
              lastFrameSeq?: number;
              claimedAt?: string;
              finishedAt?: string;
              leaseExpiresAt?: string;
              cancelRequestedAt?: string;
              summary?: string;
              streamPreview?: string | null;
              events?: RunToolEvent[];
              producedPostSeq?: number;
              hopBudgetPaused?: boolean;
            };
            const targetThreadId = ru.threadId ?? eventThreadId;
            let matchedRun = false;
            if (ru.runId) {
              setThreads((prev) =>
                prev.map((t) => {
                  if (targetThreadId && t.id !== targetThreadId) return t;
                  let touched = false;
                  const nextItems = t.items.map((item) => {
                    if (item.type !== 'run' || item.runId !== ru.runId) {
                      return item;
                    }
                    touched = true;
                    matchedRun = true;
                    const resetFrames = Boolean(
                      ru.attemptId && item.attemptId && ru.attemptId !== item.attemptId,
                    );
                    return {
                      ...item,
                      turnId: ru.turnId ?? item.turnId,
                      attemptId: ru.attemptId ?? item.attemptId,
                      status: ru.status ?? item.status,
                      deliveryStage:
                        ru.status && ru.status !== 'running'
                          ? undefined
                          : ru.deliveryStage !== undefined
                            ? ru.deliveryStage
                            : item.deliveryStage,
                      turnStatus: ru.turnStatus ?? item.turnStatus,
                      attemptStatus: ru.attemptStatus ?? item.attemptStatus,
                      workerId: ru.workerId ?? item.workerId,
                      harness: ru.harness ?? item.harness,
                      sessionId: ru.sessionId ?? item.sessionId,
                      lastCheckpointSeq:
                        ru.lastCheckpointSeq !== undefined
                          ? ru.lastCheckpointSeq
                          : item.lastCheckpointSeq,
                      claimedAt: ru.claimedAt ?? item.claimedAt,
                      finishedAt: ru.finishedAt ?? item.finishedAt,
                      leaseExpiresAt: ru.leaseExpiresAt ?? item.leaseExpiresAt,
                      cancelRequestedAt:
                        ru.cancelRequestedAt ?? item.cancelRequestedAt,
                      summary: ru.summary !== undefined ? ru.summary : item.summary,
                      streamPreview:
                        ru.streamPreview === null ||
                        (ru.status && ru.status !== 'running' && ru.streamPreview === undefined)
                          ? undefined
                          : ru.streamPreview !== undefined
                            ? ru.streamPreview
                            : item.streamPreview,
                      events: Array.isArray(ru.events) ? ru.events : item.events,
                      producedPostSeq:
                        ru.producedPostSeq !== undefined
                          ? ru.producedPostSeq
                          : item.producedPostSeq,
                      rawFrames: resetFrames ? [] : item.rawFrames,
                      lastFrameSeq: resetFrames
                        ? 0
                        : Math.max(item.lastFrameSeq ?? 0, ru.lastFrameSeq ?? 0) ||
                          item.lastFrameSeq,
                    };
                  });
                  return touched ? { ...t, items: nextItems } : t;
                }),
              );
            }
            const isTerminal =
              ru.status !== undefined && ru.status !== 'running';
            if (!matchedRun || isTerminal || ru.hopBudgetPaused) {
              scheduleRefresh();
            }
            return;
          }

          if (innerPayload && typeof innerPayload === 'object') {
            const p = innerPayload as {
              thread?: Thread;
              hold?: MailGateHold;
              peerRequest?: PeerPairingRequest;
              resourceShare?: ResourceShare;
              agent?: Identity;
              workerResources?: WorkerResource[];
              approvalRecord?: ApprovalHistoryItem;
            };
            if (p.agent?.address) {
              const updatedAgent = p.agent;
              setIdentities((prev) =>
                prev.some((id) => sameIdentity(id.address, updatedAgent.address))
                  ? prev.map((id) =>
                      sameIdentity(id.address, updatedAgent.address) ? updatedAgent : id,
                    )
                  : [...prev, updatedAgent],
              );
            }
            if (Array.isArray(p.workerResources)) {
              setWorkerResources(p.workerResources);
            }
            if (p.approvalRecord?.id) {
              const rec = p.approvalRecord;
              setApprovalHistory((prev) =>
                prev.some((a) => a.id === rec.id)
                  ? prev.map((a) => (a.id === rec.id ? rec : a))
                  : [rec, ...prev],
              );
            }
            if (p.thread?.id) {
              const updatedThread = p.thread;
              setThreads((prev) =>
                prev.some((t) => t.id === updatedThread.id)
                  ? prev.map((t) => (t.id === updatedThread.id ? updatedThread : t))
                  : [updatedThread, ...prev],
              );
            }
            if (p.hold?.id) {
              const updatedHold = p.hold;
              setMailHolds((prev) =>
                prev.some((h) => h.id === updatedHold.id)
                  ? prev.map((h) => (h.id === updatedHold.id ? updatedHold : h))
                  : [...prev, updatedHold],
              );
            }
            if (p.peerRequest?.id) {
              const updatedReq = p.peerRequest;
              setPeerRequests((prev) =>
                prev.some((r) => r.id === updatedReq.id)
                  ? prev.map((r) => (r.id === updatedReq.id ? updatedReq : r))
                  : [updatedReq, ...prev],
              );
            }
            if (p.resourceShare?.id) {
              const updatedShare = p.resourceShare;
              setResourceShares((prev) =>
                prev.some((s) => s.id === updatedShare.id)
                  ? prev.map((s) => (s.id === updatedShare.id ? updatedShare : s))
                  : [...prev, updatedShare],
              );
            }
          }
          scheduleRefresh();
        });
      } catch (err) {
        backendConnectedRef.current = false;
        if (err instanceof ApiError && err.status === 401) {
          const details =
            err.details && typeof err.details === 'object'
              ? (err.details as { code?: string; issuer?: string; subject?: string })
              : undefined;
          if (!cancelled) {
            if (details?.code === 'unmapped_user') {
              setAuthState({
                kind: 'unmapped',
                issuer: details.issuer,
                subject: details.subject,
              });
            } else {
              setAuthState({
                kind: 'unauthorized',
                message: err.message,
              });
            }
            setBootstrapSettled(true);
          }
          return;
        }
        // Offline / pure Vite preview / unit test mode: keep demoData silently
        if (!cancelled) {
          reconcileInitialRoute(INITIAL_THREADS, INITIAL_PROJECTS, 'alice@laptop');
        }
      }
    })();

    return () => {
      cancelled = true;
      if (refreshTimer !== null) {
        clearTimeout(refreshTimer);
      }
      if (closeSse) {
        closeSse();
      }
    };
  }, [applyBootstrap, loadThreadWorkspace, refreshBootstrapFromBackend, sessionEpoch]);

  // Listen to browser Back/Forward navigation
  useEffect(() => {
    if (typeof window === 'undefined') return undefined;
    const handlePopState = () => {
      const route = parseStudioLocation(window.location);
      userNavigatedRef.current = true;
      initialRouteRef.current = route;
      skipNextHistoryWriteRef.current = true;
      lastWrittenPathRef.current = window.location.pathname;
      const nextRouteFocus = route.centerView === 'thread' ? (route.focusSeq ?? null) : null;
      lastWrittenFocusRef.current = nextRouteFocus;
      replaceNextFocusRef.current = false;

      if (route.centerView === 'thread') {
        const matched = resolveThreadFromRef(threadsRef.current, route.threadRef);
        const curViewer = viewerRef.current;
        const proj = matched?.projectId
          ? (projectsRef.current.find((pr) => pr.id === matched.projectId) ?? null)
          : null;
        if (!bootstrapSettledRef.current && route.threadRef) {
          setActiveThreadId(matched?.id ?? route.threadRef);
          setActiveProjectId(null);
          setCenterView('thread');
          setThreadFocusSeqState(nextRouteFocus);
          setRightPanelOpen(route.rightPanelOpen ?? defaultRightPanelOpen());
          setRightPanelMode(route.rightPanelMode ?? 'info');
          setFileBrowserOpenState(route.fileBrowserOpen ?? false);
          return;
        }
        if (matched && getThreadAccessHelper(matched, proj, curViewer, isSiteAdminRef.current).canRead) {
          setActiveThreadId(matched.id);
          setActiveProjectId(null);
          setCenterView('thread');
          setThreadFocusSeqState(nextRouteFocus);
          setRightPanelOpen(route.rightPanelOpen ?? defaultRightPanelOpen());
          setRightPanelMode(route.rightPanelMode ?? 'info');
          setFileBrowserOpenState(route.fileBrowserOpen ?? false);
          if (route.editorFile) {
            const targetFile = route.editorFile;
            setOpenTabsByThread((prev) => {
              const cur = prev[matched.id] ?? [];
              if (cur.includes(targetFile)) return prev;
              return { ...prev, [matched.id]: [...cur, targetFile] };
            });
            setActiveFileByThread((prev) => ({ ...prev, [matched.id]: targetFile }));
          }
          if (route.postSeq !== undefined) {
            scrollNonceRef.current += 1;
            setScrollTargetSeq({ seq: route.postSeq, nonce: scrollNonceRef.current });
          } else {
            setScrollTargetSeq(null);
          }
          if (
            backendConnectedRef.current &&
            route.rightPanelMode === 'editor' &&
            (route.rightPanelOpen ?? true)
          ) {
            void loadThreadWorkspace(matched.id);
          }
        } else {
          setCenterView('dashboard');
          setActiveProjectId(null);
          setThreadFocusSeqState(null);
        }
        return;
      }

      setThreadFocusSeqState(null);

      if (route.centerView === 'project' || route.centerView === 'project-wiki') {
        if (!bootstrapSettledRef.current && route.projectId) {
          setActiveProjectId(route.projectId);
          if (route.wikiSlug) {
            setActiveWikiSlugByProject((prev) => ({ ...prev, [route.projectId!]: route.wikiSlug! }));
          }
          setWikiDraftMode('view');
          setCenterView(route.centerView);
          return;
        }
        const proj = route.projectId
          ? projectsRef.current.find((p) => p.id === route.projectId)
          : undefined;
        if (proj && canViewProjectHelper(proj, viewerRef.current, isSiteAdminRef.current)) {
          setActiveProjectId(proj.id);
          if (route.wikiSlug) {
            setActiveWikiSlugByProject((prev) => ({ ...prev, [proj.id]: route.wikiSlug! }));
          }
          setWikiDraftMode('view');
          setCenterView(route.centerView);
        } else {
          setCenterView('dashboard');
          setActiveProjectId(null);
        }
        return;
      }

      setCenterView(route.centerView);
      setSettingsSection(route.settingsSection ?? 'general');
      setActiveProjectId(null);
      setWikiDraftMode('view');
    };

    window.addEventListener('popstate', handlePopState);
    return () => window.removeEventListener('popstate', handlePopState);
  }, [loadThreadWorkspace]);

  // Synchronize React navigation state out to window.history cleanly
  useEffect(() => {
    if (!bootstrapSettled || typeof window === 'undefined') return;

    const projectWikiSlug = activeProjectId
      ? (activeWikiSlugByProject[activeProjectId] ??
        wikiByProject[activeProjectId]?.[0]?.slug ??
        null)
      : null;

    let nextUrl = buildStudioUrl({
      centerView,
      settingsSection,
      threadId: activeThreadId,
      projectId: activeProjectId,
      wikiSlug: projectWikiSlug,
      rightPanelOpen,
      rightPanelMode,
      fileBrowserOpen,
      activeEditorFile: activeThreadId ? (activeFileByThread[activeThreadId] ?? null) : null,
      scrollPostSeq: centerView === 'thread' ? scrollTargetSeq?.seq : undefined,
      focusPostSeq:
        centerView === 'thread' && threadFocusSeq !== null ? threadFocusSeq : undefined,
    });

    const nextPathname = nextUrl.split(/[?#]/)[0] || '/';
    const nextFocus = centerView === 'thread' ? threadFocusSeq : null;
    const focusChanged = nextFocus !== lastWrittenFocusRef.current;
    if (
      centerView === 'project-wiki' &&
      window.location.pathname === nextPathname &&
      window.location.hash &&
      !window.location.hash.startsWith('#post-')
    ) {
      nextUrl = `${nextUrl}${window.location.hash}`;
    }

    const currentUrl =
      `${window.location.pathname}${window.location.search}${window.location.hash}`;

    if (nextUrl === currentUrl) {
      hasSyncedInitialUrlRef.current = true;
      skipNextHistoryWriteRef.current = false;
      optimisticSwapRef.current = false;
      replaceNextFocusRef.current = false;
      lastWrittenPathRef.current = nextPathname;
      lastWrittenFocusRef.current = nextFocus;
      return;
    }

    if (skipNextHistoryWriteRef.current) {
      skipNextHistoryWriteRef.current = false;
      hasSyncedInitialUrlRef.current = true;
      replaceNextFocusRef.current = false;
      lastWrittenPathRef.current = nextPathname;
      lastWrittenFocusRef.current = nextFocus;
      return;
    }

    const shouldReplace =
      (!hasSyncedInitialUrlRef.current && !userNavigatedRef.current) ||
      optimisticSwapRef.current ||
      (nextPathname === lastWrittenPathRef.current &&
        (!focusChanged || replaceNextFocusRef.current));

    try {
      if (shouldReplace) {
        window.history.replaceState(null, '', nextUrl);
      } else {
        window.history.pushState(null, '', nextUrl);
      }
    } catch {
      // Ignore history security errors in restricted iframes
    }

    hasSyncedInitialUrlRef.current = true;
    optimisticSwapRef.current = false;
    replaceNextFocusRef.current = false;
    lastWrittenPathRef.current = nextPathname;
    lastWrittenFocusRef.current = nextFocus;
  }, [
    bootstrapSettled,
    centerView,
    settingsSection,
    activeThreadId,
    activeProjectId,
    activeWikiSlugByProject,
    wikiByProject,
    rightPanelOpen,
    rightPanelMode,
    fileBrowserOpen,
    activeFileByThread,
    scrollTargetSeq,
    threadFocusSeq,
  ]);

  useEffect(() => {
    if (typeof document !== 'undefined') {
      document.documentElement.dataset.theme = theme;
    }
  }, [theme]);

  useEffect(() => {
    const timers = timersRef.current;
    return () => {
      for (const timer of timers) {
        clearTimeout(timer);
      }
      timers.clear();
    };
  }, []);

  const scheduleTimeout = useCallback((fn: () => void, delayMs: number) => {
    const handle = setTimeout(() => {
      timersRef.current.delete(handle);
      fn();
    }, delayMs);
    timersRef.current.add(handle);
  }, []);

  const getIdentity = useCallback(
    (address: string): Identity | undefined => {
      const clean = address.replace(/^@+/, '');
      const exact = identities.find((i) => i.address === clean);
      if (exact) return exact;
      const parsed = parseIdentityAddress(clean);
      const parsedUuid = parsed.uuid;
      if (parsedUuid && parsed.site) {
        const byUid = identities.find((i) => {
          const pi = parseIdentityAddress(i.address);
          return (
            Boolean(pi.uuid) &&
            pi.site.toLowerCase() === parsed.site.toLowerCase() &&
            pi.uuid!.toLowerCase() === parsedUuid.toLowerCase()
          );
        });
        if (byUid) return byUid;
      }
      if (parsed.site) {
        return identities.find(
          (i) =>
            parseIdentityAddress(i.address).shortAtSite.toLowerCase() ===
            parsed.shortAtSite.toLowerCase(),
        );
      }
      return undefined;
    },
    [identities],
  );

  const getProject = useCallback(
    (projectId: string | null): Project | null => {
      if (!projectId) return null;
      return projects.find((p) => p.id === projectId) ?? null;
    },
    [projects],
  );

  const canViewProject = useCallback(
    (project: Project, viewerAddr?: string): boolean =>
      canViewProjectHelper(project, viewerAddr ?? viewer, isSiteAdmin),
    [isSiteAdmin, viewer],
  );

  const canManageProject = useCallback(
    (project: Project, viewerAddr?: string): boolean =>
      canManageProjectHelper(project, viewerAddr ?? viewer, isSiteAdmin),
    [isSiteAdmin, viewer],
  );

  const canPinThread = useCallback(
    (thread: Thread, viewerAddr?: string): boolean => {
      const target = viewerAddr ?? viewer;
      const proj = getProject(thread.projectId);
      return canPinProjectThreadHelper(thread, proj, target, isSiteAdmin);
    },
    [getProject, isSiteAdmin, viewer],
  );

  const isThreadUserPinned = useCallback(
    (threadId: string, viewerAddr?: string): boolean =>
      isThreadUserPinnedHelper(userPinnedByViewer, viewerAddr ?? viewer, threadId),
    [userPinnedByViewer, viewer],
  );

  const isThreadUserArchived = useCallback(
    (threadId: string, viewerAddr?: string): boolean =>
      (userArchivedByViewer[viewerAddr ?? viewer] ?? []).includes(threadId),
    [userArchivedByViewer, viewer],
  );

  const setArchivedThreadsOpen = useCallback((open: boolean) => {
    setArchivedThreadsOpenState(open);
    if (open) {
      setIdentityPopoverState(null);
    }
  }, []);

  const getPendingMailHoldsForThread = useCallback(
    (threadId: string): MailGateHold[] =>
      mailHolds.filter((h) => h.threadId === threadId && h.status === 'pending'),
    [mailHolds],
  );

  const getVisiblePendingMailHolds = useCallback(
    (viewerAddr?: string): { hold: MailGateHold; thread: Thread }[] => {
      const target = viewerAddr ?? viewer;
      const out: { hold: MailGateHold; thread: Thread }[] = [];
      for (const hold of mailHolds) {
        if (hold.status !== 'pending') continue;
        const thread = threads.find((t) => t.id === hold.threadId);
        if (!thread) continue;
        const proj = getProject(thread.projectId);
        if (getThreadAccessHelper(thread, proj, target, isSiteAdmin).canRead) {
          out.push({ hold, thread });
        }
      }
      return out;
    },
    [getProject, isSiteAdmin, mailHolds, threads, viewer],
  );

  const getThreadAccess = useCallback(
    (thread: Thread, viewerAddr?: string): ThreadAccessInfo => {
      const proj = getProject(thread.projectId);
      return getThreadAccessHelper(thread, proj, viewerAddr ?? viewer, isSiteAdmin);
    },
    [getProject, isSiteAdmin, viewer],
  );

  const getVisibleProjects = useCallback(
    (): Project[] => projects.filter((p) => canViewProjectHelper(p, viewer, isSiteAdmin)),
    [isSiteAdmin, projects, viewer],
  );

  const getVisibleThreads = useCallback(
    (): Thread[] =>
      threads.filter((t) =>
        getThreadAccessHelper(t, getProject(t.projectId), viewer, isSiteAdmin).canRead,
      ),
    [getProject, isSiteAdmin, threads, viewer],
  );

  const getUnreadCountForThread = useCallback(
    (thread: Thread, viewerAddr?: string): number => {
      const targetViewer = viewerAddr ?? viewer;
      const proj = getProject(thread.projectId);
      if (!getThreadAccessHelper(thread, proj, targetViewer, isSiteAdmin).canRead) return 0;
      let count = 0;
      for (const item of thread.items) {
        if (
          item.type === 'post' &&
          item.author !== targetViewer &&
          item.unreadFor?.includes(targetViewer)
        ) {
          count += 1;
        }
      }
      return count;
    },
    [getProject, isSiteAdmin, viewer],
  );

  const getUnhandledMentionsForViewer = useCallback(
    (viewerAddr?: string): { thread: Thread; post: ThreadPostItem }[] => {
      const targetViewer = viewerAddr ?? viewer;
      const results: { thread: Thread; post: ThreadPostItem }[] = [];
      for (const thread of threads) {
        const proj = getProject(thread.projectId);
        if (!getThreadAccessHelper(thread, proj, targetViewer, isSiteAdmin).canRead) continue;
        for (const item of thread.items) {
          if (
            item.type === 'post' &&
            item.author !== targetViewer &&
            item.unhandledMentionFor?.includes(targetViewer)
          ) {
            results.push({ thread, post: item });
          }
        }
      }
      results.sort(
        (a, b) => Number(a.thread.status === 'closed') - Number(b.thread.status === 'closed'),
      );
      return results;
    },
    [getProject, isSiteAdmin, threads, viewer],
  );

  const getSubscribedUpdatesForViewer = useCallback(
    (viewerAddr?: string): { thread: Thread; unreadCount: number }[] => {
      const targetViewer = viewerAddr ?? viewer;
      const results: { thread: Thread; unreadCount: number }[] = [];
      for (const thread of threads) {
        const proj = getProject(thread.projectId);
        if (!getThreadAccessHelper(thread, proj, targetViewer, isSiteAdmin).canRead) continue;
        const isSub = thread.participants.some((p) => p.address === targetViewer && p.subscribed);
        if (!isSub) continue;
        const unreadCount = getUnreadCountForThread(thread, targetViewer);
        if (unreadCount > 0) {
          results.push({ thread, unreadCount });
        }
      }
      results.sort(
        (a, b) => Number(a.thread.status === 'closed') - Number(b.thread.status === 'closed'),
      );
      return results;
    },
    [getProject, getUnreadCountForThread, threads, viewer],
  );

  const getDashboardActionableCount = useCallback(
    (viewerAddr?: string): number =>
      getVisiblePendingMailHolds(viewerAddr).length +
      getUnhandledMentionsForViewer(viewerAddr).length +
      getSubscribedUpdatesForViewer(viewerAddr).length,
    [getSubscribedUpdatesForViewer, getUnhandledMentionsForViewer, getVisiblePendingMailHolds],
  );

  const computeThreadWakePlan = useCallback(
    (thread: Thread, draftText: string): WakePlan =>
      computeWakePlan(thread, draftText, viewer, identities, skippedWakeByThread[thread.id], {
        isReply: Boolean(replyTargetByThread[thread.id]),
      }),
    [identities, replyTargetByThread, skippedWakeByThread, viewer],
  );

  const getThreadWorkspaceSlug = useCallback(
    (thread: Thread): string => getThreadWorkspaceSlugHelper(thread),
    [],
  );

  const scheduleSimulatedRun = useCallback(
    (threadId: string, agentAddr: string, triggerSeq: number) => {
      const agentInfo = identities.find((i) => i.address === agentAddr);
      if (agentInfo?.archived || agentInfo?.status === 'archived') {
        return;
      }
      const runId = `r-${shortHex(5)}`;
      const runItemId = `run-item-${shortHex(6)}`;
      const harnessLabel = agentInfo?.harness
        ? `${agentInfo.harness} (${agentInfo.model ?? agentAddr})`
        : agentAddr;

      const newRun: ThreadRunItem = {
        type: 'run',
        id: runItemId,
        runId,
        agent: agentAddr,
        triggeredBySeq: triggerSeq,
        status: 'running',
        deliveryStage: 'queued',
        startedAt: nowTime(),
        duration: '已运行 0s',
        summary: `正在为 #${triggerSeq} 运行 ${harnessLabel}`,
        streamPreview: `正在物化工作区并读取至 #${triggerSeq} 的对话上下文...`,
        events: [
          {
            time: nowTime(),
            kind: 'tool',
            label: 'materialize_inbox',
            detail: '已将工作区附件同步至 .misakas/inbox/',
          },
          {
            time: nowTime(),
            kind: 'thought',
            label: 'delta_context',
            detail: `已加载至 #${triggerSeq} 的增量帖子上下文`,
          },
        ],
      };

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const updatedItems = t.items.map((item) => {
            if (item.type === 'post' && item.seq === triggerSeq) {
              return {
                ...item,
                triggeredRuns: [...item.triggeredRuns, runId],
              };
            }
            return item;
          });
          return {
            ...t,
            updatedAt: nowTime(),
            items: [...updatedItems, newRun],
          };
        }),
      );

      // Worker received (claimed) update
      scheduleTimeout(() => {
        setThreads((prev) =>
          prev.map((t) => {
            if (t.id !== threadId) return t;
            let touched = false;
            const nextItems = t.items.map((item) => {
              if (item.type !== 'run' || item.runId !== runId || item.status !== 'running') {
                return item;
              }
              touched = true;
              return {
                ...item,
                deliveryStage: 'claimed' as const,
              };
            });
            return touched ? { ...t, items: nextItems } : t;
          }),
        );
      }, 300);

      // Mid-run delivered-to-agent (dispatched) update
      scheduleTimeout(() => {
        setThreads((prev) =>
          prev.map((t) => {
            if (t.id !== threadId) return t;
            let touched = false;
            const nextItems = t.items.map((item) => {
              if (item.type !== 'run' || item.runId !== runId || item.status !== 'running') {
                return item;
              }
              touched = true;
              return {
                ...item,
                deliveryStage: 'running' as const,
                duration: '已运行 5s',
                streamPreview: `正在执行 ${harnessLabel} 校验检查并生成回复...`,
                events: [
                  ...item.events,
                  {
                    time: nowTime(),
                    kind: 'tool' as const,
                    label: 'harness_exec',
                    detail: `已执行 ${harnessLabel} 验证流程`,
                  },
                ],
              };
            });
            return touched ? { ...t, items: nextItems } : t;
          }),
        );
      }, 650);

      // Completion + simulated agent response post (+ automatic cross-harness/cross-site Mail Gate check)
      scheduleTimeout(() => {
        const snapshot = threadsRef.current.find((t) => t.id === threadId);
        if (!snapshot) return;
        const stillRunning = snapshot.items.some(
          (item) => item.type === 'run' && item.runId === runId && item.status === 'running',
        );
        if (!stillRunning) return;

        const replySeq = getMaxSeq(snapshot.items) + 1;
        const subscribedHumans = snapshot.participants
          .filter((p) => {
            if (!p.subscribed || p.address === agentAddr) return false;
            const info = identities.find((id) => id.address === p.address);
            return info?.kind === 'human';
          })
          .map((p) => p.address);

        const policy = mailGatePolicyRef.current;
        const senderInfo = identities.find((id) => id.address === agentAddr);
        const senderHarness = senderInfo?.harness ?? 'misaka';
        const senderSite = senderInfo?.site ?? 'laptop';

        const crossPeer = snapshot.participants
          .filter(
            (p) =>
              p.subscribed &&
              normalizeTriggerPolicy(p.triggerPolicy) === 'auto' &&
              p.address !== agentAddr,
          )
          .map((p) => identities.find((id) => id.address === p.address))
          .find((recipInfo) => {
            if (!recipInfo || recipInfo.kind !== 'agent') return false;
            if (recipInfo.archived || recipInfo.status === 'archived') return false;
            const isPaused = Boolean(policy.pausedSenders[agentAddr]?.paused);
            const isInbound = Boolean(policy.inboundHoldTargets[recipInfo.address]);
            return isPaused || isInbound;
          });

        let pendingFollowupHold: MailGateHold | null = null;
        if (crossPeer) {
          const recipHarness = crossPeer.harness ?? 'misaka';
          const recipSite = crossPeer.site;
          const crossHarness = senderHarness !== recipHarness;
          const crossSite = senderSite !== recipSite;
          const isInbound = Boolean(policy.inboundHoldTargets[crossPeer.address]);
          const scope: MailGateScope =
            crossHarness && crossSite
              ? 'both'
              : crossHarness
                ? 'cross-harness'
                : crossSite
                  ? 'cross-site'
                  : 'local';
          const reasonParts: string[] = [];
          if (policy.pausedSenders[agentAddr]?.paused) reasonParts.push('发送方已暂停');
          if (isInbound) reasonParts.push('接收方开启入站门禁');

          pendingFollowupHold = {
            id: `hold-${shortHex(6)}`,
            threadId,
            triggeredBySeq: replySeq,
            runId,
            direction: isInbound && !crossHarness && !crossSite ? 'inbound' : 'outbound',
            messageId: `env-${senderSite}-${shortHex(6)}`,
            sender: agentAddr,
            senderHarness,
            senderSite,
            recipient: crossPeer.address,
            recipientHarness: recipHarness,
            recipientSite: recipSite,
            scope,
            payloadPreview: `请求 ${formatMentionHandle(crossPeer.address)} (${recipHarness}@${recipSite}) 对 #${replySeq} 中的修改执行下游联合验证。`,
            attachmentPaths: [],
            revision: 1,
            contentHash: `sha256:${shortHex(12)}`,
            recipientsHash: `sha256:${shortHex(8)}`,
            attachmentsHash: `sha256:${shortHex(8)}`,
            reason: `${reasonParts.join(' · ')}，等待资源所有者审批放行`,
            status: 'pending',
            createdAt: nowTime(),
            approvers: crossPeer.creator ? [crossPeer.creator] : undefined,
          };
        }

        const replyBody = pendingFollowupHold
          ? `已通过 \`${harnessLabel}\` 完成对 #${triggerSeq} 的检查。尝试通过 \`misaka_send\` 将后续验证委派给 ${formatMentionHandle(pendingFollowupHold.recipient)}，该跨端邮件已被门禁策略拦截并等待人工审批。`
          : `已通过 \`${harnessLabel}\` 完成对 #${triggerSeq} 的验证。工作区 \`workspaces/${getThreadWorkspaceSlugHelper(snapshot)}/\` 各项检查均已顺利通过。`;

        setThreads((prev) =>
          prev.map((t) => {
            if (t.id !== threadId) return t;
            const runItem = t.items.find(
              (item): item is ThreadRunItem =>
                item.type === 'run' && item.runId === runId && item.status === 'running',
            );
            if (!runItem) return t;

            const replyPost: ThreadPostItem = {
              type: 'post',
              seq: replySeq,
              id: `msg-${shortHex(6)}`,
              author: agentAddr,
              createdAt: nowTime(),
              inReplyTo: triggerSeq,
              body: replyBody,
              mentions: pendingFollowupHold ? [pendingFollowupHold.recipient] : [],
              attachments: [],
              triggeredRuns: [],
              unreadFor: subscribedHumans,
            };

            const nextItems: ThreadTimelineItem[] = t.items.map((item) => {
              if (item.type !== 'run' || item.runId !== runId) return item;
              return {
                ...item,
                status: 'completed' as const,
                duration: '11.4s',
                producedPostSeq: replySeq,
                streamPreview: undefined,
                events: [
                  ...item.events,
                  {
                    time: nowTime(),
                    kind: 'mail' as const,
                    label: pendingFollowupHold ? 'misaka_send (held)' : 'finish_turn',
                    detail: pendingFollowupHold
                      ? `已发布 #${replySeq}；发往 ${formatMentionHandle(pendingFollowupHold.recipient)} 的邮件待审批`
                      : `已发布回复 #${replySeq}`,
                  },
                ],
              };
            });

            if (pendingFollowupHold) {
              nextItems.push(
                makeEventItem(
                  'mail-gate',
                  `拦截来自 ${formatMentionHandle(agentAddr)} 发往 ${formatMentionHandle(pendingFollowupHold.recipient)} 的协同请求`,
                  pendingFollowupHold.reason,
                ),
              );
            }

            return {
              ...t,
              updatedAt: nowTime(),
              items: [...nextItems, replyPost],
            };
          }),
        );

        if (pendingFollowupHold) {
          setMailHolds((prev) => [...prev, pendingFollowupHold]);
        }
        setCompactedContextByThread((prev) => {
          const cur = prev[threadId];
          if (!cur || cur[agentAddr] === undefined) return prev;
          const nextThread = { ...cur };
          delete nextThread[agentAddr];
          return { ...prev, [threadId]: nextThread };
        });
      }, 1600);
    },
    [identities, scheduleTimeout],
  );

  // Navigation & UI state actions
  const setTheme = useCallback((nextTheme: ThemeMode) => {
    setThemeState(nextTheme);
    if (backendConnectedRef.current) {
      void apiUpdatePreferences({ theme: nextTheme }).catch(() => {});
    }
  }, []);

  const setViewer = useCallback(
    (address: string) => {
      setViewerState(address);
      setIdentityPopoverState(null);

      setActiveProjectId((prevProjId) => {
        if (!prevProjId) return null;
        const proj = projects.find((p) => p.id === prevProjId);
        if (!proj || !canViewProjectHelper(proj, address, isSiteAdmin)) {
          setCenterView((cv) => (cv === 'project' || cv === 'project-wiki' ? 'dashboard' : cv));
          return null;
        }
        return prevProjId;
      });

      setActiveThreadId((prevThreadId) => {
        const curThread = threads.find((t) => t.id === prevThreadId);
        const curProj = curThread ? projects.find((p) => p.id === curThread.projectId) ?? null : null;
        if (curThread && getThreadAccessHelper(curThread, curProj, address, isSiteAdmin).canRead) {
          return prevThreadId;
        }
        const firstReadable = threads.find((t) => {
          const p = t.projectId ? projects.find((pr) => pr.id === t.projectId) ?? null : null;
          return getThreadAccessHelper(t, p, address, isSiteAdmin).canRead;
        });
        return firstReadable ? firstReadable.id : '';
      });
    },
    [isSiteAdmin, projects, threads],
  );

  const openDashboard = useCallback(() => {
    userNavigatedRef.current = true;
    setCenterView('dashboard');
    setActiveProjectId(null);
  }, []);

  const openGlobalWiki = useCallback(() => {
    userNavigatedRef.current = true;
    setCenterView('wiki');
    setActiveProjectId(null);
    setWikiDraftMode('view');
  }, []);

  const openUserSettings = useCallback((section: SettingsSection = 'general') => {
    userNavigatedRef.current = true;
    setSettingsSection(section);
    setCenterView('settings');
    setActiveProjectId(null);
  }, []);

  const closeSpawnAgentModal = useCallback(() => {
    setSpawnAgentModalOpen(false);
    setSpawnAgentOriginThreadId(null);
  }, []);

  const spawnAgent = useCallback(
    async (input: SpawnAgentInput): Promise<{ identity?: Identity; error?: string }> => {
      const worker = workerResources.find((w) => w.address === input.workerAddress);
      if (!worker) {
        return { error: '请选择一个可用的 Worker 资源' };
      }

      const rawName = input.name?.trim() ?? '';
      if (rawName) {
        if (!/^[A-Za-z0-9._-]+$/.test(rawName)) {
          return { error: '名称只能包含字母、数字、点、下划线或连字符' };
        }
        const duplicate = identities.some(
          (id) =>
            id.site === worker.site &&
            parseIdentityAddress(id.address).name.toLowerCase() === rawName.toLowerCase(),
        );
        if (duplicate) {
          return { error: `站点 ${worker.site} 上已存在同名身份 "${rawName}"（含已归档智能体）` };
        }
      }

      if (backendConnectedRef.current) {
        try {
          const created = await apiSpawnStudioAgent(input);
          setIdentities((prev) =>
            prev.some((i) => i.address === created.address)
              ? prev.map((i) => (i.address === created.address ? created : i))
              : [...prev, created],
          );
          void refreshBootstrapFromBackend();
          return { identity: created };
        } catch (err) {
          const message =
            err instanceof ApiError
              ? err.message
              : err instanceof Error
                ? err.message
                : '创建智能体失败';
          return { error: message };
        }
      }

      let shortName = rawName;
      if (!shortName) {
        let candidate = `${worker.harness || 'agent'}-${shortHex(4)}`;
        while (
          identities.some(
            (id) =>
              id.site === worker.site &&
              parseIdentityAddress(id.address).name.toLowerCase() === candidate.toLowerCase(),
          )
        ) {
          candidate = `${worker.harness || 'agent'}-${shortHex(4)}`;
        }
        shortName = candidate;
      }

      const originThread = input.originThreadId
        ? threads.find((t) => t.id === input.originThreadId)
        : undefined;
      const effRaw = input.reasoningEffort?.trim();
      const reasoningEffort =
        effRaw === 'low' || effRaw === 'medium' || effRaw === 'high' || effRaw === 'xhigh'
          ? effRaw
          : undefined;
      const sandboxMode = input.sandboxMode?.trim() || undefined;
      const newAgent: Identity = {
        address: `${shortName}@${worker.site}~${shortHex(8)}`,
        name: shortName,
        site: worker.site,
        kind: 'agent',
        displayName: input.displayName?.trim() || `${shortName} (${worker.harness})`,
        role: `${worker.harness} agent`,
        harness: worker.harness,
        model: input.model?.trim() || worker.defaultModel,
        sandboxMode,
        reasoningEffort,
        status: 'online',
        workerAddress: worker.address,
        creator: viewer,
        archived: false,
        originThreadId: originThread?.id,
        originThreadIid: originThread?.iid,
        originThreadTitle: originThread?.title,
        workingThreads: originThread
          ? [{ id: originThread.id, iid: originThread.iid, title: originThread.title }]
          : [],
      };
      setIdentities((prev) => [...prev, newAgent]);
      if (originThread) {
        setThreads((prev) =>
          prev.map((t) =>
            t.id === originThread.id && !t.participants.some((p) => p.address === newAgent.address)
              ? {
                  ...t,
                  participants: [
                    ...t.participants,
                    { address: newAgent.address, subscribed: true, triggerPolicy: 'auto' },
                  ],
                }
              : t,
          ),
        );
      }
      return { identity: newAgent };
    },
    [identities, refreshBootstrapFromBackend, threads, viewer, workerResources],
  );

  const spawnAndOpenAgentProfile = useCallback(
    async (
      anchorEl?: HTMLElement | null,
      options?: {
        originThreadId?: string | null;
        onSpawned?: (identity: Identity) => void;
      },
    ): Promise<{ identity?: Identity; error?: string }> => {
      const rawRect = anchorEl?.getBoundingClientRect();
      const vw = typeof window !== 'undefined' ? window.innerWidth : 1280;
      const vh = typeof window !== 'undefined' ? window.innerHeight : 800;
      const anchorRect =
        rawRect && (rawRect.width > 0 || rawRect.height > 0)
          ? {
              left: rawRect.left,
              right: rawRect.right,
              top: rawRect.top,
              bottom: rawRect.bottom,
              width: rawRect.width,
              height: rawRect.height,
            }
          : {
              left: Math.round(vw / 2 - 120),
              right: Math.round(vw / 2 + 120),
              top: Math.round(vh / 2 - 160),
              bottom: Math.round(vh / 2 - 120),
              width: 240,
              height: 40,
            };

      const firstWorker = workerResources[0];
      if (!firstWorker) {
        return { error: '请选择一个可用的 Worker 资源' };
      }

      const res = await spawnAgent({
        workerAddress: firstWorker.address,
        originThreadId: options?.originThreadId ?? undefined,
      });
      if (res.identity) {
        options?.onSpawned?.(res.identity);
        setIdentityPopoverState({ address: res.identity.address, anchorRect });
      }
      return res;
    },
    [spawnAgent, workerResources],
  );

  const openSpawnAgentModal = useCallback(
    (originThreadId?: string | null) => {
      void spawnAndOpenAgentProfile(null, { originThreadId: originThreadId ?? null });
    },
    [spawnAndOpenAgentProfile],
  );

  const updateAgent = useCallback(
    async (
      address: string,
      input: UpdateAgentInput,
    ): Promise<{ identity?: Identity; error?: string }> => {
      const target = identities.find((id) => id.address === address);
      if (!target) {
        return { error: `未找到智能体 ${address}` };
      }

      const parsedOld = parseIdentityAddress(target.address);
      const rawName = input.name?.trim();
      if (rawName) {
        if (!/^[A-Za-z0-9._-]+$/.test(rawName)) {
          return { error: '名称只能包含字母、数字、点、下划线或连字符' };
        }
        const duplicate = identities.some(
          (id) =>
            id.address !== target.address &&
            id.site === target.site &&
            parseIdentityAddress(id.address).name.toLowerCase() === rawName.toLowerCase(),
        );
        if (duplicate) {
          return { error: `站点 ${target.site} 上已存在同名身份 "${rawName}"（含已归档智能体）` };
        }
      }

      const applyIdentityUpdate = (updated: Identity) => {
        setIdentities((prev) =>
          prev.map((id) => (id.address === address || id.address === updated.address ? updated : id)),
        );
        if (updated.address !== address) {
          setThreads((prev) =>
            prev.map((t) => ({
              ...t,
              summaryAgent: t.summaryAgent === address ? updated.address : t.summaryAgent,
              participants: t.participants.map((p) =>
                p.address === address ? { ...p, address: updated.address } : p,
              ),
              items: t.items.map((item) => {
                if (item.type === 'run' && item.agent === address) {
                  return { ...item, agent: updated.address };
                }
                if (item.type === 'post' && item.author === address) {
                  return { ...item, author: updated.address };
                }
                return item;
              }),
            })),
          );
          setComposerDraftByThread((prev) => {
            const next: Record<string, string> = {};
            for (const [tid, draftText] of Object.entries(prev)) {
              next[tid] = replaceAgentMentionHandles(draftText, address, updated.address);
            }
            return next;
          });
          setIdentityPopoverState((prev) =>
            prev && prev.address === address ? { ...prev, address: updated.address } : prev,
          );
          setLastAgentRename((prev) => ({
            fromAddress: address,
            toAddress: updated.address,
            seq: (prev?.seq ?? 0) + 1,
          }));
        }
      };

      const { workerAddress: _omitWorkerAddress, ...safeInput } = input as UpdateAgentInput & {
        workerAddress?: string;
      };

      if (backendConnectedRef.current) {
        try {
          const updated = await apiUpdateStudioAgent(address, safeInput);
          applyIdentityUpdate(updated);
          void refreshBootstrapFromBackend();
          return { identity: updated };
        } catch (err) {
          const message =
            err instanceof ApiError
              ? err.message
              : err instanceof Error
                ? err.message
                : '更新智能体失败';
          return { error: message };
        }
      }

      const nextShort = rawName || parsedOld.name;
      const nextUuid = parsedOld.uuid || shortHex(8);
      const nextAddr =
        nextShort === parsedOld.name
          ? target.address
          : `${nextShort}@${target.site}~${nextUuid}`;
      const nextHarness = target.harness ?? 'agent';
      const nextModel =
        safeInput.model !== undefined ? safeInput.model.trim() || undefined : target.model;
      const effRaw =
        safeInput.reasoningEffort !== undefined
          ? safeInput.reasoningEffort.trim()
          : target.reasoningEffort;
      const nextEffort =
        effRaw === 'low' || effRaw === 'medium' || effRaw === 'high' || effRaw === 'xhigh'
          ? effRaw
          : undefined;
      const nextSandboxMode =
        safeInput.sandboxMode !== undefined
          ? safeInput.sandboxMode.trim() || undefined
          : target.sandboxMode;
      const nextDisplayName =
        safeInput.displayName?.trim() ||
        (!target.displayName || target.displayName === parsedOld.name
          ? nextShort
          : target.displayName);

      const updatedLocal: Identity = {
        ...target,
        address: nextAddr,
        name: nextShort,
        displayName: nextDisplayName,
        harness: nextHarness,
        model: nextModel,
        sandboxMode: nextSandboxMode,
        reasoningEffort: nextEffort,
        role: `${nextHarness} agent${nextModel ? ` · ${nextModel}` : ''}`,
      };
      applyIdentityUpdate(updatedLocal);
      return { identity: updatedLocal };
    },
    [identities, refreshBootstrapFromBackend],
  );

  const archiveAgent = useCallback((address: string) => {
    const archivedAt = nowTime();
    setIdentities((prev) =>
      prev.map((id) =>
        id.address === address
          ? { ...id, status: 'archived', archived: true, archivedAt }
          : id,
      ),
    );
    if (backendConnectedRef.current) {
      void apiArchiveStudioAgent(address)
        .then((updated) => {
          if (!updated?.address) return;
          setIdentities((prev) =>
            prev.map((id) => (id.address === updated.address ? updated : id)),
          );
        })
        .catch(() => {});
    }
  }, []);

  const openProjectDashboard = useCallback(
    (projectId: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canViewProjectHelper(proj, viewer, isSiteAdmin)) return;
      userNavigatedRef.current = true;
      setActiveProjectId(projectId);
      setWikiDraftMode('view');
      setCenterView('project');
    },
    [isSiteAdmin, projects, viewer],
  );

  const openProjectWiki = useCallback(
    (projectId: string, slug?: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canViewProjectHelper(proj, viewer, isSiteAdmin)) return;
      userNavigatedRef.current = true;
      setActiveProjectId(projectId);
      if (slug) {
        setActiveWikiSlugByProject((prev) => ({ ...prev, [projectId]: slug }));
      }
      setWikiDraftMode('view');
      setCenterView('project-wiki');
    },
    [isSiteAdmin, projects, viewer],
  );

  const openThread = useCallback(
    (threadId: string, scrollToSeq?: number) => {
      const target = threads.find((t) => t.id === threadId);
      if (!target) return;
      const proj = getProject(target.projectId);
      if (!getThreadAccessHelper(target, proj, viewer, isSiteAdmin).canRead) return;

      userNavigatedRef.current = true;
      setActiveThreadId(threadId);
      setCenterView('thread');
      setActiveProjectId(null);

      if (threadId !== activeThreadId || scrollToSeq === undefined) {
        setThreadFocusSeqState(null);
      }

      if (scrollToSeq !== undefined) {
        scrollNonceRef.current += 1;
        setScrollTargetSeq({ seq: scrollToSeq, nonce: scrollNonceRef.current });
      } else {
        setScrollTargetSeq(null);
      }

      setThreads((prev) =>
        prev.map((t) =>
          t.id === threadId ? { ...t, items: markPostsReadForViewer(t.items, viewer) } : t,
        ),
      );

      if (backendConnectedRef.current) {
        const upToSeq = getMaxSeq(target.items);
        void apiMarkThreadRead(threadId, upToSeq).catch(() => {});
        if (rightPanelOpen && rightPanelMode === 'editor') {
          void loadThreadWorkspace(threadId);
        }
      }
    },
    [
      activeThreadId,
      getProject,
      isSiteAdmin,
      loadThreadWorkspace,
      rightPanelMode,
      rightPanelOpen,
      threads,
      viewer,
    ],
  );

  const setThreadFocusSeq = useCallback(
    (seq: number | null, options?: { replace?: boolean }) => {
      userNavigatedRef.current = true;
      replaceNextFocusRef.current = Boolean(options?.replace);
      setThreadFocusSeqState(seq);
    },
    [],
  );

  const setSidebarSearch = useCallback((query: string) => {
    setSidebarSearchState(query);
  }, []);

  const setSidebarFilter = useCallback((filter: SidebarThreadFilter) => {
    setSidebarFilterState(filter);
  }, []);

  const setTimelineFilter = useCallback((filter: TimelineFilter) => {
    setTimelineFilterState(filter);
  }, []);

  const setIdentityPopover = useCallback((popover: IdentityPopoverState) => {
    setIdentityPopoverState(popover);
  }, []);

  const setDirectoryOpen = useCallback((open: boolean) => {
    setDirectoryOpenState(open);
  }, []);

  const openNewThreadModal = useCallback((defaultProjectId?: string | null) => {
    setEditingThreadDraftId(null);
    setNewThreadDefaultProjectId(defaultProjectId ?? null);
    setNewThreadModalOpen(true);
  }, []);

  const closeNewThreadModal = useCallback(() => {
    setNewThreadModalOpen(false);
    setEditingThreadDraftId(null);
  }, []);

  const openThreadDraft = useCallback((draftId: string) => {
    setEditingThreadDraftId(draftId);
    setNewThreadDefaultProjectId(null);
    setNewThreadModalOpen(true);
  }, []);

  const saveThreadDraft = useCallback(
    (input: {
      id?: string | null;
      title: string;
      prompt: string;
      projectId: string | null;
      summaryAgent: string | null;
    }): string => {
      const id = input.id || `draft-${shortHex(6)}`;
      const draft: NewThreadDraft = {
        id,
        title: input.title,
        prompt: input.prompt,
        projectId: input.projectId,
        summaryAgent: input.summaryAgent,
        updatedAt: nowTime(),
      };
      setUserThreadDraftsByViewer((prev) => ({
        ...prev,
        [viewer]: upsertThreadDraftHelper(prev[viewer] ?? [], draft),
      }));
      if (backendConnectedRef.current) {
        const payload = {
          title: input.title,
          prompt: input.prompt,
          projectId: input.projectId,
          summaryAgent: input.summaryAgent,
        };
        const req = input.id
          ? apiUpdateThreadDraft(input.id, payload)
          : apiCreateThreadDraft(payload);
        void req
          .then((srv) => {
            if (!srv?.id) return;
            setUserThreadDraftsByViewer((prev) => ({
              ...prev,
              [viewer]: upsertThreadDraftHelper(
                (prev[viewer] ?? []).filter((item) => item.id !== id),
                srv,
              ),
            }));
          })
          .catch(() => {});
      }
      return id;
    },
    [viewer],
  );

  const deleteThreadDraft = useCallback(
    (draftId: string) => {
      setUserThreadDraftsByViewer((prev) => ({
        ...prev,
        [viewer]: deleteThreadDraftHelper(prev[viewer] ?? [], draftId),
      }));
      setEditingThreadDraftId((prev) => (prev === draftId ? null : prev));
      if (backendConnectedRef.current) {
        void apiDeleteThreadDraft(draftId).catch(() => {});
      }
    },
    [viewer],
  );

  const setNewProjectModalOpen = useCallback((open: boolean) => {
    setNewProjectModalOpenState(open);
  }, []);

  const selectThreadRun = useCallback((threadId: string, runId: string | null) => {
    setSelectedRunIdByThread((prev) => ({ ...prev, [threadId]: runId }));
  }, []);

  const openRunInspector = useCallback(
    (runId: string, threadId?: string) => {
      const targetThreadId =
        threadId ??
        threads.find((t) =>
          t.items.some((item) => item.type === 'run' && (item.runId === runId || item.id === runId)),
        )?.id ??
        activeThreadId;
      if (targetThreadId) {
        setSelectedRunIdByThread((prev) => ({ ...prev, [targetThreadId]: runId }));
      }
      setRightPanelOpen(true);
      setRightPanelMode('runs');
    },
    [activeThreadId, threads],
  );

  // Dashboard & notification triage
  const markMentionHandled = useCallback(
    (threadId: string, postSeq: number) => {
      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          return {
            ...t,
            items: t.items.map((item) => {
              if (item.type !== 'post' || item.seq !== postSeq || !item.unhandledMentionFor) {
                return item;
              }
              return {
                ...item,
                unhandledMentionFor: item.unhandledMentionFor.filter((addr) => addr !== viewer),
              };
            }),
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiMarkMentionHandled(threadId, postSeq).catch(() => {});
      }
    },
    [viewer],
  );

  const markAllMentionsHandled = useCallback(() => {
    const watermarks: Record<string, number> = {};
    for (const t of threads) {
      const proj = t.projectId ? projects.find((p) => p.id === t.projectId) ?? null : null;
      if (getThreadAccessHelper(t, proj, viewer, isSiteAdmin).canRead) {
        watermarks[t.id] = getMaxSeq(t.items);
      }
    }
    setThreads((prev) =>
      prev.map((t) => {
        const proj = t.projectId ? projects.find((p) => p.id === t.projectId) ?? null : null;
        if (!getThreadAccessHelper(t, proj, viewer, isSiteAdmin).canRead) return t;
        return {
          ...t,
          items: t.items.map((item) => {
            if (item.type !== 'post' || !item.unhandledMentionFor?.includes(viewer)) {
              return item;
            }
            return {
              ...item,
              unhandledMentionFor: item.unhandledMentionFor.filter((addr) => addr !== viewer),
            };
          }),
        };
      }),
    );
    if (backendConnectedRef.current) {
      void apiHandleAllMentions(watermarks).catch(() => {});
    }
  }, [isSiteAdmin, projects, threads, viewer]);

  const markThreadRead = useCallback(
    (threadId: string) => {
      const target = threads.find((t) => t.id === threadId);
      const upToSeq = target ? getMaxSeq(target.items) : undefined;
      setThreads((prev) =>
        prev.map((t) =>
          t.id === threadId ? { ...t, items: markPostsReadForViewer(t.items, viewer) } : t,
        ),
      );
      if (backendConnectedRef.current) {
        void apiMarkThreadRead(threadId, upToSeq).catch(() => {});
      }
    },
    [threads, viewer],
  );

  const markAllThreadsRead = useCallback(() => {
    const watermarks: Record<string, number> = {};
    for (const t of threads) {
      const proj = t.projectId ? projects.find((p) => p.id === t.projectId) ?? null : null;
      if (getThreadAccessHelper(t, proj, viewer, isSiteAdmin).canRead) {
        watermarks[t.id] = getMaxSeq(t.items);
      }
    }
    setThreads((prev) =>
      prev.map((t) => {
        const proj = t.projectId ? projects.find((p) => p.id === t.projectId) ?? null : null;
        if (!getThreadAccessHelper(t, proj, viewer, isSiteAdmin).canRead) return t;
        return {
          ...t,
          items: markPostsReadForViewer(t.items, viewer),
        };
      }),
    );
    if (backendConnectedRef.current) {
      void apiMarkAllRead(watermarks).catch(() => {});
    }
  }, [isSiteAdmin, projects, threads, viewer]);

  // Projects & permissions
  const createProject = useCallback(
    (input: {
      name: string;
      description: string;
      initialMembers?: { address: string; permission: ProjectPermission }[];
    }): string | null => {
      const id = `proj-${shortHex(5)}`;
      const createdAt = nowTime();
      const seen = new Set<string>([viewer]);
      const members = (input.initialMembers ?? [])
        .filter((m) => {
          if (!m.address || seen.has(m.address)) return false;
          seen.add(m.address);
          return true;
        })
        .map((m) => ({
          address: m.address,
          permission: m.permission,
          addedAt: createdAt,
        }));

      const newProj: Project = {
        id,
        name: input.name.trim() || '未命名项目',
        description:
          input.description.trim() || `由 ${formatMentionHandle(viewer)} 管理的共享协作工作区`,
        status: 'active',
        creator: viewer,
        createdAt,
        members,
      };

      setProjects((prev) => [newProj, ...prev]);
      setWikiByProject((prev) => ({
        ...prev,
        [id]: [
          {
            slug: 'home',
            group: '概览与入门',
            title: `${newProj.name} · Wiki 首页`,
            body: `# ${newProj.name}\n\n${newProj.description}\n\n- 管理员：${formatMentionHandle(viewer)}\n`,
            updatedAt: createdAt,
            updatedBy: viewer,
          },
        ],
      }));
      userNavigatedRef.current = true;
      setActiveProjectId(id);
      setCenterView('project');
      setNewProjectModalOpenState(false);

      if (backendConnectedRef.current) {
        void apiCreateProject({
          name: newProj.name,
          description: newProj.description,
          initialMembers: members.map((m) => ({
            address: m.address,
            permission: m.permission,
          })),
        })
          .then((res) => {
            if (!res?.project) return;
            const srvProj = res.project;
            setProjects((prev) => prev.map((p) => (p.id === id ? srvProj : p)));
            if (res.wiki) {
              setWikiByProject((prev) => {
                const next = { ...prev };
                if (id !== srvProj.id) {
                  delete next[id];
                }
                next[srvProj.id] = res.wiki!;
                return next;
              });
            }
            if (id !== srvProj.id) {
              optimisticSwapRef.current = true;
            }
            setActiveProjectId((cur) => (cur === id ? srvProj.id : cur));
          })
          .catch(() => {});
      }

      return id;
    },
    [viewer],
  );

  const addProjectMember = useCallback(
    (projectId: string, address: string, permission: ProjectPermission) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canManageProjectHelper(proj, viewer, isSiteAdmin)) return;
      if (!address || address === proj.creator) return;
      if (!identities.some((i) => i.address === address)) return;

      const addedAt = nowTime();
      setProjects((prev) =>
        prev.map((p) => {
          if (p.id !== projectId) return p;
          const exists = p.members.some((m) => m.address === address);
          const nextMembers = exists
            ? p.members.map((m) => (m.address === address ? { ...m, permission } : m))
            : [...p.members, { address, permission, addedAt }];
          return { ...p, members: nextMembers };
        }),
      );
      setThreads((prev) =>
        prev.map((t) =>
          t.projectId === projectId
            ? {
                ...t,
                items: [
                  ...t.items,
                  makeEventItem(
                    viewer,
                    `授予 ${formatMentionHandle(address)} 在 ${proj.name} 中的${
                      permission === 'admin'
                        ? '管理员'
                        : permission === 'talk'
                          ? '可发言'
                          : '只读'
                    }权限`,
                  ),
                ],
              }
            : t,
        ),
      );

      if (backendConnectedRef.current) {
        void apiAddProjectMember(projectId, { address, permission })
          .then((srvProj) => {
            if (srvProj?.id) {
              setProjects((prev) => prev.map((p) => (p.id === projectId ? srvProj : p)));
            }
          })
          .catch(() => {});
      }
    },
    [identities, isSiteAdmin, projects, viewer],
  );

  const updateProjectMemberPermission = useCallback(
    (projectId: string, address: string, permission: ProjectPermission) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canManageProjectHelper(proj, viewer, isSiteAdmin)) return;
      if (!proj.members.some((m) => m.address === address)) return;

      setProjects((prev) =>
        prev.map((p) =>
          p.id === projectId
            ? {
                ...p,
                members: p.members.map((m) =>
                  m.address === address ? { ...m, permission } : m,
                ),
              }
            : p,
        ),
      );
      setThreads((prev) =>
        prev.map((t) =>
          t.projectId === projectId
            ? {
                ...t,
                items: [
                  ...t.items,
                  makeEventItem(
                    viewer,
                    `将 ${formatMentionHandle(address)} 的项目权限更新为${
                      permission === 'admin'
                        ? '管理员'
                        : permission === 'talk'
                          ? '可发言'
                          : '只读'
                    }`,
                  ),
                ],
              }
            : t,
        ),
      );

      if (backendConnectedRef.current) {
        void apiUpdateProjectMember(projectId, address, { permission })
          .then((srvProj) => {
            if (srvProj?.id) {
              setProjects((prev) => prev.map((p) => (p.id === projectId ? srvProj : p)));
            }
          })
          .catch(() => {});
      }
    },
    [isSiteAdmin, projects, viewer],
  );

  const removeProjectMember = useCallback(
    (projectId: string, address: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canManageProjectHelper(proj, viewer, isSiteAdmin)) return;
      if (address === proj.creator || !proj.members.some((m) => m.address === address)) return;

      setProjects((prev) =>
        prev.map((p) =>
          p.id === projectId
            ? { ...p, members: p.members.filter((m) => m.address !== address) }
            : p,
        ),
      );
      setThreads((prev) =>
        prev.map((t) =>
          t.projectId === projectId
            ? {
                ...t,
                items: [
                  ...t.items,
                  makeEventItem(viewer, `将 ${formatMentionHandle(address)} 移出项目 ${proj.name}`),
                ],
              }
            : t,
        ),
      );

      if (backendConnectedRef.current) {
        void apiRemoveProjectMember(projectId, address).catch(() => {});
      }
    },
    [isSiteAdmin, projects, viewer],
  );

  const updateProjectDescription = useCallback(
    (projectId: string, description: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canManageProjectHelper(proj, viewer, isSiteAdmin)) return;
      const clean = description.trim();
      setProjects((prev) =>
        prev.map((p) => (p.id === projectId ? { ...p, description: clean } : p)),
      );
      if (backendConnectedRef.current) {
        void apiUpdateProject(projectId, { description: clean }).catch(() => {});
      }
    },
    [isSiteAdmin, projects, viewer],
  );

  const selectProjectWikiPage = useCallback((projectId: string, slug: string) => {
    setActiveWikiSlugByProject((prev) => ({ ...prev, [projectId]: slug }));
    setWikiDraftMode('view');
  }, []);

  const startNewWikiPage = useCallback(
    (projectId: string, defaultGroup?: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj) return;
      const canEdit =
        proj.creator === viewer ||
        proj.members.some(
          (m) => m.address === viewer && (m.permission === 'talk' || m.permission === 'admin'),
        );
      if (!canEdit) return;
      const pages = wikiByProject[projectId] ?? [];
      setWikiDraftGroup(defaultGroup?.trim() || pages[0]?.group || '概览与规范');
      setWikiDraftTitle('');
      setWikiDraftBody('# ');
      setWikiDraftMode('new');
    },
    [projects, viewer, wikiByProject],
  );

  const startEditWikiPage = useCallback(
    (projectId: string, slug?: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj) return;
      const canEdit =
        proj.creator === viewer ||
        proj.members.some(
          (m) => m.address === viewer && (m.permission === 'talk' || m.permission === 'admin'),
        );
      if (!canEdit) return;
      const pages = wikiByProject[projectId] ?? [];
      const targetSlug = slug ?? activeWikiSlugByProject[projectId] ?? pages[0]?.slug;
      const targetPage = pages.find((p) => p.slug === targetSlug) ?? pages[0];
      if (!targetPage) return;
      setActiveWikiSlugByProject((prev) => ({ ...prev, [projectId]: targetPage.slug }));
      setWikiDraftGroup(targetPage.group || '概览与规范');
      setWikiDraftTitle(targetPage.title);
      setWikiDraftBody(prettifyComposerText(targetPage.body));
      setWikiDraftMode('edit');
    },
    [activeWikiSlugByProject, projects, viewer, wikiByProject],
  );

  const updateWikiDraft = useCallback(
    (patch: Partial<{ group: string; title: string; body: string }>) => {
      if (patch.group !== undefined) setWikiDraftGroup(patch.group);
      if (patch.title !== undefined) setWikiDraftTitle(patch.title);
      if (patch.body !== undefined) setWikiDraftBody(prettifyComposerText(patch.body));
    },
    [],
  );

  const cancelWikiPageEdit = useCallback(() => {
    setWikiDraftMode('view');
  }, []);

  const saveProjectWikiPage = useCallback(
    (
      projectId: string,
      input: { originalSlug?: string; group?: string; title: string; body: string },
    ): string | null => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj) return null;
      const canEdit =
        proj.creator === viewer ||
        proj.members.some(
          (m) => m.address === viewer && (m.permission === 'talk' || m.permission === 'admin'),
        );
      if (!canEdit) return null;

      const group = input.group?.trim() || '概览与规范';
      const title = input.title.trim() || '未命名 Wiki 页面';
      const body = input.body;
      const updatedAt = nowTime();
      const existing = wikiByProject[projectId] ?? [];

      let targetSlug = input.originalSlug;
      if (!targetSlug) {
        const asciiBase = title
          .toLowerCase()
          .replace(/[^a-z0-9]+/g, '-')
          .replace(/^-+|-+$/g, '');
        let candidate = asciiBase || `page-${shortHex(4)}`;
        if (existing.some((p) => p.slug === candidate)) {
          candidate = `${candidate}-${shortHex(3)}`;
        }
        targetSlug = candidate;
      }

      const finalSlug = targetSlug;
      setWikiByProject((prev) => {
        const list = prev[projectId] ?? [];
        const hasPage = list.some((p) => p.slug === finalSlug);
        const nextList = hasPage
          ? list.map((p) =>
              p.slug === finalSlug
                ? { ...p, group, title, body, updatedAt, updatedBy: viewer }
                : p,
            )
          : [...list, { slug: finalSlug, group, title, body, updatedAt, updatedBy: viewer }];
        return { ...prev, [projectId]: nextList };
      });
      setActiveWikiSlugByProject((prev) => ({ ...prev, [projectId]: finalSlug }));
      setWikiDraftMode('view');

      if (backendConnectedRef.current) {
        const req = input.originalSlug
          ? apiUpsertWikiPage(projectId, finalSlug, { group, title, body })
          : apiCreateWikiPage(projectId, { slug: finalSlug, group, title, body });
        void req
          .then((srvPage) => {
            if (!srvPage?.slug) return;
            setWikiByProject((prev) => {
              const list = prev[projectId] ?? [];
              const replaced = list.some((p) => p.slug === finalSlug)
                ? list.map((p) => (p.slug === finalSlug ? srvPage : p))
                : [...list, srvPage];
              return { ...prev, [projectId]: replaced };
            });
            setActiveWikiSlugByProject((prev) => ({ ...prev, [projectId]: srvPage.slug }));
          })
          .catch(() => {});
      }

      return finalSlug;
    },
    [projects, viewer, wikiByProject],
  );

  const deleteProjectWikiPage = useCallback(
    (projectId: string, slug: string) => {
      const proj = projects.find((p) => p.id === projectId);
      if (!proj || !canManageProjectHelper(proj, viewer, isSiteAdmin)) return;
      const list = wikiByProject[projectId] ?? [];
      if (list.length <= 1) return;
      const nextList = list.filter((p) => p.slug !== slug);
      setWikiByProject((prev) => ({ ...prev, [projectId]: nextList }));
      setActiveWikiSlugByProject((prev) => ({
        ...prev,
        [projectId]: nextList[0]?.slug ?? 'home',
      }));
      if (backendConnectedRef.current) {
        void apiDeleteWikiPage(projectId, slug).catch(() => {});
      }
    },
    [isSiteAdmin, projects, viewer, wikiByProject],
  );

  const moveThreadToProject = useCallback(
    (threadId: string, projectId: string | null) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread) return;
      const curProj = getProject(thread.projectId);
      if (!getThreadAccessHelper(thread, curProj, viewer, isSiteAdmin).canTalk) return;

      const nextProj = getProject(projectId);
      if (projectId !== null) {
        if (!nextProj) return;
        const canTalkTarget =
          isSiteAdmin ||
          sameIdentity(nextProj.creator, viewer) ||
          nextProj.members.some(
            (m) =>
              sameIdentity(m.address, viewer) &&
              (m.permission === 'talk' || m.permission === 'admin'),
          );
        if (!canTalkTarget) return;
      }

      if (thread.projectId === projectId) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const ev = makeEventItem(
            viewer,
            nextProj
              ? `将话题移入项目「${nextProj.name}」`
              : '将话题移出项目，转为直接参与者对话',
          );
          return {
            ...t,
            projectId,
            pinned: false,
            pinnedBy: undefined,
            pinnedAt: undefined,
            updatedAt: nowTime(),
            items: [...t.items, ev],
          };
        }),
      );

      if (backendConnectedRef.current) {
        void apiUpdateThread(threadId, { projectId })
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [getProject, isSiteAdmin, threads, viewer],
  );

  // Threads & subscriptions
  const createThread = useCallback(
    (input: {
      title: string;
      prompt: string;
      projectId: string | null;
      summaryAgent: string | null;
      spawnAgent?: SpawnAgentInput;
    }): string | null => {
      const targetProject = getProject(input.projectId);
      if (input.projectId !== null) {
        if (!targetProject) return null;
        const canTalkProj =
          targetProject.creator === viewer ||
          targetProject.members.some(
            (m) => m.address === viewer && (m.permission === 'talk' || m.permission === 'admin'),
          );
        if (!canTalkProj) return null;
      }

      const body = input.prompt.trim();
      if (!body) return null;

      const title = input.title.trim() || deriveThreadTitle(body);
      const nextIid = threads.reduce((max, t) => Math.max(max, t.iid), 0) + 1;
      const id = threads.some((t) => t.id === `th-${nextIid}`)
        ? `th-${nextIid}-${shortHex(4)}`
        : `th-${nextIid}`;
      const createdAt = nowTime();
      const viewerIdentity = identities.find((i) => i.address === viewer);
      const hostSite = viewerIdentity?.site ?? 'laptop';

      let effectiveIdentities = identities;
      let offlineSpawned: Identity | null = null;
      if (!backendConnectedRef.current && input.spawnAgent) {
        const worker = workerResources.find((w) => w.address === input.spawnAgent!.workerAddress);
        if (worker) {
          let shortName =
            input.spawnAgent.name?.trim() || `${worker.harness || 'agent'}-${shortHex(4)}`;
          while (
            effectiveIdentities.some(
              (existing) =>
                existing.site === worker.site &&
                parseIdentityAddress(existing.address).name.toLowerCase() ===
                  shortName.toLowerCase(),
            )
          ) {
            shortName = `${worker.harness || 'agent'}-${shortHex(4)}`;
          }
          const effRaw = input.spawnAgent.reasoningEffort?.trim();
          const reasoningEffort =
            effRaw === 'low' || effRaw === 'medium' || effRaw === 'high' || effRaw === 'xhigh'
              ? effRaw
              : undefined;
          offlineSpawned = {
            address: `${shortName}@${worker.site}~${shortHex(8)}`,
            name: shortName,
            site: worker.site,
            kind: 'agent',
            displayName:
              input.spawnAgent.displayName?.trim() || `${shortName} (${worker.harness})`,
            role: `${worker.harness} agent`,
            harness: worker.harness,
            model: input.spawnAgent.model?.trim() || worker.defaultModel,
            reasoningEffort,
            status: 'online',
            workerAddress: worker.address,
            creator: viewer,
            archived: false,
            originThreadId: id,
            originThreadIid: nextIid,
            originThreadTitle: title,
            workingThreads: [{ id, iid: nextIid, title }],
          };
          effectiveIdentities = [...effectiveIdentities, offlineSpawned];
          setIdentities(effectiveIdentities);
        }
      }

      const baseThread: Thread = {
        id,
        iid: nextIid,
        projectId: input.projectId,
        hostSite,
        title,
        status: 'open',
        starter: viewer,
        createdAt,
        updatedAt: createdAt,
        labels: [],
        summaryAgent: input.summaryAgent,
        summary: '',
        summaryUpdatedAt: null,
        participants: [
          { address: viewer, subscribed: true },
          ...(offlineSpawned
            ? [
                {
                  address: offlineSpawned.address,
                  subscribed: true,
                  triggerPolicy: 'auto' as const,
                },
              ]
            : []),
        ],
        items: [],
      };

      const plan = computeWakePlan(baseThread, body, viewer, effectiveIdentities);
      const mentions = extractMentions(body, effectiveIdentities);

      const participants = [...baseThread.participants];
      const notifiedHumans: string[] = [];
      const activeAgents: string[] = [];

      for (const h of plan.humans) {
        if (h.skipped) continue;
        if (targetProject && !canViewProjectHelper(targetProject, h.address, false)) continue;
        notifiedHumans.push(h.address);
        if (!participants.some((p) => p.address === h.address)) {
          participants.push({ address: h.address, subscribed: true });
        }
      }

      for (const a of plan.agents) {
        if (a.skipped) continue;
        activeAgents.push(a.address);
        if (!participants.some((p) => p.address === a.address)) {
          participants.push({ address: a.address, subscribed: true, triggerPolicy: 'mention' });
        }
      }

      const post1: ThreadPostItem = {
        type: 'post',
        seq: 1,
        id: `msg-${shortHex(6)}`,
        author: viewer,
        createdAt,
        inReplyTo: null,
        body,
        mentions,
        attachments: [],
        triggeredRuns: [],
        unreadFor: notifiedHumans,
        unhandledMentionFor: notifiedHumans.filter((addr) => mentions.includes(addr)),
      };

      const newThread: Thread = {
        ...baseThread,
        participants,
        items: [post1],
      };

      setThreads((prev) => [newThread, ...prev]);
      const notesBody = `# ${title}\n\n由 ${formatMentionHandle(viewer)} 发起\n`;
      const metaBody = JSON.stringify(
        { thread_id: id, iid: nextIid, project_id: input.projectId },
        null,
        2,
      );
      setFilesByThread((prev) => ({
        ...prev,
        [id]: [
          {
            path: 'NOTES.md',
            content: notesBody,
            savedContent: notesBody,
            updatedAt: createdAt,
          },
          {
            path: '.misakas/thread.json',
            content: metaBody,
            savedContent: metaBody,
            updatedAt: createdAt,
          },
        ],
      }));
      setGitByThread((prev) => ({
        ...prev,
        [id]: {
          branch: 'main',
          commit: shortHex(12),
          upstream: 'origin/main',
          ahead: 0,
          behind: 0,
          headFiles: { 'NOTES.md': notesBody },
          ignoredPaths: ['.misakas/'],
        },
      }));
      userNavigatedRef.current = true;
      setActiveThreadId(id);
      setCenterView('thread');
      setNewThreadModalOpen(false);

      if (backendConnectedRef.current) {
        void apiCreateThread(
          buildCreateThreadWirePayloadHelper(
            {
              title,
              prompt: body,
              projectId: input.projectId,
              summaryAgent: input.summaryAgent,
              spawnAgent: input.spawnAgent,
            },
            effectiveIdentities,
          ),
        )
          .then((res) => {
            if (!res?.thread) return;
            const srvThread = res.thread;
            setThreads((prev) => {
              const filtered = prev.filter((t) => t.id !== id && t.id !== srvThread.id);
              return [srvThread, ...filtered];
            });
            if (id !== srvThread.id) {
              optimisticSwapRef.current = true;
            }
            setActiveThreadId((cur) => (cur === id ? srvThread.id : cur));
            if (res.files) {
              setFilesByThread((prev) => {
                const next = { ...prev };
                if (id !== srvThread.id) delete next[id];
                next[srvThread.id] = res.files!;
                return next;
              });
            }
            if (res.git) {
              setGitByThread((prev) => {
                const next = { ...prev };
                if (id !== srvThread.id) delete next[id];
                next[srvThread.id] = res.git!;
                return next;
              });
            }
            if (input.spawnAgent) {
              void refreshBootstrapFromBackend();
            }
          })
          .catch(() => {});
      } else {
        for (const agentAddr of activeAgents) {
          scheduleSimulatedRun(id, agentAddr, 1);
        }
      }

      return id;
    },
    [
      getProject,
      identities,
      refreshBootstrapFromBackend,
      scheduleSimulatedRun,
      threads,
      viewer,
      workerResources,
    ],
  );

  const toggleThreadPinned = useCallback(
    (threadId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !canPinThread(thread)) return;
      const nextPinned = !thread.pinned;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const ev = makeEventItem(
            viewer,
            `${nextPinned ? '置顶' : '取消置顶'}了话题 #${t.iid}`,
          );
          return {
            ...t,
            pinned: nextPinned,
            pinnedBy: nextPinned ? viewer : undefined,
            pinnedAt: nextPinned ? nowTime() : undefined,
            items: [...t.items, ev],
          };
        }),
      );

      if (backendConnectedRef.current) {
        const req = nextPinned ? apiPinThread(threadId) : apiUnpinThread(threadId);
        void req
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [canPinThread, threads, viewer],
  );

  const toggleUserThreadPinned = useCallback(
    (threadId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canRead) return;
      const wasPinned = isThreadUserPinnedHelper(userPinnedByViewer, viewer, threadId);
      setUserPinnedByViewer((prev) => ({
        ...prev,
        [viewer]: toggleUserPinnedListHelper(prev[viewer] ?? [], threadId),
      }));
      if (backendConnectedRef.current) {
        const req = wasPinned ? apiUnpinUserThread(threadId) : apiPinUserThread(threadId);
        void req.catch(() => {});
      }
    },
    [getThreadAccess, threads, userPinnedByViewer, viewer],
  );

  const toggleUserThreadArchived = useCallback(
    (threadId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canRead) return;
      const prevList = userArchivedByViewer[viewer] ?? [];
      const wasArchived = prevList.includes(threadId);
      const nextList = wasArchived
        ? prevList.filter((id) => id !== threadId)
        : [threadId, ...prevList];

      setUserArchivedByViewer((prev) => ({
        ...prev,
        [viewer]: nextList,
      }));

      if (!wasArchived && centerView === 'thread' && activeThreadId === threadId) {
        const archivedSet = new Set(nextList);
        const nextVisible = threads.find(
          (t) =>
            t.id !== threadId &&
            !archivedSet.has(t.id) &&
            getThreadAccess(t).canRead,
        );
        if (nextVisible) {
          userNavigatedRef.current = true;
          setActiveThreadId(nextVisible.id);
          setCenterView('thread');
        } else {
          userNavigatedRef.current = true;
          setCenterView('dashboard');
          setActiveProjectId(null);
        }
      }

      if (backendConnectedRef.current) {
        pendingArchiveOpsRef.current += 1;
        const req = wasArchived
          ? apiUnarchiveUserThread(threadId)
          : apiArchiveUserThread(threadId);
        void req
          .catch(() => {})
          .finally(() => {
            pendingArchiveOpsRef.current = Math.max(0, pendingArchiveOpsRef.current - 1);
            if (pendingArchiveOpsRef.current === 0) {
              void refreshBootstrapFromBackend();
            }
          });
      }
    },
    [
      activeThreadId,
      centerView,
      getThreadAccess,
      refreshBootstrapFromBackend,
      threads,
      userArchivedByViewer,
      viewer,
    ],
  );

  const createVirtualDirectory = useCallback(
    (name: string, parentId: string | null = null): string | null => {
      const cleanName = name.trim();
      if (!cleanName) return null;
      const newId = `vdir-${shortHex(6)}`;
      const curDirs = userVirtualDirsByViewer[viewer] ?? [];
      const validParentId =
        parentId && curDirs.some((d) => d.id === parentId) ? parentId : null;
      setUserVirtualDirsByViewer((prev) => {
        const cur = prev[viewer] ?? [];
        const resolvedParent =
          parentId && cur.some((d) => d.id === parentId) ? parentId : null;
        const expandedCur = resolvedParent
          ? cur.map((d) => (d.id === resolvedParent ? { ...d, collapsed: false } : d))
          : cur;
        return {
          ...prev,
          [viewer]: [
            ...expandedCur,
            { id: newId, name: cleanName, parentId: resolvedParent, collapsed: false },
          ],
        };
      });
      if (backendConnectedRef.current) {
        void apiCreateVirtualDirectory({ name: cleanName, parentId: validParentId })
          .then((srvDir) => {
            if (!srvDir?.id || srvDir.id === newId) return;
            setUserVirtualDirsByViewer((prev) => ({
              ...prev,
              [viewer]: (prev[viewer] ?? []).map((d) => {
                if (d.id === newId) return srvDir;
                if (d.parentId === newId) return { ...d, parentId: srvDir.id };
                return d;
              }),
            }));
            setUserThreadDirByViewer((prev) => {
              const curMap = prev[viewer] ?? {};
              const nextMap: Record<string, string> = {};
              for (const [k, v] of Object.entries(curMap)) {
                nextMap[k] = v === newId ? srvDir.id : v;
              }
              return { ...prev, [viewer]: nextMap };
            });
          })
          .catch(() => {});
      }
      return newId;
    },
    [userVirtualDirsByViewer, viewer],
  );

  const renameVirtualDirectory = useCallback(
    (dirId: string, name: string) => {
      const cleanName = name.trim();
      if (!cleanName) return;
      setUserVirtualDirsByViewer((prev) => {
        const cur = prev[viewer] ?? [];
        return {
          ...prev,
          [viewer]: cur.map((d) => (d.id === dirId ? { ...d, name: cleanName } : d)),
        };
      });
      if (backendConnectedRef.current) {
        void apiUpdateVirtualDirectory(dirId, { name: cleanName }).catch(() => {});
      }
    },
    [viewer],
  );

  const deleteVirtualDirectory = useCallback(
    (dirId: string) => {
      const currentDirs = userVirtualDirsByViewer[viewer] ?? [];
      const currentMap = userThreadDirByViewer[viewer] ?? {};
      const res = deleteVirtualDirHelper(currentDirs, currentMap, dirId);
      setUserVirtualDirsByViewer((prev) => ({ ...prev, [viewer]: res.dirs }));
      setUserThreadDirByViewer((prev) => ({ ...prev, [viewer]: res.threadDirMap }));
      if (backendConnectedRef.current) {
        void apiDeleteVirtualDirectory(dirId).catch(() => {});
      }
    },
    [userThreadDirByViewer, userVirtualDirsByViewer, viewer],
  );

  const toggleVirtualDirectoryCollapsed = useCallback(
    (dirId: string) => {
      const target = (userVirtualDirsByViewer[viewer] ?? []).find((d) => d.id === dirId);
      const nextCollapsed = target ? !target.collapsed : true;
      setUserVirtualDirsByViewer((prev) => {
        const cur = prev[viewer] ?? [];
        return {
          ...prev,
          [viewer]: cur.map((d) => (d.id === dirId ? { ...d, collapsed: !d.collapsed } : d)),
        };
      });
      if (backendConnectedRef.current) {
        void apiUpdateVirtualDirectory(dirId, { collapsed: nextCollapsed }).catch(() => {});
      }
    },
    [userVirtualDirsByViewer, viewer],
  );

  const moveThreadToVirtualDirectory = useCallback(
    (threadId: string, targetDirId: string | null) => {
      if (targetDirId !== null) {
        const curDirs = userVirtualDirsByViewer[viewer] ?? [];
        if (!curDirs.some((d) => d.id === targetDirId)) return;
        setUserVirtualDirsByViewer((prev) => {
          const list = prev[viewer] ?? [];
          if (!list.some((d) => d.id === targetDirId && d.collapsed)) return prev;
          return {
            ...prev,
            [viewer]: list.map((d) =>
              d.id === targetDirId ? { ...d, collapsed: false } : d,
            ),
          };
        });
      }
      setUserThreadDirByViewer((prev) => ({
        ...prev,
        [viewer]: assignThreadToVirtualDirHelper(prev[viewer] ?? {}, threadId, targetDirId),
      }));
      if (backendConnectedRef.current) {
        void apiAssignThreadDirectory(threadId, targetDirId).catch(() => {});
      }
    },
    [userVirtualDirsByViewer, viewer],
  );

  const moveVirtualDirectory = useCallback(
    (dirId: string, targetParentId: string | null) => {
      setUserVirtualDirsByViewer((prev) => ({
        ...prev,
        [viewer]: moveVirtualDirHelper(prev[viewer] ?? [], dirId, targetParentId),
      }));
      if (backendConnectedRef.current) {
        void apiUpdateVirtualDirectory(dirId, { parentId: targetParentId }).catch(() => {});
      }
    },
    [viewer],
  );

  const updateVirtualDirectoryStyle = useCallback(
    (dirId: string, patch: { icon?: VirtualDirIconKey; color?: string | null }) => {
      setUserVirtualDirsByViewer((prev) => ({
        ...prev,
        [viewer]: updateVirtualDirStyleHelper(prev[viewer] ?? [], dirId, patch),
      }));
      if (backendConnectedRef.current) {
        void apiUpdateVirtualDirectory(dirId, patch).catch(() => {});
      }
    },
    [viewer],
  );

  const toggleThreadStatus = useCallback(
    (threadId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;
      const nextStatus = thread.status === 'open' ? 'closed' : 'open';

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const ev = makeEventItem(
            viewer,
            `${nextStatus === 'closed' ? '关闭' : '重新开启'}了话题 #${t.iid}`,
          );
          return {
            ...t,
            status: nextStatus,
            updatedAt: nowTime(),
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiUpdateThread(threadId, { status: nextStatus })
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const setThreadSummaryAgent = useCallback(
    (threadId: string, agentAddress: string | null) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const ev = makeEventItem(
            viewer,
            agentAddress
              ? `将话题摘要智能体设为 ${formatMentionHandle(agentAddress)}`
              : '停用了自动话题摘要智能体',
          );
          return {
            ...t,
            summaryAgent: agentAddress,
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiSetThreadSummaryAgent(threadId, agentAddress)
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const refreshThreadSummary = useCallback(
    (threadId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const nextSummary = buildThreadSummaryMarkdown(t);
          const actor = t.summaryAgent ?? viewer;
          const ev = makeEventItem(actor, '更新了话题摘要与上下文');
          return {
            ...t,
            summary: nextSummary,
            summaryUpdatedAt: nowTime(),
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiRefreshThreadSummary(threadId)
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const updateThreadSummaryManual = useCallback(
    (threadId: string, summary: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;
      const trimmed = summary.trim();
      setThreads((prev) =>
        prev.map((t) =>
          t.id === threadId
            ? {
                ...t,
                summary: trimmed,
                summaryUpdatedAt: trimmed ? nowTime() : null,
              }
            : t,
        ),
      );
      if (backendConnectedRef.current) {
        void apiUpdateThreadSummary(threadId, trimmed)
          .then((srv) => {
            if (srv?.id) {
              setThreads((prev) => prev.map((t) => (t.id === threadId ? srv : t)));
            }
          })
          .catch(() => {});
      }
    },
    [getThreadAccess, threads],
  );

  const setViewerThreadSubscribed = useCallback(
    (threadId: string, subscribed: boolean) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canRead) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const exists = t.participants.some((p) => p.address === viewer);
          const nextParticipants = exists
            ? t.participants.map((p) => (p.address === viewer ? { ...p, subscribed } : p))
            : [...t.participants, { address: viewer, subscribed }];
          const ev = makeEventItem(
            viewer,
            subscribed ? '订阅了该话题' : '取消订阅该话题',
          );
          return {
            ...t,
            participants: nextParticipants,
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        const req = subscribed
          ? apiUpsertThreadParticipant(threadId, viewer, { subscribed: true })
          : apiRemoveThreadParticipant(threadId, viewer);
        void req.catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const setAgentTriggerPolicy = useCallback(
    (threadId: string, address: string, policy: AgentTriggerPolicy | 'unsub') => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const exists = t.participants.some((p) => p.address === address);
          const nextParticipants = exists
            ? t.participants.map((p) => {
                if (p.address !== address) return p;
                if (policy === 'unsub') {
                  return { ...p, subscribed: false };
                }
                return { ...p, subscribed: true, triggerPolicy: policy };
              })
            : policy === 'unsub'
              ? t.participants
              : [...t.participants, { address, subscribed: true, triggerPolicy: policy }];

          const ev = makeEventItem(
            viewer,
            policy === 'unsub'
              ? `取消了 ${formatMentionHandle(address)} 的订阅`
              : `将 ${formatMentionHandle(address)} 的触发策略更改为 ${policy}`,
          );
          return {
            ...t,
            participants: nextParticipants,
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        const req =
          policy === 'unsub'
            ? apiRemoveThreadParticipant(threadId, address)
            : apiUpsertThreadParticipant(threadId, address, {
                subscribed: true,
                triggerPolicy: policy,
              });
        void req.catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const unsubscribeParticipant = useCallback(
    (threadId: string, address: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread) return;
      const access = getThreadAccess(thread);
      if (address === viewer ? !access.canRead : !access.canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const nextParticipants = t.participants.map((p) =>
            p.address === address ? { ...p, subscribed: false } : p,
          );
          const ev = makeEventItem(viewer, `取消了 ${formatMentionHandle(address)} 的订阅`);
          return {
            ...t,
            participants: nextParticipants,
            items: [...t.items, ev],
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiRemoveThreadParticipant(threadId, address).catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  // Timeline, composer & runs
  const setComposerDraft = useCallback((threadId: string, draft: string) => {
    setComposerDraftByThread((prev) => ({ ...prev, [threadId]: prettifyComposerText(draft) }));
  }, []);

  const insertTextIntoComposer = useCallback((threadId: string, snippet: string) => {
    setComposerDraftByThread((prev) => {
      const cur = prev[threadId] ?? '';
      if (!snippet) return prev;
      const cleanSnippet = prettifyComposerText(snippet);
      const sep = cur.length === 0 || /[\s\n]$/.test(cur) ? '' : ' ';
      return { ...prev, [threadId]: prettifyComposerText(`${cur}${sep}${cleanSnippet}`) };
    });
  }, []);

  const addComposerAttachment = useCallback((threadId: string, attachment: Attachment) => {
    setComposerAttachmentsByThread((prev) => {
      const existing = prev[threadId] ?? [];
      if (existing.some((a) => a.uri === attachment.uri)) return prev;
      return { ...prev, [threadId]: [...existing, attachment] };
    });
  }, []);

  const removeComposerAttachment = useCallback((threadId: string, uri: string) => {
    setComposerAttachmentsByThread((prev) => {
      const existing = prev[threadId] ?? [];
      return { ...prev, [threadId]: existing.filter((a) => a.uri !== uri) };
    });
  }, []);

  const setReplyTarget = useCallback((threadId: string, target: ReplyTarget | null) => {
    setReplyTargetByThread((prev) => ({ ...prev, [threadId]: target }));
  }, []);

  const toggleSkipWakeTarget = useCallback((threadId: string, address: string) => {
    setSkippedWakeByThread((prev) => {
      const threadSkips = prev[threadId] ?? {};
      return {
        ...prev,
        [threadId]: {
          ...threadSkips,
          [address]: !threadSkips[address],
        },
      };
    });
  }, []);

  const restoreAllWakeTargets = useCallback((threadId: string) => {
    setSkippedWakeByThread((prev) => ({
      ...prev,
      [threadId]: {},
    }));
  }, []);

  const submitPost = useCallback(
    (threadId: string): boolean => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread) return false;
      const access = getThreadAccess(thread);
      if (!access.canTalk) return false;

      const rawDraft = (composerDraftByThread[threadId] ?? '').trim();
      const attachments = composerAttachmentsByThread[threadId] ?? [];
      if (!rawDraft && attachments.length === 0) return false;

      const skippedMap = skippedWakeByThread[threadId];
      const replyTarget = replyTargetByThread[threadId] ?? null;
      const plan = computeWakePlan(thread, rawDraft, viewer, identities, skippedMap, {
        isReply: Boolean(replyTarget),
      });
      const mentions = extractMentions(rawDraft, identities);
      const nextSeq = getMaxSeq(thread.items) + 1;
      const createdAt = nowTime();

      const activeHumans = plan.humans.filter((h) => !h.skipped);
      const activeAgents = plan.agents.filter((a) => !a.skipped);
      const skippedAll = [...plan.agents, ...plan.humans]
        .filter((e) => e.skipped)
        .map((e) => e.address);

      const unreadFor: string[] = [];
      const unhandledMentionFor: string[] = [];
      const extraEvents: ThreadEventItem[] = [];

      const nextParticipants = [...thread.participants];
      const ensureHumanSub = (addr: string) => {
        const idx = nextParticipants.findIndex((p) => p.address === addr);
        if (idx === -1) {
          nextParticipants.push({ address: addr, subscribed: true });
          return true;
        }
        const existing = nextParticipants[idx];
        if (existing && !existing.subscribed) {
          nextParticipants[idx] = { ...existing, subscribed: true };
          return true;
        }
        return false;
      };

      if (ensureHumanSub(viewer)) {
        extraEvents.push(makeEventItem(viewer, '加入并订阅了该话题'));
      }

      for (const h of activeHumans) {
        if (access.project && !canViewProjectHelper(access.project, h.address, false)) {
          if (h.reason === 'mention') {
            extraEvents.push(
              makeEventItem('system', `无法通知 ${formatMentionHandle(h.address)}（非项目成员）`),
            );
          }
          continue;
        }
        unreadFor.push(h.address);
        if (h.reason === 'mention') {
          unhandledMentionFor.push(h.address);
          if (ensureHumanSub(h.address)) {
            extraEvents.push(makeEventItem(viewer, `提及并订阅了 ${formatMentionHandle(h.address)}`));
          }
        }
      }

      for (const a of activeAgents) {
        if (a.reason === 'mention') {
          const idx = nextParticipants.findIndex((p) => p.address === a.address);
          if (idx === -1) {
            nextParticipants.push({
              address: a.address,
              subscribed: true,
              triggerPolicy: 'mention',
            });
            extraEvents.push(
              makeEventItem(viewer, `自动订阅了 ${formatMentionHandle(a.address)}（策略：mention）`),
            );
          } else {
            const existing = nextParticipants[idx];
            if (existing && !existing.subscribed) {
              nextParticipants[idx] = {
                ...existing,
                subscribed: true,
                triggerPolicy: existing.triggerPolicy ?? 'mention',
              };
            }
          }
        }
      }

      if (skippedAll.length > 0) {
        extraEvents.push(
          makeEventItem(
            viewer,
            `在 #${nextSeq} 中跳过了唤醒：${skippedAll.map((a) => formatMentionHandle(a)).join('、')}`,
          ),
        );
      }

      const newPost: ThreadPostItem = {
        type: 'post',
        seq: nextSeq,
        id: `msg-${shortHex(6)}`,
        author: viewer,
        createdAt,
        inReplyTo: replyTarget ? replyTarget.seq : null,
        body: rawDraft,
        mentions,
        attachments,
        triggeredRuns: [],
        unreadFor,
        unhandledMentionFor,
      };

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          const cleaned = markPostsReadForViewer(t.items, viewer).map((item) => {
            if (item.type === 'post' && item.unhandledMentionFor?.includes(viewer)) {
              return {
                ...item,
                unhandledMentionFor: item.unhandledMentionFor.filter((a) => a !== viewer),
              };
            }
            return item;
          });
          return {
            ...t,
            updatedAt: createdAt,
            participants: nextParticipants,
            items: [...cleaned, newPost, ...extraEvents],
          };
        }),
      );

      if (attachments.length > 0) {
        setFilesByThread((prev) => {
          const existingFiles = prev[threadId] ?? [];
          const added: WorkspaceFile[] = [];
          for (const att of attachments) {
            if (!att.isText) continue;
            const path = att.path.replace(/^\/+/, '');
            if (path && !existingFiles.some((f) => f.path === path)) {
              const placeholder = `// 来自 #${nextSeq} (${formatMentionHandle(viewer)}) 的已物化附件\n// URI: ${att.uri}\n`;
              added.push({
                path,
                content: placeholder,
                savedContent: placeholder,
                updatedAt: createdAt,
              });
            }
          }
          if (added.length === 0) return prev;
          return { ...prev, [threadId]: [...existingFiles, ...added] };
        });
      }

      setComposerDraftByThread((prev) => ({ ...prev, [threadId]: '' }));
      setComposerAttachmentsByThread((prev) => ({ ...prev, [threadId]: [] }));
      setReplyTargetByThread((prev) => ({ ...prev, [threadId]: null }));
      setSkippedWakeByThread((prev) => ({ ...prev, [threadId]: {} }));
      if (threadId === activeThreadId) {
        scrollNonceRef.current += 1;
        setScrollTargetSeq({ seq: nextSeq, nonce: scrollNonceRef.current });
      }

      if (backendConnectedRef.current) {
        void apiCreatePost(
          threadId,
          buildCreatePostWirePayloadHelper(
            {
              body: rawDraft,
              inReplyTo: replyTarget ? replyTarget.seq : null,
              attachments,
              skippedTargets: skippedAll,
            },
            identities,
          ),
        )
          .then((res) => {
            if (res?.thread?.id) {
              const serverThread = res.thread;
              setThreads((prev) =>
                prev.map((t) =>
                  t.id === threadId
                    ? mergeThreadPreservingLiveRuns(t, serverThread)
                    : t,
                ),
              );
            }
            if (res?.holds && res.holds.length > 0) {
              setMailHolds((prev) => {
                const seenIds = new Set(prev.map((h) => h.id));
                const added = res.holds!.filter((h) => !seenIds.has(h.id));
                return added.length > 0 ? [...prev, ...added] : prev;
              });
            }
          })
          .catch(() => {});
      } else {
        const policy = mailGatePolicyRef.current;
        const gatedHolds: MailGateHold[] = [];
        for (const agent of activeAgents) {
          const info = identities.find((id) => id.address === agent.address);
          const isInboundHeld = Boolean(policy.inboundHoldTargets[agent.address]);
          const workerRes = info?.workerAddress
            ? workerResources.find((w) => w.address === info.workerAddress)
            : undefined;
          const explicitOwners = info?.creator
            ? [info.creator]
            : workerRes?.owners ?? [];
          const hasOwner = explicitOwners.length > 0;
          const isOwnerSelf = explicitOwners.some((o) => sameIdentity(o, viewer));
          const hasActiveShare = resourceShares.some(
            (s) =>
              (sameIdentity(s.resourceAddress, agent.address) ||
                (workerRes && sameIdentity(s.resourceAddress, workerRes.address))) &&
              sameIdentity(s.granteeAddress, viewer) &&
              isShareCurrentlyActive(s),
          );
          const needsOwnerGate = hasOwner && !isOwnerSelf && !hasActiveShare;

          if (isInboundHeld || needsOwnerGate) {
            gatedHolds.push({
              id: `hold-${shortHex(6)}`,
              threadId,
              triggeredBySeq: nextSeq,
              direction: 'inbound',
              messageId: `env-web-${shortHex(6)}`,
              sender: viewer,
              senderHarness: 'studio-web',
              senderSite: identities.find((id) => id.address === viewer)?.site ?? 'laptop',
              recipient: agent.address,
              recipientHarness: info?.harness ?? 'misaka',
              recipientSite: info?.site ?? 'laptop',
              scope: needsOwnerGate
                ? 'resource-owner'
                : (info?.site ?? 'laptop') !==
                    (identities.find((id) => id.address === viewer)?.site ?? 'laptop')
                  ? 'cross-site'
                  : 'local',
              payloadPreview: rawDraft.slice(0, 180),
              attachmentPaths: attachments.map((a) => a.path),
              revision: 1,
              contentHash: `sha256:${shortHex(12)}`,
              recipientsHash: `sha256:${shortHex(8)}`,
              attachmentsHash: `sha256:${shortHex(8)}`,
              reason: needsOwnerGate
                ? `访问 ${formatMentionHandle(agent.address)} 需要资源所有者审批`
                : `目标智能体 ${formatMentionHandle(agent.address)} 已启用入站人工门禁 (hold_inbound)`,
              status: 'pending',
              createdAt,
              approvers: needsOwnerGate ? explicitOwners : undefined,
            });
          } else {
            scheduleSimulatedRun(threadId, agent.address, nextSeq);
          }
        }
        if (gatedHolds.length > 0) {
          setMailHolds((prev) => [...prev, ...gatedHolds]);
        }
      }

      return true;
    },
    [
      activeThreadId,
      composerAttachmentsByThread,
      composerDraftByThread,
      getThreadAccess,
      identities,
      replyTargetByThread,
      scheduleSimulatedRun,
      skippedWakeByThread,
      threads,
      viewer,
    ],
  );

  const steerAgentRun = useCallback(
    (threadId: string, runId: string, instruction: string) => {
      const trimmed = instruction.trim();
      if (!trimmed) return;
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          return {
            ...t,
            items: t.items.map((item) => {
              if (item.type !== 'run' || item.runId !== runId || item.status !== 'running') {
                return item;
              }
              return {
                ...item,
                streamPreview: `由 ${formatMentionHandle(viewer)} 实时引导：${trimmed}`,
                events: [
                  ...item.events,
                  {
                    time: nowTime(),
                    kind: 'mail',
                    label: 'steer_directive',
                    detail: `${formatMentionHandle(viewer)}：${trimmed}`,
                  },
                ],
              };
            }),
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiSteerStudioRun(threadId, runId, trimmed).catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const cancelAgentRun = useCallback(
    (threadId: string, runId: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          let cancelledAgent: string | null = null;
          const nextItems = t.items.map((item) => {
            if (item.type !== 'run' || item.runId !== runId || item.status !== 'running') {
              return item;
            }
            cancelledAgent = item.agent;
            return {
              ...item,
              status: 'cancelled' as const,
              deliveryStage: undefined,
              duration: '已取消',
              streamPreview: undefined,
            };
          });
          if (!cancelledAgent) return t;
          return {
            ...t,
            items: [
              ...nextItems,
              makeEventItem(viewer, `取消了运行 ${runId} (${formatMentionHandle(cancelledAgent)})`),
            ],
          };
        }),
      );
      if (backendConnectedRef.current) {
        void apiCancelStudioRun(threadId, runId).catch(() => {});
      }
    },
    [getThreadAccess, threads, viewer],
  );

  const reconcileAgentRun = useCallback(
    (
      threadId: string,
      runId: string,
      outcome: 'completed' | 'failed' | 'cancelled' | 'uncertain',
      summary?: string,
    ) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      if (backendConnectedRef.current) {
        void apiReconcileStudioRun(threadId, runId, outcome, summary)
          .then(() => refreshBootstrapFromBackend())
          .catch(() => {});
        return;
      }

      const targetStatus: ThreadRunItem['status'] =
        outcome === 'completed'
          ? 'completed'
          : outcome === 'failed'
            ? 'failed'
            : outcome === 'cancelled'
              ? 'cancelled'
              : 'uncertain';
      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== threadId) return t;
          return {
            ...t,
            items: t.items.map((item) => {
              if (item.type !== 'run' || item.runId !== runId) return item;
              return {
                ...item,
                status: targetStatus,
                deliveryStage: undefined,
                summary: summary ?? item.summary,
              };
            }),
          };
        }),
      );
    },
    [getThreadAccess, refreshBootstrapFromBackend, threads],
  );

  const hydrateRunFrames = useCallback(
    (threadId: string, runId: string) => {
      if (!backendConnectedRef.current) return;
      const thread = threads.find((t) => t.id === threadId);
      const run = thread?.items.find(
        (item): item is ThreadRunItem => item.type === 'run' && item.runId === runId,
      );
      if (!run?.turnId) return;
      const turnId = run.turnId;
      const attemptId = run.attemptId;
      const loadedMaxSeq =
        run.rawFrames && run.rawFrames.length > 0
          ? (run.rawFrames[run.rawFrames.length - 1]?.frameSeq ?? 0)
          : 0;
      const fetchKey = `${turnId}:${attemptId ?? ''}:${loadedMaxSeq}`;
      if (inFlightFrameFetchesRef.current.has(fetchKey)) return;
      inFlightFrameFetchesRef.current.add(fetchKey);

      void apiGetTurnFrames(turnId, { attemptId, afterSeq: loadedMaxSeq })
        .then((res) => {
          if (!res || !Array.isArray(res.frames) || res.frames.length === 0) return;
          const incoming: ThreadRunFrame[] = res.frames.map((f) => ({
            frameSeq: f.frame_seq,
            rawJson: f.raw_json,
            ...(f.created_at ? { createdAt: f.created_at } : {}),
          }));
          setThreads((prev) =>
            prev.map((t) => {
              if (t.id !== threadId) return t;
              return {
                ...t,
                items: t.items.map((item) => {
                  if (item.type !== 'run' || item.runId !== runId) return item;
                  const resetExisting = Boolean(
                    res.attempt_id && item.attemptId && res.attempt_id !== item.attemptId,
                  );
                  const merged = mergeRunFrames(item.rawFrames, incoming, resetExisting);
                  const promotedStage =
                    item.status === 'running' &&
                    (item.deliveryStage === 'queued' ||
                      item.deliveryStage === 'claimed' ||
                      !item.deliveryStage)
                      ? ('running' as const)
                      : item.deliveryStage;
                  return {
                    ...item,
                    attemptId: res.attempt_id ?? item.attemptId,
                    deliveryStage: promotedStage,
                    lastFrameSeq: Math.max(merged.lastFrameSeq, res.last_frame_seq ?? 0),
                    rawFrames: merged.rawFrames,
                  };
                }),
              };
            }),
          );
        })
        .catch(() => {})
        .finally(() => {
          inFlightFrameFetchesRef.current.delete(fetchKey);
        });
    },
    [threads],
  );

  const toggleConversationGroupCollapsed = useCallback(
    (threadId: string, groupKey: string, defaultCollapsed: boolean) => {
      setCollapsedGroupsByThread((prev) => {
        const threadMap = prev[threadId] ?? {};
        const current = threadMap[groupKey] ?? defaultCollapsed;
        return {
          ...prev,
          [threadId]: {
            ...threadMap,
            [groupKey]: !current,
          },
        };
      });
    },
    [],
  );

  const setAllPreviousGroupsCollapsed = useCallback(
    (threadId: string, allKeys: string[], lastKey: string | null, collapsed: boolean) => {
      setCollapsedGroupsByThread((prev) => {
        const nextMap: Record<string, boolean> = { ...(prev[threadId] ?? {}) };
        for (const key of allKeys) {
          nextMap[key] = collapsed ? key !== lastKey : false;
        }
        return {
          ...prev,
          [threadId]: nextMap,
        };
      });
    },
    [],
  );

  const toggleRedditCommentCollapsed = useCallback(
    (threadId: string, postSeq: number, defaultCollapsed: boolean) => {
      setCollapsedNodesByThread((prev) => {
        const curMap = prev[threadId] ?? {};
        const curVal = curMap[postSeq] ?? defaultCollapsed;
        return {
          ...prev,
          [threadId]: {
            ...curMap,
            [postSeq]: !curVal,
          },
        };
      });
    },
    [],
  );

  const setAllRedditBranchesCollapsed = useCallback(
    (threadId: string, collapsedBySeq: Record<number, boolean>) => {
      setCollapsedNodesByThread((prev) => ({
        ...prev,
        [threadId]: { ...(prev[threadId] ?? {}), ...collapsedBySeq },
      }));
    },
    [],
  );

  const canDecideMailHold = useCallback(
    (hold: MailGateHold, viewerAddr = viewer): boolean => {
      if (hold.status !== 'pending') return false;
      if (isSiteAdmin) return true;
      if (hold.approvers && hold.approvers.length > 0) {
        return hold.approvers.some((approver) => sameIdentity(approver, viewerAddr));
      }
      const thread = threads.find((t) => t.id === hold.threadId);
      if (!thread) return false;
      return getThreadAccess(thread, viewerAddr).canTalk;
    },
    [getThreadAccess, isSiteAdmin, threads, viewer],
  );

  const decideMailGateHold = useCallback(
    async (
      holdId: string,
      action: 'release' | 'reject',
      grantPolicy?: ResourceSharePolicy,
      options?: MailGateDecisionOptions,
    ): Promise<MailGateDecisionResult> => {
      const hold = mailHolds.find((h) => h.id === holdId);
      if (!hold || !canDecideMailHold(hold, viewer)) {
        return { ok: false, error: 'Unauthorized or hold not found' };
      }
      const thread = threads.find((t) => t.id === hold.threadId);
      if (!thread) {
        return { ok: false, error: 'Thread not found' };
      }

      if (backendConnectedRef.current) {
        try {
          const res = await apiDecideStudioHold(holdId, {
            action,
            revision: hold.revision,
            content_hash: hold.contentHash,
            recipients_hash: hold.recipientsHash,
            attachments_hash: hold.attachmentsHash,
            grant_policy: grantPolicy ?? null,
            confirm_ancestor_approval: options?.confirmAncestorApproval ?? false,
            confirmed_ancestor_holds: options?.confirmedAncestorHolds ?? [],
            confirm_rejected_ancestors: options?.confirmRejectedAncestors ?? false,
          });
          if (res?.hold?.id) {
            setMailHolds((prev) => prev.map((h) => (h.id === holdId ? res.hold! : h)));
          }
          if (res?.thread?.id) {
            setThreads((prev) =>
              prev.map((t) => (t.id === res.thread!.id ? res.thread! : t)),
            );
          }
          void refreshBootstrapFromBackend();
          return { ok: true };
        } catch (err) {
          if (
            err instanceof ApiError &&
            err.status === 409 &&
            isAncestorHoldWarningDetails(err.details)
          ) {
            return { ok: false, conflict: err.details };
          }
          const message = err instanceof Error ? err.message : 'Hold decision failed';
          return { ok: false, error: message };
        }
      }

      const decidedAt = nowTime();
      const nextStatus = action === 'release' ? ('released' as const) : ('rejected' as const);

      setMailHolds((prev) =>
        prev.map((h) =>
          h.id === holdId ? { ...h, status: nextStatus, decidedBy: viewer, decidedAt } : h,
        ),
      );

      setThreads((prev) =>
        prev.map((t) => {
          if (t.id !== hold.threadId) return t;
          const hasRecip = t.participants.some((p) => p.address === hold.recipient);
          const nextParticipants = hasRecip
            ? t.participants.map((p) =>
                p.address === hold.recipient ? { ...p, subscribed: true } : p,
              )
            : [
                ...t.participants,
                { address: hold.recipient, subscribed: true, triggerPolicy: 'mention' as const },
              ];
          const ev = makeEventItem(
            viewer,
            action === 'release'
              ? `批准并放行发往 ${formatMentionHandle(hold.recipient)} 的请求`
              : `拒绝并拦截发往 ${formatMentionHandle(hold.recipient)} 的请求`,
            `${hold.messageId} · rev ${hold.revision} · ${hold.contentHash}`,
          );
          return {
            ...t,
            updatedAt: decidedAt,
            participants: nextParticipants,
            items: [...t.items, ev],
          };
        }),
      );

      const appliedPolicy =
        action === 'release' ? (grantPolicy ?? 'always_ask') : undefined;
      const newRecord: ApprovalHistoryItem = {
        id: `apr-${shortHex(6)}`,
        holdId: hold.id,
        threadId: hold.threadId,
        threadIid: thread.iid,
        threadTitle: thread.title,
        resourceAddress: hold.recipient,
        requesterAddress: hold.sender,
        approverAddress: viewer,
        decision: action === 'release' ? 'approved' : 'rejected',
        policyApplied: appliedPolicy,
        reason: hold.reason,
        createdAt: decidedAt,
      };
      setApprovalHistory((prev) => [newRecord, ...prev]);

      const effectivePolicy = appliedPolicy ?? 'always_ask';
      setResourceShares((prev) => {
        const idx = prev.findIndex(
          (s) =>
            sameIdentity(s.resourceAddress, hold.recipient) &&
            sameIdentity(s.granteeAddress, hold.sender),
        );
        if (idx === -1) {
          return [
            ...prev,
            {
              id: `share-${shortHex(6)}`,
              resourceAddress: hold.recipient,
              grantorAddress: viewer,
              granteeAddress: hold.sender,
              policy: effectivePolicy,
              expiresAt: computeExpiryIso(effectivePolicy),
              lastRequestedAt: hold.createdAt,
              requestCount: 1,
              active: effectivePolicy !== 'always_ask',
              createdAt: decidedAt,
              updatedAt: decidedAt,
            },
          ];
        }
        return prev.map((s, i) =>
          i === idx
            ? {
                ...s,
                policy: effectivePolicy,
                expiresAt: computeExpiryIso(effectivePolicy),
                active: effectivePolicy !== 'always_ask',
                requestCount: (s.requestCount ?? 0) + 1,
                lastRequestedAt: hold.createdAt,
                updatedAt: decidedAt,
              }
            : s,
        );
      });

      if (action === 'release') {
        scheduleSimulatedRun(hold.threadId, hold.recipient, hold.triggeredBySeq);
      }
      return { ok: true };
    },
    [
      canDecideMailHold,
      mailHolds,
      refreshBootstrapFromBackend,
      scheduleSimulatedRun,
      threads,
      viewer,
    ],
  );

  const setSenderPaused = useCallback(
    (agentAddress: string, paused: boolean, reason = '人工暂停外发') => {
      setMailGatePolicy((prev) => ({
        ...prev,
        pausedSenders: {
          ...prev.pausedSenders,
          [agentAddress]: { paused, reason },
        },
      }));
      if (backendConnectedRef.current) {
        const req = paused
          ? apiPauseGateSender(agentAddress, reason)
          : apiResumeGateSender(agentAddress);
        void req.catch(() => {});
      }
    },
    [],
  );

  const setTargetInboundHold = useCallback((agentAddress: string, holdInbound: boolean) => {
    setMailGatePolicy((prev) => ({
      ...prev,
      inboundHoldTargets: {
        ...prev.inboundHoldTargets,
        [agentAddress]: holdInbound,
      },
    }));
    if (backendConnectedRef.current) {
      void apiSetInboundGatePolicy(agentAddress, holdInbound).catch(() => {});
    }
  }, []);

  // Right-side Studio Monaco Editor & Working-Dir Browser
  const openThreadInfoPanel = useCallback(() => {
    setRightPanelOpen(true);
    setRightPanelMode('info');
  }, []);

  const openStudioEditorAlone = useCallback(
    (threadId: string) => {
      setRightPanelOpen(true);
      setRightPanelMode('editor');
      setFileBrowserOpenState(true);
      void loadThreadWorkspace(threadId);

      const threadFiles = filesByThread[threadId] ?? [];
      const existingTabs = openTabsByThread[threadId] ?? [];
      const existingActive = activeFileByThread[threadId] ?? null;

      if (existingTabs.length === 0 || !existingActive) {
        const preferred =
          threadFiles.find((f) => !f.path.startsWith('.misakas/')) ?? threadFiles[0];
        if (preferred) {
          setOpenTabsByThread((prev) => {
            const cur = prev[threadId] ?? [];
            if (cur.includes(preferred.path)) return prev;
            return { ...prev, [threadId]: [...cur, preferred.path] };
          });
          setActiveFileByThread((prev) => ({ ...prev, [threadId]: preferred.path }));
        }
      }
    },
    [activeFileByThread, filesByThread, loadThreadWorkspace, openTabsByThread],
  );

  const toggleRightPanelMode = useCallback(
    (mode: RightPanelMode, threadId?: string) => {
      if (rightPanelOpen && rightPanelMode === mode) {
        setRightPanelOpen(false);
        return;
      }
      if (mode === 'editor' && threadId) {
        openStudioEditorAlone(threadId);
        return;
      }
      setRightPanelOpen(true);
      setRightPanelMode(mode);
    },
    [openStudioEditorAlone, rightPanelMode, rightPanelOpen],
  );

  const openWorkspaceFile = useCallback(
    (
      threadId: string,
      filePath: string,
      options?: { preview?: boolean; compare?: boolean; line?: number },
    ) => {
      const parsed = parseFileLink(filePath);
      const cleanPath = parsed.path
        .replace(/^misaka-file:\/\//i, '')
        .replace(/^\/+/, '')
        .replace(/\/+$/, '');
      if (!cleanPath) return;

      const repoHead = gitByThread[threadId]?.headFiles;
      const inHead = Boolean(repoHead && Object.prototype.hasOwnProperty.call(repoHead, cleanPath));

      setFilesByThread((prev) => {
        const existing = prev[threadId] ?? [];
        if (existing.some((f) => f.path === cleanPath) || inHead) return prev;
        const seed = `// ${cleanPath}\n`;
        return {
          ...prev,
          [threadId]: [
            ...existing,
            { path: cleanPath, content: seed, savedContent: seed, updatedAt: nowTime() },
          ],
        };
      });

      const asPreview = options?.preview === true;

      setOpenTabsByThread((prev) => {
        const cur = prev[threadId] ?? [];
        if (cur.includes(cleanPath)) return prev;
        const currentPreview = previewTabByThread[threadId] ?? null;
        if (asPreview && currentPreview && cur.includes(currentPreview)) {
          return {
            ...prev,
            [threadId]: cur.map((p) => (p === currentPreview ? cleanPath : p)),
          };
        }
        return { ...prev, [threadId]: [...cur, cleanPath] };
      });

      setPreviewTabByThread((prev) => {
        const curPreview = prev[threadId] ?? null;
        if (asPreview) {
          return curPreview === cleanPath || !openTabsByThread[threadId]?.includes(cleanPath)
            ? { ...prev, [threadId]: cleanPath }
            : prev;
        }
        if (curPreview === cleanPath) {
          return { ...prev, [threadId]: null };
        }
        return prev;
      });

      if (options?.compare !== undefined) {
        setCompareFileByThread((prev) => ({
          ...prev,
          [threadId]: { ...(prev[threadId] ?? {}), [cleanPath]: options.compare === true },
        }));
      }

      setActiveFileByThread((prev) => ({ ...prev, [threadId]: cleanPath }));
      setRightPanelOpen(true);
      setRightPanelMode('editor');
      void loadThreadWorkspace(threadId);
    },
    [gitByThread, loadThreadWorkspace, openTabsByThread, previewTabByThread],
  );

  const openAttachmentInEditor = useCallback(
    (threadId: string, filePath: string) => {
      const parsed = parseFileLink(filePath);
      const cleanPath = parsed.path
        .replace(/^misaka-file:\/\//i, '')
        .replace(/^\/+/, '');
      if (!cleanPath) return;

      setFilesByThread((prev) => {
        const existing = prev[threadId] ?? [];
        if (existing.some((f) => f.path === cleanPath)) return prev;
        const placeholder = `// 已物化附件：${cleanPath}\n// 话题：${threadId}\n`;
        return {
          ...prev,
          [threadId]: [
            ...existing,
            {
              path: cleanPath,
              content: placeholder,
              savedContent: placeholder,
              updatedAt: nowTime(),
            },
          ],
        };
      });

      userNavigatedRef.current = true;
      setActiveThreadId(threadId);
      setCenterView('thread');
      setActiveProjectId(null);
      openWorkspaceFile(threadId, cleanPath, { preview: false });
      void loadThreadWorkspace(threadId, true);
    },
    [loadThreadWorkspace, openWorkspaceFile],
  );

  const toggleFileBrowser = useCallback(() => {
    setFileBrowserOpenState((prev) => !prev);
  }, []);

  const setFileBrowserOpen = useCallback((open: boolean) => {
    setFileBrowserOpenState(open);
  }, []);

  const pinEditorTab = useCallback((threadId: string, filePath: string) => {
    setPreviewTabByThread((prev) => {
      if (prev[threadId] !== filePath) return prev;
      return { ...prev, [threadId]: null };
    });
  }, []);

  const reorderEditorTabs = useCallback((threadId: string, key: string, toIndex: number) => {
    setOpenTabsByThread((prev) => {
      const cur = prev[threadId] ?? [];
      const fromIndex = cur.indexOf(key);
      if (fromIndex < 0) return prev;
      const next = cur.slice();
      next.splice(fromIndex, 1);
      const clamped = Math.max(0, Math.min(next.length, toIndex));
      next.splice(clamped, 0, key);
      return { ...prev, [threadId]: next };
    });
  }, []);

  const closeEditorTabs = useCallback((threadId: string, filePaths: string[]) => {
    if (filePaths.length === 0) return;
    const closingSet = new Set(filePaths);
    setOpenTabsByThread((prev) => {
      const cur = prev[threadId] ?? [];
      const nextTabs = cur.filter((p) => !closingSet.has(p));

      setActiveFileByThread((prevActive) => {
        const active = prevActive[threadId];
        if (!active || !closingSet.has(active)) return prevActive;
        const removedIdx = cur.indexOf(active);
        const fallback =
          nextTabs[Math.min(Math.max(0, removedIdx - 1), nextTabs.length - 1)] ??
          nextTabs[0] ??
          null;
        return { ...prevActive, [threadId]: fallback };
      });

      return { ...prev, [threadId]: nextTabs };
    });

    setPreviewTabByThread((prev) => {
      const cur = prev[threadId];
      if (!cur || !closingSet.has(cur)) return prev;
      return { ...prev, [threadId]: null };
    });
  }, []);

  const closeEditorTab = useCallback(
    (threadId: string, filePath: string) => {
      closeEditorTabs(threadId, [filePath]);
    },
    [closeEditorTabs],
  );

  const updateWorkspaceFileContent = useCallback(
    (threadId: string, filePath: string, content: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      setFilesByThread((prev) => {
        const existing = prev[threadId] ?? [];
        const has = existing.some((f) => f.path === filePath);
        if (!has) return prev;
        return {
          ...prev,
          [threadId]: existing.map((f) => (f.path === filePath ? { ...f, content } : f)),
        };
      });

      setPreviewTabByThread((prev) =>
        prev[threadId] === filePath ? { ...prev, [threadId]: null } : prev,
      );
    },
    [getThreadAccess, threads],
  );

  const saveWorkspaceFile = useCallback(
    (threadId: string, filePath: string) => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return;

      const target = (filesByThread[threadId] ?? []).find((f) => f.path === filePath);
      setFilesByThread((prev) => {
        const existing = prev[threadId] ?? [];
        return {
          ...prev,
          [threadId]: existing.map((f) =>
            f.path === filePath ? { ...f, savedContent: f.content, updatedAt: nowTime() } : f,
          ),
        };
      });
      if (backendConnectedRef.current && target) {
        void apiPutWorkspaceFile(threadId, filePath, target.content)
          .then(() => loadThreadWorkspace(threadId, true))
          .catch(() => {});
      }
    },
    [filesByThread, getThreadAccess, loadThreadWorkspace, threads],
  );

  const createWorkspaceFile = useCallback(
    (threadId: string, filePath: string, initialContent?: string): boolean => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return false;

      const cleanPath = filePath.trim().replace(/^\/+/, '').replace(/\/+$/, '');
      if (!cleanPath) return false;

      const existing = filesByThread[threadId] ?? [];
      const alreadyExists = existing.some((f) => f.path === cleanPath);

      if (!alreadyExists) {
        const content = initialContent ?? '';
        setFilesByThread((prev) => ({
          ...prev,
          [threadId]: [
            ...(prev[threadId] ?? []),
            { path: cleanPath, content, savedContent: content, updatedAt: nowTime() },
          ],
        }));
        if (backendConnectedRef.current) {
          void apiPutWorkspaceFile(threadId, cleanPath, content)
            .then(() => loadThreadWorkspace(threadId, true))
            .catch(() => {});
        }
      }

      openWorkspaceFile(threadId, cleanPath, { preview: false });
      return !alreadyExists;
    },
    [filesByThread, getThreadAccess, loadThreadWorkspace, openWorkspaceFile, threads],
  );

  const createWorkspaceFolder = useCallback(
    (threadId: string, folderPath: string): boolean => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return false;

      const clean = folderPath.trim().replace(/^\/+/, '').replace(/\/+$/, '');
      if (!clean) return false;

      setFoldersByThread((prev) => {
        const existing = prev[threadId] ?? [];
        if (existing.includes(clean)) return prev;
        return { ...prev, [threadId]: [...existing, clean] };
      });
      if (backendConnectedRef.current) {
        void apiCreateWorkspaceFolder(threadId, clean)
          .then(() => loadThreadWorkspace(threadId, true))
          .catch(() => {});
      }
      return true;
    },
    [getThreadAccess, loadThreadWorkspace, threads],
  );

  const renameWorkspaceEntry = useCallback(
    (threadId: string, fromPath: string, toPath: string): boolean => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return false;

      const cleanFrom = fromPath.trim().replace(/^\/+/, '').replace(/\/+$/, '');
      const cleanTo = toPath.trim().replace(/^\/+/, '').replace(/\/+$/, '');
      if (!cleanFrom || !cleanTo || cleanFrom === cleanTo) return false;

      const existingFiles = filesByThread[threadId] ?? [];
      const conflict = existingFiles.some(
        (f) =>
          f.path === cleanTo ||
          (f.path.startsWith(`${cleanTo}/`) && !f.path.startsWith(`${cleanFrom}/`)),
      );
      if (conflict) return false;

      const remap = (p: string): string => {
        if (p === cleanFrom) return cleanTo;
        if (p.startsWith(`${cleanFrom}/`)) return `${cleanTo}${p.slice(cleanFrom.length)}`;
        return p;
      };

      setFilesByThread((prev) => {
        const list = prev[threadId] ?? [];
        return {
          ...prev,
          [threadId]: list.map((f) => {
            const next = remap(f.path);
            return next === f.path ? f : { ...f, path: next, updatedAt: nowTime() };
          }),
        };
      });

      setFoldersByThread((prev) => {
        const list = prev[threadId] ?? [];
        if (list.length === 0) return prev;
        return { ...prev, [threadId]: list.map(remap) };
      });

      setGitByThread((prev) => {
        const repo = prev[threadId];
        if (!repo) return prev;
        const nextRenamed = { ...(repo.renamedFrom ?? {}) };
        for (const f of existingFiles) {
          const next = remap(f.path);
          if (next !== f.path) {
            const origHead =
              nextRenamed[f.path] ?? (repo.headFiles[f.path] !== undefined ? f.path : undefined);
            delete nextRenamed[f.path];
            if (origHead && origHead !== next) {
              nextRenamed[next] = origHead;
            }
          }
        }
        return {
          ...prev,
          [threadId]: { ...repo, renamedFrom: nextRenamed },
        };
      });

      setOpenTabsByThread((prev) => {
        const list = prev[threadId];
        if (!list) return prev;
        return { ...prev, [threadId]: list.map(remap) };
      });
      setActiveFileByThread((prev) => {
        const cur = prev[threadId];
        if (!cur) return prev;
        const next = remap(cur);
        return next === cur ? prev : { ...prev, [threadId]: next };
      });
      setPreviewTabByThread((prev) => {
        const cur = prev[threadId];
        if (!cur) return prev;
        const next = remap(cur);
        return next === cur ? prev : { ...prev, [threadId]: next };
      });

      if (backendConnectedRef.current) {
        void apiRenameWorkspaceEntry(threadId, cleanFrom, cleanTo)
          .then(() => loadThreadWorkspace(threadId, true))
          .catch(() => {});
      }

      return true;
    },
    [filesByThread, getThreadAccess, loadThreadWorkspace, threads],
  );

  const deleteWorkspaceEntries = useCallback(
    (threadId: string, paths: string[]): boolean => {
      const thread = threads.find((t) => t.id === threadId);
      if (!thread || !getThreadAccess(thread).canTalk) return false;
      const targets = paths.map((p) => p.trim().replace(/^\/+/, '').replace(/\/+$/, '')).filter(Boolean);
      if (targets.length === 0) return false;

      const matches = (candidate: string) =>
        targets.some((t) => candidate === t || candidate.startsWith(`${t}/`));

      const existing = filesByThread[threadId] ?? [];
      const removedPaths = existing.filter((f) => matches(f.path)).map((f) => f.path);

      setFilesByThread((prev) => ({
        ...prev,
        [threadId]: (prev[threadId] ?? []).filter((f) => !matches(f.path)),
      }));

      setFoldersByThread((prev) => ({
        ...prev,
        [threadId]: (prev[threadId] ?? []).filter((d) => !matches(d)),
      }));

      if (removedPaths.length > 0) {
        closeEditorTabs(threadId, removedPaths);
      }

      if (backendConnectedRef.current) {
        void apiDeleteWorkspaceEntries(threadId, targets)
          .then(() => loadThreadWorkspace(threadId, true))
          .catch(() => {});
      }

      return true;
    },
    [closeEditorTabs, filesByThread, getThreadAccess, loadThreadWorkspace, threads],
  );

  const setEditorWordWrap = useCallback((wrap: boolean) => {
    setEditorWordWrapState(wrap);
    if (backendConnectedRef.current) {
      void apiUpdatePreferences({ editorWordWrap: wrap }).catch(() => {});
    }
  }, []);

  const setCompareSideBySide = useCallback((sideBySide: boolean) => {
    setCompareSideBySideState(sideBySide);
    if (backendConnectedRef.current) {
      void apiUpdatePreferences({ compareSideBySide: sideBySide }).catch(() => {});
    }
  }, []);

  const setFileCompareMode = useCallback(
    (threadId: string, filePath: string, comparing: boolean) => {
      setCompareFileByThread((prev) => ({
        ...prev,
        [threadId]: { ...(prev[threadId] ?? {}), [filePath]: comparing },
      }));
    },
    [],
  );

  const setFileLanguageOverride = useCallback(
    (threadId: string, filePath: string, languageId: string | undefined) => {
      setLanguageOverridesByThread((prev) => {
        const cur = { ...(prev[threadId] ?? {}) };
        if (languageId === undefined) delete cur[filePath];
        else cur[filePath] = languageId;
        return { ...prev, [threadId]: cur };
      });
    },
    [],
  );

  const setFileMarkdownPreview = useCallback(
    (threadId: string, filePath: string, previewing: boolean) => {
      setMarkdownPreviewByThread((prev) => ({
        ...prev,
        [threadId]: { ...(prev[threadId] ?? {}), [filePath]: previewing },
      }));
    },
    [],
  );

  const requestRevealInFiles = useCallback(
    (threadId: string, filePath: string) => {
      const clean = filePath.trim().replace(/^\/+/, '');
      if (!clean) return;
      setFileBrowserOpenState(true);
      setRightPanelOpen(true);
      setRightPanelMode('editor');
      void loadThreadWorkspace(threadId);
      setRevealFileRequest((prev) => ({
        threadId,
        path: clean,
        nonce: (prev?.nonce ?? 0) + 1,
      }));
    },
    [loadThreadWorkspace],
  );

  const grantResourceShare = useCallback(
    (resourceAddress: string, granteeAddress: string) => {
      const sameSiteTargets = getSameSiteShareTargetsHelper(identities, viewer);
      if (!sameSiteTargets.some((t) => t.address === granteeAddress)) {
        return;
      }
      if (
        resourceShares.some(
          (s) => s.resourceAddress === resourceAddress && s.granteeAddress === granteeAddress,
        )
      ) {
        return;
      }

      const tempId = `share-${shortHex(6)}`;
      const createdAt = nowTime();
      const optimistic: ResourceShare = {
        id: tempId,
        resourceAddress,
        grantorAddress: viewer,
        granteeAddress,
        policy: 'permanent',
        active: true,
        createdAt,
        updatedAt: createdAt,
      };
      setResourceShares((prev) => [...prev, optimistic]);

      if (backendConnectedRef.current) {
        void apiCreateResourceShare({ resourceAddress, granteeAddress })
          .then((srvShare) => {
            if (!srvShare?.id) return;
            setResourceShares((prev) =>
              prev.map((s) => (s.id === tempId ? srvShare : s)),
            );
          })
          .catch(() => {});
      }
    },
    [identities, resourceShares, viewer],
  );

  const setResourceSharePolicy = useCallback(
    (resourceAddress: string, granteeAddress: string, policy: ResourceSharePolicy) => {
      const updatedAt = nowTime();
      const expiresAt = computeExpiryIso(policy);
      const active = policy !== 'always_ask';

      setResourceShares((prev) => {
        const idx = prev.findIndex(
          (s) =>
            sameIdentity(s.resourceAddress, resourceAddress) &&
            sameIdentity(s.grantorAddress, viewer) &&
            sameIdentity(s.granteeAddress, granteeAddress),
        );
        if (idx === -1) {
          return [
            ...prev,
            {
              id: `share-${shortHex(6)}`,
              resourceAddress,
              grantorAddress: viewer,
              granteeAddress,
              policy,
              expiresAt,
              active,
              createdAt: updatedAt,
              updatedAt,
            },
          ];
        }
        return prev.map((s, i) =>
          i === idx
            ? {
                ...s,
                policy,
                expiresAt,
                active,
                updatedAt,
              }
            : s,
        );
      });

      if (backendConnectedRef.current) {
        void apiSetResourceSharePolicy({
          resourceAddress,
          granteeAddress,
          policy,
        })
          .then((srvShare) => {
            if (!srvShare?.id) return;
            setResourceShares((prev) => {
              const idx = prev.findIndex(
                (s) =>
                  sameIdentity(s.resourceAddress, srvShare.resourceAddress) &&
                  sameIdentity(s.grantorAddress, srvShare.grantorAddress) &&
                  sameIdentity(s.granteeAddress, srvShare.granteeAddress),
              );
              if (idx === -1) return [...prev, srvShare];
              return prev.map((s, i) => (i === idx ? srvShare : s));
            });
          })
          .catch(() => {});
      }
    },
    [viewer],
  );

  const revokeResourceShare = useCallback((shareId: string) => {
    setResourceShares((prev) => prev.filter((s) => s.id !== shareId));
    if (backendConnectedRef.current) {
      void apiDeleteResourceShare(shareId).catch(() => {});
    }
  }, []);

  const requestPeerPairing = useCallback(
    (peerEndpoint: string, peerSiteId?: string) => {
      const cleanEndpoint = peerEndpoint.trim();
      if (!cleanEndpoint) return;
      const cleanSiteId = peerSiteId?.trim() || undefined;

      const tempId = `pair-${shortHex(6)}`;
      const optimistic: PeerPairingRequest = {
        id: tempId,
        peerSiteId: cleanSiteId ?? cleanEndpoint,
        peerSiteUuid: '',
        peerPublicKeyB64: '',
        peerEndpoint: cleanEndpoint,
        peerDescription: '',
        direction: 'outbound',
        status: 'pending',
        createdAt: nowTime(),
      };
      setPeerRequests((prev) => [optimistic, ...prev]);

      if (backendConnectedRef.current) {
        void apiRequestPeerPairing({
          peerEndpoint: cleanEndpoint,
          peerSiteId: cleanSiteId,
        })
          .then((srvReq) => {
            if (!srvReq?.id) return;
            setPeerRequests((prev) =>
              prev.map((r) => (r.id === tempId ? srvReq : r)),
            );
          })
          .catch(() => {});
      }
    },
    [],
  );

  const decidePeerRequest = useCallback(
    (requestId: string, action: 'approve' | 'reject') => {
      if (!isSiteAdmin) return;
      const target = peerRequests.find((r) => r.id === requestId);
      if (!target || target.status !== 'pending') return;

      const nextStatus = action === 'approve' ? ('approved' as const) : ('rejected' as const);
      const decidedAt = nowTime();
      setPeerRequests((prev) =>
        prev.map((r) =>
          r.id === requestId
            ? { ...r, status: nextStatus, decidedBy: viewer, decidedAt }
            : r,
        ),
      );

      if (backendConnectedRef.current) {
        void apiDecidePeerRequest(requestId, action)
          .then((srvReq) => {
            if (srvReq?.id) {
              setPeerRequests((prev) =>
                prev.map((r) => (r.id === requestId ? srvReq : r)),
              );
            }
            if (action === 'approve') {
              void refreshBootstrapFromBackend();
            }
          })
          .catch(() => {});
      }
    },
    [isSiteAdmin, peerRequests, refreshBootstrapFromBackend, viewer],
  );

  const completeOnboarding = useCallback(
    async (localName: string, displayName: string): Promise<string | null> => {
      try {
        await mapHumanUser({
          local_name: localName.trim(),
          display_name: displayName.trim() || localName.trim(),
        });
        setAuthState({ kind: 'ok' });
        setSessionEpoch((n) => n + 1);
        return null;
      } catch (err) {
        return err instanceof Error ? err.message : String(err);
      }
    },
    [],
  );

  const value = useMemo<StudioContextValue>(
    () => ({
      bootstrapSettled,
      backendConnected,
      peeringEnabled,
      authState,
      completeOnboarding,
      isSiteAdmin,
      resourceShares,
      approvalHistory,
      peerRequests,
      theme,
      viewer,
      sites,
      identities,
      workerResources,
      projects,
      threads,
      centerView,
      settingsSection,
      activeProjectId,
      activeThreadId,
      scrollTargetSeq,
      threadFocusSeq,
      sidebarSearch,
      sidebarFilter,
      timelineFilter,
      rightPanelOpen,
      rightPanelMode,
      fileBrowserOpen,
      selectedRunIdByThread,
      openTabsByThread,
      previewTabByThread,
      activeFileByThread,
      filesByThread,
      foldersByThread,
      gitByThread,
      compareFileByThread,
      languageOverridesByThread,
      markdownPreviewByThread,
      revealFileRequest,
      editorWordWrap,
      compareSideBySide,
      composerDraftByThread,
      composerAttachmentsByThread,
      replyTargetByThread,
      skippedWakeByThread,
      collapsedGroupsByThread,
      collapsedNodesByThread,
      compactedContextByThread,
      wikiByProject,
      activeWikiSlugByProject,
      wikiDraftMode,
      wikiDraftGroup,
      wikiDraftTitle,
      wikiDraftBody,
      userPinnedByViewer,
      userArchivedByViewer,
      archivedThreadsOpen,
      userVirtualDirsByViewer,
      userThreadDirByViewer,
      userThreadDraftsByViewer,
      mailHolds,
      mailGatePolicy,
      identityPopover,
      directoryOpen,
      newThreadModalOpen,
      newThreadDefaultProjectId,
      spawnAgentModalOpen,
      spawnAgentOriginThreadId,
      lastAgentRename,
      editingThreadDraftId,
      newProjectModalOpen,
      setTheme,
      setViewer,
      openDashboard,
      openGlobalWiki,
      openUserSettings,
      openProjectDashboard,
      openProjectWiki,
      openThread,
      setThreadFocusSeq,
      setSidebarSearch,
      setSidebarFilter,
      setTimelineFilter,
      setIdentityPopover,
      setDirectoryOpen,
      openNewThreadModal,
      closeNewThreadModal,
      openThreadDraft,
      saveThreadDraft,
      deleteThreadDraft,
      setNewProjectModalOpen,
      selectThreadRun,
      openRunInspector,
      markMentionHandled,
      markAllMentionsHandled,
      markThreadRead,
      markAllThreadsRead,
      createProject,
      addProjectMember,
      updateProjectMemberPermission,
      removeProjectMember,
      updateProjectDescription,
      selectProjectWikiPage,
      startNewWikiPage,
      startEditWikiPage,
      updateWikiDraft,
      cancelWikiPageEdit,
      saveProjectWikiPage,
      deleteProjectWikiPage,
      moveThreadToProject,
      toggleThreadPinned,
      toggleUserThreadPinned,
      toggleUserThreadArchived,
      setArchivedThreadsOpen,
      createVirtualDirectory,
      renameVirtualDirectory,
      deleteVirtualDirectory,
      toggleVirtualDirectoryCollapsed,
      moveThreadToVirtualDirectory,
      moveVirtualDirectory,
      updateVirtualDirectoryStyle,
      createThread,
      toggleThreadStatus,
      setThreadSummaryAgent,
      refreshThreadSummary,
      updateThreadSummaryManual,
      setViewerThreadSubscribed,
      setAgentTriggerPolicy,
      unsubscribeParticipant,
      spawnAgent,
      spawnAndOpenAgentProfile,
      updateAgent,
      archiveAgent,
      openSpawnAgentModal,
      closeSpawnAgentModal,
      setComposerDraft,
      insertTextIntoComposer,
      addComposerAttachment,
      removeComposerAttachment,
      setReplyTarget,
      toggleSkipWakeTarget,
      restoreAllWakeTargets,
      submitPost,
      steerAgentRun,
      cancelAgentRun,
      reconcileAgentRun,
      hydrateRunFrames,
      toggleConversationGroupCollapsed,
      setAllPreviousGroupsCollapsed,
      toggleRedditCommentCollapsed,
      setAllRedditBranchesCollapsed,
      canDecideMailHold,
      decideMailGateHold,
      setSenderPaused,
      setTargetInboundHold,
      openThreadInfoPanel,
      openStudioEditorAlone,
      toggleRightPanelMode,
      openAttachmentInEditor,
      toggleFileBrowser,
      setFileBrowserOpen,
      openWorkspaceFile,
      pinEditorTab,
      reorderEditorTabs,
      closeEditorTab,
      closeEditorTabs,
      updateWorkspaceFileContent,
      saveWorkspaceFile,
      createWorkspaceFile,
      createWorkspaceFolder,
      renameWorkspaceEntry,
      deleteWorkspaceEntries,
      setEditorWordWrap,
      setCompareSideBySide,
      setFileCompareMode,
      setFileLanguageOverride,
      setFileMarkdownPreview,
      requestRevealInFiles,
      grantResourceShare,
      setResourceSharePolicy,
      revokeResourceShare,
      requestPeerPairing,
      decidePeerRequest,
      getIdentity,
      getProject,
      getThreadAccess,
      canViewProject,
      canManageProject,
      canPinThread,
      isThreadUserPinned,
      isThreadUserArchived,
      getVisibleProjects,
      getVisibleThreads,
      getPendingMailHoldsForThread,
      getVisiblePendingMailHolds,
      getUnreadCountForThread,
      getUnhandledMentionsForViewer,
      getSubscribedUpdatesForViewer,
      getDashboardActionableCount,
      computeThreadWakePlan,
      getThreadWorkspaceSlug,
    }),
    [
      bootstrapSettled,
      backendConnected,
      peeringEnabled,
      authState,
      completeOnboarding,
      isSiteAdmin,
      resourceShares,
      approvalHistory,
      peerRequests,
      theme,
      viewer,
      sites,
      identities,
      workerResources,
      projects,
      threads,
      centerView,
      settingsSection,
      activeProjectId,
      activeThreadId,
      scrollTargetSeq,
      threadFocusSeq,
      sidebarSearch,
      sidebarFilter,
      timelineFilter,
      rightPanelOpen,
      rightPanelMode,
      fileBrowserOpen,
      selectedRunIdByThread,
      openTabsByThread,
      previewTabByThread,
      activeFileByThread,
      filesByThread,
      foldersByThread,
      gitByThread,
      compareFileByThread,
      languageOverridesByThread,
      markdownPreviewByThread,
      revealFileRequest,
      editorWordWrap,
      compareSideBySide,
      composerDraftByThread,
      composerAttachmentsByThread,
      replyTargetByThread,
      skippedWakeByThread,
      collapsedGroupsByThread,
      collapsedNodesByThread,
      compactedContextByThread,
      wikiByProject,
      activeWikiSlugByProject,
      wikiDraftMode,
      wikiDraftGroup,
      wikiDraftTitle,
      wikiDraftBody,
      userPinnedByViewer,
      userArchivedByViewer,
      archivedThreadsOpen,
      userVirtualDirsByViewer,
      userThreadDirByViewer,
      userThreadDraftsByViewer,
      mailHolds,
      mailGatePolicy,
      identityPopover,
      directoryOpen,
      newThreadModalOpen,
      newThreadDefaultProjectId,
      spawnAgentModalOpen,
      spawnAgentOriginThreadId,
      lastAgentRename,
      editingThreadDraftId,
      newProjectModalOpen,
      setTheme,
      setViewer,
      openDashboard,
      openGlobalWiki,
      openUserSettings,
      openProjectDashboard,
      openProjectWiki,
      openThread,
      setThreadFocusSeq,
      setSidebarSearch,
      setSidebarFilter,
      setTimelineFilter,
      setIdentityPopover,
      setDirectoryOpen,
      openNewThreadModal,
      closeNewThreadModal,
      openThreadDraft,
      saveThreadDraft,
      deleteThreadDraft,
      setNewProjectModalOpen,
      selectThreadRun,
      openRunInspector,
      markMentionHandled,
      markAllMentionsHandled,
      markThreadRead,
      markAllThreadsRead,
      createProject,
      addProjectMember,
      updateProjectMemberPermission,
      removeProjectMember,
      updateProjectDescription,
      selectProjectWikiPage,
      startNewWikiPage,
      startEditWikiPage,
      updateWikiDraft,
      cancelWikiPageEdit,
      saveProjectWikiPage,
      deleteProjectWikiPage,
      moveThreadToProject,
      toggleThreadPinned,
      toggleUserThreadPinned,
      toggleUserThreadArchived,
      setArchivedThreadsOpen,
      createVirtualDirectory,
      renameVirtualDirectory,
      deleteVirtualDirectory,
      toggleVirtualDirectoryCollapsed,
      moveThreadToVirtualDirectory,
      moveVirtualDirectory,
      updateVirtualDirectoryStyle,
      createThread,
      toggleThreadStatus,
      setThreadSummaryAgent,
      refreshThreadSummary,
      updateThreadSummaryManual,
      setViewerThreadSubscribed,
      setAgentTriggerPolicy,
      unsubscribeParticipant,
      spawnAgent,
      spawnAndOpenAgentProfile,
      updateAgent,
      archiveAgent,
      openSpawnAgentModal,
      closeSpawnAgentModal,
      setComposerDraft,
      insertTextIntoComposer,
      addComposerAttachment,
      removeComposerAttachment,
      setReplyTarget,
      toggleSkipWakeTarget,
      restoreAllWakeTargets,
      submitPost,
      steerAgentRun,
      cancelAgentRun,
      reconcileAgentRun,
      hydrateRunFrames,
      toggleConversationGroupCollapsed,
      setAllPreviousGroupsCollapsed,
      toggleRedditCommentCollapsed,
      setAllRedditBranchesCollapsed,
      canDecideMailHold,
      decideMailGateHold,
      setSenderPaused,
      setTargetInboundHold,
      openThreadInfoPanel,
      openStudioEditorAlone,
      toggleRightPanelMode,
      openAttachmentInEditor,
      toggleFileBrowser,
      setFileBrowserOpen,
      openWorkspaceFile,
      pinEditorTab,
      reorderEditorTabs,
      closeEditorTab,
      closeEditorTabs,
      updateWorkspaceFileContent,
      saveWorkspaceFile,
      createWorkspaceFile,
      createWorkspaceFolder,
      renameWorkspaceEntry,
      deleteWorkspaceEntries,
      setEditorWordWrap,
      setCompareSideBySide,
      setFileCompareMode,
      setFileLanguageOverride,
      setFileMarkdownPreview,
      requestRevealInFiles,
      grantResourceShare,
      setResourceSharePolicy,
      revokeResourceShare,
      requestPeerPairing,
      decidePeerRequest,
      getIdentity,
      getProject,
      getThreadAccess,
      canViewProject,
      canManageProject,
      canPinThread,
      isThreadUserPinned,
      isThreadUserArchived,
      getVisibleProjects,
      getVisibleThreads,
      getPendingMailHoldsForThread,
      getVisiblePendingMailHolds,
      getUnreadCountForThread,
      getUnhandledMentionsForViewer,
      getSubscribedUpdatesForViewer,
      getDashboardActionableCount,
      computeThreadWakePlan,
      getThreadWorkspaceSlug,
    ],
  );

  return <StudioContext.Provider value={value}>{children}</StudioContext.Provider>;
}
