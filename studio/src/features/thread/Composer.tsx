import { Plus, TriangleAlert } from 'lucide-react';
import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ChangeEvent,
  type KeyboardEvent,
} from 'react';
import { useStudio } from '../../api/studioContext';
import { Avatar } from '../../components/Avatar';
import { IdentityBadge } from '../../components/IdentityBadge';
import { useI18n, useSliceT } from '../../i18n/index';
import { THREAD_MESSAGES } from '../../i18n/threadMessages';
import {
  formatMentionHandle,
  formatVisibleAddress,
  formatVisibleName,
  prettifyComposerChange,
  prettifyPlainTextMentions,
} from '../../lib/identityPrettifier';
import { MarkdownBody } from '../../lib/markdownLite';
import {
  buildRedditCommentTree,
  maxRelativeDepthForWidth,
  relativeDepthInPage,
} from '../../lib/redditTree';
import type {
  Attachment,
  Thread,
  ThreadPostItem,
  WakeEntry,
  WorkspaceFile,
} from '../../types/models';

export interface ComposerProps {
  thread: Thread;
}

function detectAttachmentKind(filePath: string): Attachment['kind'] {
  const lower = filePath.toLowerCase();
  if (lower.endsWith('.diff') || lower.endsWith('.patch')) return 'diff';
  if (/\.(png|jpg|jpeg|gif|webp|svg)$/.test(lower)) return 'image';
  if (/\.(md|txt|log)$/.test(lower)) return 'text';
  return 'code';
}

function formatByteSize(text: string): string {
  const kb = Math.max(0.1, text.length / 1024);
  return `${kb.toFixed(1)} KB`;
}

export function Composer({ thread }: ComposerProps) {
  const {
    viewer,
    identities,
    filesByThread,
    composerDraftByThread,
    composerAttachmentsByThread,
    replyTargetByThread,
    skippedWakeByThread,
    threadFocusSeq,
    getThreadAccess,
    computeThreadWakePlan,
    setComposerDraft,
    addComposerAttachment,
    removeComposerAttachment,
    setReplyTarget,
    toggleSkipWakeTarget,
    restoreAllWakeTargets,
    submitPost,
    openProjectDashboard,
    openAttachmentInEditor,
    openThread,
    spawnAndOpenAgentProfile,
  } = useStudio();
  const { tc } = useI18n();
  const t = useSliceT(THREAD_MESSAGES);

  const access = getThreadAccess(thread);
  const composerTimelineRef = useRef<HTMLDivElement | null>(null);
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const attachMenuRef = useRef<HTMLDivElement | null>(null);

  const [editorMode, setEditorMode] = useState<'write' | 'preview'>('write');
  const [mentionQuery, setMentionQuery] = useState<string | null>(null);
  const [attachOpen, setAttachOpen] = useState(false);
  const [confirmNoAgentSend, setConfirmNoAgentSend] = useState(false);
  const [maxRelativeDepth, setMaxRelativeDepth] = useState<number>(() =>
    typeof window !== 'undefined' && window.innerWidth <= 720 ? 3 : 6,
  );

  useEffect(() => {
    const parentEl = composerTimelineRef.current?.parentElement;
    if (!parentEl) return undefined;
    const updateWidth = (width: number) => {
      if (width <= 0) return;
      const next = maxRelativeDepthForWidth(width);
      setMaxRelativeDepth((prev) => (prev === next ? prev : next));
    };
    const cs = window.getComputedStyle(parentEl);
    const padX = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0);
    updateWidth(parentEl.clientWidth - padX);
    if (typeof ResizeObserver === 'undefined') return undefined;
    const ro = new ResizeObserver((entries) => {
      for (const entry of entries) {
        updateWidth(entry.contentRect.width);
      }
    });
    ro.observe(parentEl);
    return () => ro.disconnect();
  }, [access.canTalk, thread.id]);

  const draft = composerDraftByThread[thread.id] ?? '';
  const attachments = composerAttachmentsByThread[thread.id] ?? [];
  const replyTarget = replyTargetByThread[thread.id] ?? null;
  const workspaceFiles = filesByThread[thread.id] ?? [];
  const skippedMap = skippedWakeByThread[thread.id];

  useEffect(() => {
    setEditorMode('write');
    setMentionQuery(null);
    setAttachOpen(false);
    setConfirmNoAgentSend(false);
  }, [thread.id]);

  useEffect(() => {
    if (replyTarget && access.canTalk) {
      setEditorMode('write');
      textareaRef.current?.focus();
    }
  }, [replyTarget?.seq, replyTarget?.quoteText, access.canTalk]);

  useEffect(() => {
    if (!attachOpen) return;
    const handleDocClick = (e: MouseEvent) => {
      if (attachMenuRef.current && !attachMenuRef.current.contains(e.target as Node)) {
        setAttachOpen(false);
      }
    };
    document.addEventListener('mousedown', handleDocClick);
    return () => document.removeEventListener('mousedown', handleDocClick);
  }, [attachOpen]);

  const parentBySeq = useMemo(() => buildRedditCommentTree(thread).parentBySeq, [thread]);
  const replyDepth = useMemo(
    () =>
      relativeDepthInPage(
        parentBySeq,
        threadFocusSeq,
        replyTarget?.seq ?? null,
        maxRelativeDepth,
      ),
    [maxRelativeDepth, parentBySeq, replyTarget?.seq, threadFocusSeq],
  );
  const composerTimelineStyle = useMemo(
    () => ({ '--composer-reply-depth': replyDepth }) as CSSProperties,
    [replyDepth],
  );

  const activeAgentCount = useMemo(
    () =>
      identities.filter(
        (id) => id.kind === 'agent' && !id.archived && id.status !== 'archived',
      ).length,
    [identities],
  );

  const mentionMatches = useMemo(() => {
    if (mentionQuery === null) return [];
    const q = mentionQuery.toLowerCase();
    const participantAddrs = new Set(
      thread.participants.filter((p) => p.subscribed).map((p) => p.address),
    );
    const filtered = identities.filter(
      (id) =>
        !(id.kind === 'agent' && (id.archived || id.status === 'archived')) &&
        (id.address.toLowerCase().includes(q) ||
          id.displayName.toLowerCase().includes(q) ||
          (id.model ?? '').toLowerCase().includes(q)),
    );
    const rank = (id: (typeof identities)[number]) => {
      if (id.kind === 'agent' && id.originThreadId === thread.id) return 0;
      if (id.kind === 'agent' && participantAddrs.has(id.address)) return 1;
      if (id.kind === 'agent') return 2;
      return 3;
    };
    return [...filtered].sort((a, b) => rank(a) - rank(b));
  }, [identities, mentionQuery, thread.id, thread.participants]);

  const wakePlan = useMemo(
    () => computeThreadWakePlan(thread, draft),
    [computeThreadWakePlan, thread, draft],
  );

  const wokenAgents = useMemo(
    () => wakePlan.agents.filter((e) => !e.skipped),
    [wakePlan.agents],
  );

  useEffect(() => {
    setConfirmNoAgentSend(false);
  }, [draft, replyTarget?.seq, wokenAgents.length]);

  const notifiedHumans = useMemo(
    () => wakePlan.humans.filter((e) => !e.skipped && e.address !== viewer),
    [wakePlan.humans, viewer],
  );

  const skippedCount = useMemo(() => {
    const mapCount = skippedMap
      ? Object.values(skippedMap).filter(Boolean).length
      : 0;
    const planCount = [...wakePlan.agents, ...wakePlan.humans].filter((e) => e.skipped).length;
    return Math.max(mapCount, planCount);
  }, [skippedMap, wakePlan.agents, wakePlan.humans]);

  if (!access.canTalk) {
    return (
      <div className="gl-timeline">
        <div className="gl-composer-row">
          <div className="gl-spine-node">
            <Avatar address={viewer} size="md" />
          </div>
          <div style={{ minWidth: 0 }}>
            <div className="gl-readonly-banner">
              <div>
                <strong>{t('readonlyTitle')}</strong> <IdentityBadge address={viewer} />{' '}
                {access.project ? (
                  <>
                    {t('readonlyProjectBefore')}{' '}
                    <strong>{access.project.name}</strong>{' '}
                    {t('readonlyProjectMiddle')}{' '}
                    <IdentityBadge address={access.project.creator} />
                    {t('readonlyProjectAfter')}
                  </>
                ) : (
                  t('readonlyNoProject')
                )}
              </div>
              {access.project && (
                <button
                  type="button"
                  className="btn-sm"
                  onClick={() => openProjectDashboard(access.project!.id)}
                >
                  {t('openProjectPermissions')}
                </button>
              )}
            </div>
          </div>
        </div>
      </div>
    );
  }

  const targetPost = replyTarget
    ? thread.items.find(
        (item): item is ThreadPostItem => item.type === 'post' && item.seq === replyTarget.seq,
      ) ?? null
    : null;

  const replySnippetSource = replyTarget?.quoteText ?? targetPost?.body ?? '';
  const replySnippetClean = prettifyPlainTextMentions(replySnippetSource, { mode: 'name-only' })
    .replace(/\s+/g, ' ')
    .trim();
  const replySnippet =
    replySnippetClean.slice(0, 72) + (replySnippetClean.length > 72 ? '...' : '');

  const handleDraftChange = (e: ChangeEvent<HTMLTextAreaElement>) => {
    const rawVal = e.target.value;
    const rawCursor = e.target.selectionStart ?? rawVal.length;
    const prettified = prettifyComposerChange(rawVal, rawCursor);
    const val = prettified.value;
    setComposerDraft(thread.id, val);
    if (val !== rawVal && textareaRef.current) {
      const targetEl = textareaRef.current;
      window.requestAnimationFrame(() => {
        targetEl.setSelectionRange(prettified.cursor, prettified.cursor);
      });
    }
    const beforeCursor = val.slice(0, prettified.cursor);
    const match = beforeCursor.match(/@([A-Za-z0-9._-]*)$/);
    if (match) {
      setMentionQuery(match[1] ?? '');
    } else {
      setMentionQuery(null);
    }
  };

  const handleInsertMention = (address: string) => {
    const el = textareaRef.current;
    const snippet = `${formatMentionHandle(address)} `;
    setEditorMode('write');

    if (el) {
      const start = el.selectionStart ?? draft.length;
      const end = el.selectionEnd ?? draft.length;
      const before = draft.slice(0, start);
      const replacedBefore = before.replace(/@[A-Za-z0-9._-]*$/, '');
      const nextValue = replacedBefore + snippet + draft.slice(end);
      setComposerDraft(thread.id, nextValue);
      setMentionQuery(null);
      window.requestAnimationFrame(() => {
        el.focus();
        const pos = replacedBefore.length + snippet.length;
        el.setSelectionRange(pos, pos);
      });
    } else {
      const sep = draft.length === 0 || /[\s\n]$/.test(draft) ? '' : ' ';
      setComposerDraft(thread.id, draft + sep + snippet);
      setMentionQuery(null);
    }
  };

  const handleAddReplyMention = (author: string) => {
    setEditorMode('write');
    const token = formatMentionHandle(author);
    if (!draft.includes(token)) {
      const sep = draft.length === 0 || /[\s\n]$/.test(draft) ? '' : ' ';
      setComposerDraft(thread.id, `${draft}${sep}${token} `);
    }
    textareaRef.current?.focus();
  };

  const handleAttachWorkspaceFile = (wf: WorkspaceFile) => {
    const uri = `misaka-file://${wf.path}`;
    if (!attachments.some((a) => a.uri === uri || a.path === wf.path)) {
      const name = wf.path.split('/').pop() || wf.path;
      addComposerAttachment(thread.id, {
        name,
        uri,
        path: wf.path,
        size: formatByteSize(wf.content),
        kind: detectAttachmentKind(wf.path),
        isText: true,
      });
    }
    setAttachOpen(false);
  };

  const handleSubmit = (force = false) => {
    if (!draft.trim()) return;
    if (!force && !confirmNoAgentSend && wokenAgents.length === 0) {
      setConfirmNoAgentSend(true);
      return;
    }
    const sent = submitPost(thread.id);
    if (sent) {
      setEditorMode('write');
      setMentionQuery(null);
      setAttachOpen(false);
      setConfirmNoAgentSend(false);
    }
  };

  const handleKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
      e.preventDefault();
      handleSubmit();
    } else if (e.key === 'Escape') {
      if (mentionQuery !== null) {
        e.preventDefault();
        setMentionQuery(null);
      } else if (attachOpen) {
        e.preventDefault();
        setAttachOpen(false);
      } else if (confirmNoAgentSend) {
        e.preventDefault();
        setConfirmNoAgentSend(false);
      }
    }
  };

  const translateWakeReason = (reason: WakeEntry['reason']): string => {
    switch (reason) {
      case 'mention':
        return t('reasonMention');
      case 'auto-subscribe':
        return t('reasonAutoSubscribe');
      case 'thread-reply':
        return t('reasonThreadReply');
      case 'subscriber':
        return t('reasonSubscriber');
    }
  };

  const renderWakeChip = (entry: WakeEntry, kind: 'wake' | 'notify') => {
    const isMentioned = entry.reason === 'mention';
    const actionLabel = kind === 'wake' ? t('willWakeAction') : t('willNotifyAction');
    const visibleAddress = formatVisibleAddress(entry.address);
    const title = t('wakeChipTooltip', {
      action: actionLabel,
      address: visibleAddress,
      reason: translateWakeReason(entry.reason),
    });
    const skipTitle = t('skipTurnTooltip', { address: visibleAddress });
    return (
      <span
        key={entry.address}
        className={`gl-effect-chip${isMentioned ? ' is-mentioned' : ''}`}
        title={title}
      >
        <Avatar address={entry.address} size="xs" />
        <IdentityBadge address={entry.address} />
        <button
          type="button"
          className="gl-effect-remove"
          onClick={() => toggleSkipWakeTarget(thread.id, entry.address)}
          title={skipTitle}
          aria-label={skipTitle}
        >
          &times;
        </button>
      </span>
    );
  };

  return (
    <div
      ref={composerTimelineRef}
      className="gl-timeline gl-composer-timeline"
      data-reply-depth={replyDepth}
      style={composerTimelineStyle}
    >
      <div className="gl-composer-row">
        <div className="gl-spine-node">
          <Avatar address={viewer} size="md" />
        </div>
        <div style={{ minWidth: 0 }}>
          <div className="gl-editor-card">
            <div className="gl-editor-toolbar">
              <div className="gl-editor-tabs">
                <button
                  type="button"
                  className={`gl-editor-tab${editorMode === 'write' ? ' active' : ''}`}
                  onClick={() => setEditorMode('write')}
                >
                  {t('tabWrite')}
                </button>
                <button
                  type="button"
                  className={`gl-editor-tab${editorMode === 'preview' ? ' active' : ''}`}
                  onClick={() => setEditorMode('preview')}
                >
                  {t('tabPreview')}
                </button>
              </div>
              <div style={{ display: 'flex', gap: 6, alignItems: 'center', position: 'relative' }}>
                <button
                  type="button"
                  className="btn-subtle"
                  onClick={() => setMentionQuery((q) => (q === null ? '' : null))}
                >
                  {t('btnMention')}
                </button>
                <div ref={attachMenuRef} style={{ position: 'relative' }}>
                  <button
                    type="button"
                    className="btn-subtle"
                    onClick={() => setAttachOpen((v) => !v)}
                  >
                    {t('btnAttachWorkspaceFile')}
                  </button>
                  {attachOpen && (
                    <div
                      className="viewer-menu"
                      style={{ minWidth: 260, maxHeight: 240, overflowY: 'auto' }}
                    >
                      {workspaceFiles.length === 0 ? (
                        <div style={{ padding: '6px 10px', fontSize: 12, color: 'var(--text-muted)' }}>
                          {t('noWorkspaceFiles')}
                        </div>
                      ) : (
                        workspaceFiles.map((wf) => {
                          const alreadyAttached = attachments.some((a) => a.path === wf.path);
                          return (
                            <button
                              key={wf.path}
                              type="button"
                              className={`viewer-menu-item${alreadyAttached ? ' active' : ''}`}
                              onClick={() => handleAttachWorkspaceFile(wf)}
                            >
                              <code className="mono" style={{ fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                                misaka-file://{wf.path}
                              </code>
                            </button>
                          );
                        })
                      )}
                    </div>
                  )}
                </div>
              </div>
            </div>

            {replyTarget && (
              <div className="gl-quote-strip">
                <div className="gl-reply-meta">
                  <span>{t('replyingToLabel')}</span>
                  <button
                    type="button"
                    className="gl-reply-pill btn-subtle"
                    onClick={() => openThread(thread.id, replyTarget.seq)}
                    title={t('jumpToSeq', { seq: replyTarget.seq })}
                  >
                    #{replyTarget.seq}
                  </button>
                  <Avatar address={replyTarget.author} size="xs" />
                  <IdentityBadge address={replyTarget.author} />
                  {replySnippet && (
                    <span className="gl-reply-snippet">&mdash; &ldquo;{replySnippet}&rdquo;</span>
                  )}
                </div>
                <div className="gl-reply-actions">
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => handleAddReplyMention(replyTarget.author)}
                  >
                    {t('addReplyMention', {
                      name: formatVisibleName(replyTarget.author),
                    })}
                  </button>
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => setReplyTarget(thread.id, null)}
                    title={t('clearReplyTarget')}
                    aria-label={t('clearReplyTarget')}
                  >
                    &times;
                  </button>
                </div>
              </div>
            )}

            <div className="gl-editor-body">
              {mentionQuery !== null && (
                <div className="mention-popover">
                  {activeAgentCount === 0 && (
                    <div className="gl-mention-empty-spawn">
                      <div>
                        <strong>{t('mentionEmptyNoAgentsTitle')}</strong>
                        <div className="gl-mention-empty-desc">
                          {t('mentionEmptyNoAgentsDesc')}
                        </div>
                      </div>
                    </div>
                  )}
                  {mentionMatches.map((id) => (
                    <button
                      key={id.address}
                      type="button"
                      className="mention-option"
                      onClick={() => handleInsertMention(id.address)}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
                        <Avatar address={id.address} size="xs" disablePopover />
                        <IdentityBadge address={id.address} alwaysFull disablePopover />
                        {id.kind === 'agent' && id.originThreadId === thread.id && (
                          <span className="gl-mention-origin-badge">
                            {t('mentionOriginThreadBadge')}
                          </span>
                        )}
                      </span>
                      <span style={{ fontSize: 11.5, color: 'var(--text-muted)' }}>
                        {id.kind === 'agent'
                          ? `${id.harness ?? tc('kindAgent')} · ${id.model ?? ''}`
                          : id.displayName}
                      </span>
                    </button>
                  ))}
                  <div
                    className={`gl-mention-create-footer${
                      mentionMatches.length > 0 ? ' has-sep' : ''
                    }`}
                  >
                    <button
                      type="button"
                      className="mention-option gl-mention-create-option"
                      data-mention-action="create-agent"
                      onClick={(e) => {
                        const anchor = e.currentTarget;
                        setMentionQuery(null);
                        void spawnAndOpenAgentProfile(anchor, {
                          originThreadId: thread.id,
                          onSpawned: (created) => handleInsertMention(created.address),
                        });
                      }}
                    >
                      <span className="gl-mention-create-main">
                        <span className="nt-mention-create-icon" aria-hidden="true">
                          <Plus size={12} strokeWidth={2.2} />
                        </span>
                        <span>{t('mentionCreateAgent')}</span>
                      </span>
                      <span className="gl-mention-create-hint">{t('mentionCreateAgentHint')}</span>
                    </button>
                  </div>
                </div>
              )}

              {editorMode === 'write' ? (
                <textarea
                  ref={textareaRef}
                  value={draft}
                  onChange={handleDraftChange}
                  onKeyDown={handleKeyDown}
                  placeholder={t('composerPlaceholder')}
                />
              ) : (
                <div className="gl-editor-preview gl-note-body">
                  {draft.trim() ? (
                    <MarkdownBody
                      text={draft}
                      onOpenFile={(path) => openAttachmentInEditor(thread.id, path)}
                      onJumpSeq={(seq) => openThread(thread.id, seq)}
                    />
                  ) : (
                    <span style={{ color: 'var(--text-muted)' }}>{t('previewEmpty')}</span>
                  )}
                </div>
              )}
            </div>

            {attachments.length > 0 && (
              <div className="gl-editor-draft-atts">
                {attachments.map((att) => (
                  <span key={att.uri} className="gl-att-chip">
                    <code className="mono">misaka-file://{att.path}</code>
                    <button
                      type="button"
                      className="btn-subtle"
                      onClick={() => removeComposerAttachment(thread.id, att.uri)}
                      aria-label={t('removeAttachmentAria', { path: att.path })}
                    >
                      &times;
                    </button>
                  </span>
                ))}
              </div>
            )}

            <div className="gl-wake-strip">
              <div className="gl-wake-groups">
                <span className="gl-wake-group">
                  <span className="gl-wake-label">{t('willWakeLabel')}</span>
                  {wokenAgents.length > 0 ? (
                    wokenAgents.map((entry) => renderWakeChip(entry, 'wake'))
                  ) : (
                    <span>{t('wakeNone')}</span>
                  )}
                </span>
                <span className="gl-wake-sep">&middot;</span>
                <span className="gl-wake-group">
                  <span className="gl-wake-label">{t('willNotifyLabel')}</span>
                  {notifiedHumans.length > 0 ? (
                    notifiedHumans.map((entry) => renderWakeChip(entry, 'notify'))
                  ) : (
                    <span>{t('wakeNone')}</span>
                  )}
                </span>
              </div>
              {skippedCount > 0 && (
                <button
                  type="button"
                  className="btn-subtle gl-wake-reset"
                  onClick={() => restoreAllWakeTargets(thread.id)}
                >
                  {t('restoreAllWake', { count: skippedCount })}
                </button>
              )}
            </div>
          </div>

          {confirmNoAgentSend && wokenAgents.length === 0 && (
            <div className="gl-composer-no-agent-warn" role="alert">
              <span className="gl-composer-no-agent-warn-copy">
                <TriangleAlert size={14} aria-hidden="true" />
                <span>{t('noAgentWakeWarning')}</span>
              </span>
              <div className="gl-composer-no-agent-warn-actions">
                {skippedCount > 0 && (
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => restoreAllWakeTargets(thread.id)}
                  >
                    {t('restoreAllWake', { count: skippedCount })}
                  </button>
                )}
                <button
                  type="button"
                  className="btn-sm"
                  onClick={() => {
                    setConfirmNoAgentSend(false);
                    textareaRef.current?.focus();
                  }}
                >
                  {tc('cancel')}
                </button>
                <button
                  type="button"
                  className="btn-sm btn-confirm"
                  data-confirm-no-agent-send="true"
                  onClick={() => handleSubmit(true)}
                >
                  {t('sendAnyway')}
                </button>
              </div>
            </div>
          )}

          <div className="gl-composer-submit-row">
            <span style={{ fontSize: 12, color: 'var(--text-muted)' }}>
              {t('composerHintBefore')}
              <code className="mono">@identity@site</code>
              {t('composerHintMiddle')}
              <code className="mono">Ctrl+Enter</code>
              {t('composerHintAfter')}
            </span>
            <div style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
              <button
                type="button"
                className="btn-confirm"
                disabled={!draft.trim()}
                onClick={() => handleSubmit()}
              >
                {t('sendMessage')}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
