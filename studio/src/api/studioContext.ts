import { createContext, useContext } from 'react';
import type {
  AncestorHoldWarningDetails,
  HoldHashBinding,
} from './httpClient';
import type {
  AgentTriggerPolicy,
  ApprovalHistoryItem,
  Attachment,
  CenterViewMode,
  DeploymentMode,
  Identity,
  IdentityPopoverState,
  MailGateHold,
  MailGatePolicy,
  NewThreadDraft,
  PeerPairingRequest,
  Project,
  ProjectPermission,
  ProjectWikiPage,
  ReplyTarget,
  ResourceShare,
  ResourceSharePolicy,
  RightPanelMode,
  SettingsSection,
  SidebarThreadFilter,
  SiteInfo,
  SpawnAgentInput,
  ThemeMode,
  Thread,
  ThreadAccessInfo,
  ThreadPostItem,
  TimelineFilter,
  UpdateAgentInput,
  VirtualDirIconKey,
  VirtualThreadDirectory,
  WakePlan,
  WorkerResource,
  WorkspaceFile,
  WorkspaceGitRepo,
} from '../types/models';

export interface MailGateDecisionOptions {
  confirmAncestorApproval?: boolean;
  confirmedAncestorHolds?: HoldHashBinding[];
  confirmRejectedAncestors?: boolean;
}

export type MailGateDecisionResult =
  | { ok: true }
  | { ok: false; conflict: AncestorHoldWarningDetails }
  | { ok: false; error: string };

export interface StudioApi {
  // Navigation & UI state actions
  setTheme(theme: ThemeMode): void;
  setViewer(address: string): void;
  openDashboard(): void;
  openGlobalWiki(): void;
  openUserSettings(section?: SettingsSection): void;
  openProjectDashboard(projectId: string): void;
  openProjectWiki(projectId: string, slug?: string): void;
  openThread(threadId: string, scrollToSeq?: number): void;
  setThreadFocusSeq(seq: number | null, options?: { replace?: boolean }): void;
  openSpawnAgentModal(originThreadId?: string | null): void;
  closeSpawnAgentModal(): void;
  completeSpawnAgentModal(identity: Identity): void;
  spawnAgent(input: SpawnAgentInput): Promise<{ identity?: Identity; error?: string }>;
  spawnAndOpenAgentProfile(
    anchorEl?: HTMLElement | null,
    options?: {
      originThreadId?: string | null;
      onSpawned?: (identity: Identity) => void;
    },
  ): Promise<{ identity?: Identity; error?: string }>;
  updateAgent(
    address: string,
    input: UpdateAgentInput,
  ): Promise<{ identity?: Identity; error?: string }>;
  archiveAgent(address: string): void;
  setSidebarSearch(query: string): void;
  setSidebarFilter(filter: SidebarThreadFilter): void;
  setTimelineFilter(filter: TimelineFilter): void;
  setIdentityPopover(popover: IdentityPopoverState): void;
  setDirectoryOpen(open: boolean): void;
  openNewThreadModal(defaultProjectId?: string | null): void;
  closeNewThreadModal(): void;
  openThreadDraft(draftId: string): void;
  saveThreadDraft(input: {
    id?: string | null;
    title: string;
    prompt: string;
    projectId: string | null;
    summaryAgent: string | null;
  }): string;
  deleteThreadDraft(draftId: string): void;
  setNewProjectModalOpen(open: boolean): void;
  selectThreadRun(threadId: string, runId: string | null): void;
  openRunInspector(runId: string, threadId?: string): void;

  // Dashboard & notification triage
  markMentionHandled(threadId: string, postSeq: number): void;
  markAllMentionsHandled(): void;
  markThreadRead(threadId: string): void;
  markAllThreadsRead(): void;

  // Projects & permissions
  createProject(input: {
    name: string;
    description: string;
    initialMembers?: { address: string; permission: ProjectPermission }[];
  }): string | null;
  addProjectMember(projectId: string, address: string, permission: ProjectPermission): void;
  updateProjectMemberPermission(
    projectId: string,
    address: string,
    permission: ProjectPermission,
  ): void;
  removeProjectMember(projectId: string, address: string): void;
  updateProjectDescription(projectId: string, description: string): void;
  selectProjectWikiPage(projectId: string, slug: string): void;
  startNewWikiPage(projectId: string, defaultGroup?: string): void;
  startEditWikiPage(projectId: string, slug?: string): void;
  updateWikiDraft(patch: Partial<{ group: string; title: string; body: string }>): void;
  cancelWikiPageEdit(): void;
  saveProjectWikiPage(
    projectId: string,
    input: { originalSlug?: string; group?: string; title: string; body: string },
  ): string | null;
  deleteProjectWikiPage(projectId: string, slug: string): void;
  moveThreadToProject(threadId: string, projectId: string | null): void;

  // Threads, pinning, virtual directories, Reddit collapse, & subscriptions
  toggleThreadPinned(threadId: string): void;
  toggleUserThreadPinned(threadId: string): void;
  toggleUserThreadArchived(threadId: string): void;
  setArchivedThreadsOpen(open: boolean): void;
  createVirtualDirectory(name: string, parentId?: string | null): string | null;
  renameVirtualDirectory(dirId: string, name: string): void;
  deleteVirtualDirectory(dirId: string): void;
  toggleVirtualDirectoryCollapsed(dirId: string): void;
  moveThreadToVirtualDirectory(threadId: string, targetDirId: string | null): void;
  moveVirtualDirectory(dirId: string, targetParentId: string | null): void;
  updateVirtualDirectoryStyle(
    dirId: string,
    patch: { icon?: VirtualDirIconKey; color?: string | null },
  ): void;
  createThread(input: {
    title: string;
    prompt: string;
    projectId: string | null;
    summaryAgent: string | null;
    spawnAgent?: SpawnAgentInput;
  }): string | null;
  toggleThreadStatus(threadId: string): void;
  setThreadSummaryAgent(threadId: string, agentAddress: string | null): void;
  refreshThreadSummary(threadId: string): void;
  updateThreadSummaryManual(threadId: string, summary: string): void;
  setViewerThreadSubscribed(threadId: string, subscribed: boolean): void;
  setAgentTriggerPolicy(threadId: string, address: string, policy: AgentTriggerPolicy | 'unsub'): void;
  unsubscribeParticipant(threadId: string, address: string): void;

  // Timeline, composer & runs
  setComposerDraft(threadId: string, draft: string): void;
  insertTextIntoComposer(threadId: string, snippet: string): void;
  addComposerAttachment(threadId: string, attachment: Attachment): void;
  removeComposerAttachment(threadId: string, uri: string): void;
  setReplyTarget(threadId: string, target: ReplyTarget | null): void;
  toggleSkipWakeTarget(threadId: string, address: string): void;
  restoreAllWakeTargets(threadId: string): void;
  submitPost(threadId: string): boolean;
  steerAgentRun(threadId: string, runId: string, instruction: string): void;
  cancelAgentRun(threadId: string, runId: string): void;
  reconcileAgentRun(
    threadId: string,
    runId: string,
    outcome: 'completed' | 'failed' | 'cancelled' | 'uncertain',
    summary?: string,
  ): void;
  hydrateRunFrames(threadId: string, runId: string): void;
  toggleConversationGroupCollapsed(threadId: string, groupKey: string, defaultCollapsed: boolean): void;
  setAllPreviousGroupsCollapsed(threadId: string, allKeys: string[], lastKey: string | null, collapsed: boolean): void;
  toggleRedditCommentCollapsed(threadId: string, postSeq: number, defaultCollapsed: boolean): void;
  setAllRedditBranchesCollapsed(threadId: string, collapsedBySeq: Record<number, boolean>): void;

  // Resource-owner Gate & Holds
  decideMailGateHold(
    holdId: string,
    action: 'release' | 'reject',
    grantPolicy?: ResourceSharePolicy,
    options?: MailGateDecisionOptions,
  ): Promise<MailGateDecisionResult>;
  canDecideMailHold(hold: MailGateHold, viewerAddr?: string): boolean;
  setSenderPaused(agentAddress: string, paused: boolean, reason?: string): void;
  setTargetInboundHold(agentAddress: string, holdInbound: boolean): void;

  // Right-side Studio Monaco Editor & Working-Dir Browser
  openThreadInfoPanel(): void;
  openStudioEditorAlone(threadId: string): void;
  toggleRightPanelMode(mode: RightPanelMode, threadId?: string): void;
  openAttachmentInEditor(threadId: string, filePath: string): void;
  toggleFileBrowser(): void;
  setFileBrowserOpen(open: boolean): void;
  openWorkspaceFile(
    threadId: string,
    filePath: string,
    options?: { preview?: boolean; compare?: boolean; line?: number },
  ): void;
  pinEditorTab(threadId: string, filePath: string): void;
  reorderEditorTabs(threadId: string, key: string, toIndex: number): void;
  closeEditorTab(threadId: string, filePath: string): void;
  closeEditorTabs(threadId: string, filePaths: string[]): void;
  updateWorkspaceFileContent(threadId: string, filePath: string, content: string): void;
  saveWorkspaceFile(threadId: string, filePath: string): void;
  createWorkspaceFile(threadId: string, filePath: string, initialContent?: string): boolean;
  createWorkspaceFolder(threadId: string, folderPath: string): boolean;
  renameWorkspaceEntry(threadId: string, fromPath: string, toPath: string): boolean;
  deleteWorkspaceEntries(threadId: string, paths: string[]): boolean;
  setEditorWordWrap(wrap: boolean): void;
  setCompareSideBySide(sideBySide: boolean): void;
  setFileCompareMode(threadId: string, filePath: string, comparing: boolean): void;
  setFileLanguageOverride(threadId: string, filePath: string, languageId: string | undefined): void;
  setFileMarkdownPreview(threadId: string, filePath: string, previewing: boolean): void;
  requestRevealInFiles(threadId: string, filePath: string): void;

  // Same-site Resource Shares & SPIFFE Peer Pairing
  grantResourceShare(resourceAddress: string, granteeAddress: string): void;
  setResourceSharePolicy(
    resourceAddress: string,
    granteeAddress: string,
    policy: ResourceSharePolicy,
  ): void;
  revokeResourceShare(shareId: string): void;
  requestPeerPairing(peerEndpoint: string, peerSiteId?: string): void;
  decidePeerRequest(requestId: string, action: 'approve' | 'reject'): void;
}

export interface StudioContextValue extends StudioApi {
  bootstrapSettled: boolean;
  backendConnected: boolean;
  deploymentMode: DeploymentMode;
  isSiteAdmin: boolean;
  resourceShares: ResourceShare[];
  approvalHistory: ApprovalHistoryItem[];
  workerResources: WorkerResource[];
  peerRequests: PeerPairingRequest[];
  theme: ThemeMode;
  viewer: string;
  sites: SiteInfo[];
  identities: Identity[];
  projects: Project[];
  threads: Thread[];
  centerView: CenterViewMode;
  settingsSection: SettingsSection;
  activeProjectId: string | null;
  activeThreadId: string;
  scrollTargetSeq: { seq: number; nonce: number } | null;
  threadFocusSeq: number | null;
  sidebarSearch: string;
  sidebarFilter: SidebarThreadFilter;
  timelineFilter: TimelineFilter;
  rightPanelOpen: boolean;
  rightPanelMode: RightPanelMode;
  fileBrowserOpen: boolean;
  selectedRunIdByThread: Record<string, string | null>;
  openTabsByThread: Record<string, string[]>;
  previewTabByThread: Record<string, string | null>;
  activeFileByThread: Record<string, string | null>;
  filesByThread: Record<string, WorkspaceFile[]>;
  foldersByThread: Record<string, string[]>;
  gitByThread: Record<string, WorkspaceGitRepo>;
  compareFileByThread: Record<string, Record<string, boolean>>;
  languageOverridesByThread: Record<string, Record<string, string | undefined>>;
  markdownPreviewByThread: Record<string, Record<string, boolean>>;
  revealFileRequest: { threadId: string; path: string; nonce: number } | null;
  editorWordWrap: boolean;
  compareSideBySide: boolean;
  composerDraftByThread: Record<string, string>;
  composerAttachmentsByThread: Record<string, Attachment[]>;
  replyTargetByThread: Record<string, ReplyTarget | null>;
  skippedWakeByThread: Record<string, Record<string, boolean>>;
  collapsedGroupsByThread: Record<string, Record<string, boolean>>;
  collapsedNodesByThread: Record<string, Record<number, boolean>>;
  compactedContextByThread: Record<string, Record<string, number>>;
  wikiByProject: Record<string, ProjectWikiPage[]>;
  activeWikiSlugByProject: Record<string, string>;
  wikiDraftMode: 'view' | 'edit' | 'new';
  wikiDraftGroup: string;
  wikiDraftTitle: string;
  wikiDraftBody: string;
  userPinnedByViewer: Record<string, string[]>;
  userArchivedByViewer: Record<string, string[]>;
  archivedThreadsOpen: boolean;
  userVirtualDirsByViewer: Record<string, VirtualThreadDirectory[]>;
  userThreadDirByViewer: Record<string, Record<string, string>>;
  userThreadDraftsByViewer: Record<string, NewThreadDraft[]>;
  mailHolds: MailGateHold[];
  mailGatePolicy: MailGatePolicy;
  identityPopover: IdentityPopoverState;
  directoryOpen: boolean;
  spawnAgentModalOpen: boolean;
  spawnAgentOriginThreadId: string | null;
  lastAgentRename: { fromAddress: string; toAddress: string; seq: number } | null;
  newThreadModalOpen: boolean;
  newThreadDefaultProjectId: string | null;
  editingThreadDraftId: string | null;
  newProjectModalOpen: boolean;

  // Derived selectors
  getIdentity(address: string): Identity | undefined;
  getProject(projectId: string | null): Project | null;
  getThreadAccess(thread: Thread, viewerAddr?: string): ThreadAccessInfo;
  canViewProject(project: Project, viewerAddr?: string): boolean;
  canManageProject(project: Project, viewerAddr?: string): boolean;
  canPinThread(thread: Thread, viewerAddr?: string): boolean;
  isThreadUserPinned(threadId: string, viewerAddr?: string): boolean;
  isThreadUserArchived(threadId: string, viewerAddr?: string): boolean;
  getVisibleProjects(): Project[];
  getVisibleThreads(): Thread[];
  getPendingMailHoldsForThread(threadId: string): MailGateHold[];
  getVisiblePendingMailHolds(viewerAddr?: string): { hold: MailGateHold; thread: Thread }[];
  getUnreadCountForThread(thread: Thread, viewerAddr?: string): number;
  getUnhandledMentionsForViewer(viewerAddr?: string): { thread: Thread; post: ThreadPostItem }[];
  getSubscribedUpdatesForViewer(viewerAddr?: string): { thread: Thread; unreadCount: number }[];
  getDashboardActionableCount(viewerAddr?: string): number;
  computeThreadWakePlan(thread: Thread, draftText: string): WakePlan;
  getThreadWorkspaceSlug(thread: Thread): string;
}

export const StudioContext = createContext<StudioContextValue | null>(null);

export function useStudio(): StudioContextValue {
  const ctx = useContext(StudioContext);
  if (!ctx) {
    throw new Error('useStudio must be used inside <StudioProvider>');
  }
  return ctx;
}
