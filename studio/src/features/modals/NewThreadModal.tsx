import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { FormEvent, PointerEvent as ReactPointerEvent } from 'react';
import { ArrowUp, Plus } from 'lucide-react';
import { useStudio } from '../../api/studioContext';
import { extractMentions, parseIdentityAddress } from '../../api/wakePlan';
import { Avatar } from '../../components/Avatar';
import { IdentityBadge } from '../../components/IdentityBadge';
import { useI18n, useSliceT } from '../../i18n';
import { SHELL_MESSAGES } from '../../i18n/shellMessages';
import {
  formatMentionHandle,
  prettifyComposerChange,
  replaceAgentMentionHandles,
} from '../../lib/identityPrettifier';
import type { SpawnAgentInput } from '../../types/models';
import {
  buildOrderedMentionKeys,
  computeAutoGrowHeight,
  computeCenteredIslandRect,
  computeInlineDialogSize,
  computeMentionPlacement,
  computeSymmetricResize,
  findMentionToken,
  NT_DEFAULT_HEIGHT,
  NT_DEFAULT_WIDTH,
  NT_LINE_HEIGHT,
  pickDefaultThreadWorker,
  type IslandRect,
  type MentionToken,
  type ResizeDir,
} from './newThreadIsland';

interface MentionPopupState {
  token: MentionToken;
  placement: 'above' | 'below';
  caretLeft: number;
  caretTop: number;
  caretBottom: number;
  left: number;
  top: number;
  activeKey: string;
}

const RESIZE_DIRS: ResizeDir[] = ['n', 's', 'e', 'w', 'nw', 'ne', 'sw', 'se'];

export function NewThreadModal() {
  const { tc } = useI18n();
  const t = useSliceT(SHELL_MESSAGES);
  const {
    viewer,
    projects,
    identities,
    workerResources,
    newThreadModalOpen,
    newThreadDefaultProjectId,
    userThreadDraftsByViewer,
    editingThreadDraftId,
    lastAgentRename,
    closeNewThreadModal,
    saveThreadDraft,
    deleteThreadDraft,
    createThread,
    openThread,
    spawnAgent,
  } = useStudio();

  const viewerDrafts = userThreadDraftsByViewer[viewer] ?? [];
  const editingDraft = editingThreadDraftId
    ? viewerDrafts.find((d) => d.id === editingThreadDraftId) ?? null
    : null;

  const [prompt, setPrompt] = useState('');
  const [resolvedTitle, setResolvedTitle] = useState('');
  const [resolvedProjectId, setResolvedProjectId] = useState<string | null>(null);
  const [resolvedSummaryAgent, setResolvedSummaryAgent] = useState<string | null>(null);
  const [islandRect, setIslandRect] = useState<IslandRect>(() =>
    computeCenteredIslandRect(NT_DEFAULT_WIDTH, NT_DEFAULT_HEIGHT, 1280, 800),
  );
  const [mentionState, setMentionState] = useState<MentionPopupState | null>(null);

  const [agentDialogOpen, setAgentDialogOpen] = useState(false);
  const [pendingMentionRange, setPendingMentionRange] = useState<{ start: number; end: number } | null>(null);
  const [workerAddress, setWorkerAddress] = useState('');
  const [agentName, setAgentName] = useState('');
  const [agentModel, setAgentModel] = useState('');
  const [reasoningEffort, setReasoningEffort] = useState('');
  const [sandboxMode, setSandboxMode] = useState('');
  const [agentSubmitting, setAgentSubmitting] = useState(false);
  const [agentError, setAgentError] = useState<string | null>(null);
  const [agentDialogSize, setAgentDialogSize] = useState<{ width: number; maxHeight: number }>({
    width: 420,
    maxHeight: 260,
  });

  const [draftConfirmOpen, setDraftConfirmOpen] = useState(false);
  const [draftDialogSize, setDraftDialogSize] = useState<{ width: number; maxHeight: number }>({
    width: 360,
    maxHeight: 200,
  });

  const promptRef = useRef<HTMLTextAreaElement | null>(null);
  const editorWrapRef = useRef<HTMLDivElement | null>(null);
  const mirrorRef = useRef<HTMLDivElement | null>(null);
  const mentionPopoverRef = useRef<HTMLDivElement | null>(null);
  const agentWorkerRef = useRef<HTMLSelectElement | null>(null);
  const draftSaveBtnRef = useRef<HTMLButtonElement | null>(null);
  const initialPromptRef = useRef<string>('');
  const agentDialogOpenRef = useRef(agentDialogOpen);
  const draftConfirmOpenRef = useRef(draftConfirmOpen);
  agentDialogOpenRef.current = agentDialogOpen;
  draftConfirmOpenRef.current = draftConfirmOpen;

  const talkableProjects = useMemo(
    () =>
      projects.filter(
        (proj) =>
          proj.status !== 'archived' &&
          (proj.creator === viewer ||
            proj.members.some(
              (m) => m.address === viewer && (m.permission === 'talk' || m.permission === 'admin'),
            )),
      ),
    [projects, viewer],
  );

  const syncInlineDialogSizes = useCallback(() => {
    const promptEl = promptRef.current;
    if (!promptEl) return;
    const rect = promptEl.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    setAgentDialogSize(computeInlineDialogSize(rect.width, rect.height, 420));
    setDraftDialogSize(computeInlineDialogSize(rect.width, rect.height, 360));
  }, []);

  const syncMirrorStyle = useCallback(() => {
    const promptEl = promptRef.current;
    const mirrorEl = mirrorRef.current;
    if (!promptEl || !mirrorEl) return;
    const cs = window.getComputedStyle(promptEl);
    mirrorEl.style.width = `${promptEl.clientWidth}px`;
    mirrorEl.style.paddingTop = cs.paddingTop;
    mirrorEl.style.paddingRight = cs.paddingRight;
    mirrorEl.style.paddingBottom = cs.paddingBottom;
    mirrorEl.style.paddingLeft = cs.paddingLeft;
    mirrorEl.style.fontFamily = cs.fontFamily;
    mirrorEl.style.fontSize = cs.fontSize;
    mirrorEl.style.fontWeight = cs.fontWeight;
    mirrorEl.style.lineHeight = cs.lineHeight;
    mirrorEl.style.letterSpacing = cs.letterSpacing;
  }, []);

  const maybeAutoGrow = useCallback(
    (valueOverride?: string) => {
      const promptEl = promptRef.current;
      const mirrorEl = mirrorRef.current;
      if (!promptEl || !mirrorEl) return;
      const cs = window.getComputedStyle(promptEl);
      const padV = parseFloat(cs.paddingTop) + parseFloat(cs.paddingBottom);
      syncMirrorStyle();
      const val = valueOverride ?? promptEl.value;
      const needsZws = val.length === 0 || val.endsWith('\n');
      mirrorEl.textContent = needsZws ? `${val}\u200b` : val;
      const contentLines = Math.max(1, Math.round((mirrorEl.scrollHeight - padV) / NT_LINE_HEIGHT));
      const visibleLines = Math.max(1, Math.floor((promptEl.clientHeight - padV) / NT_LINE_HEIGHT));

      setIslandRect((prev) => {
        const nextH = computeAutoGrowHeight(
          prev.height,
          contentLines,
          visibleLines,
          window.innerHeight,
        );
        if (nextH <= prev.height) return prev;
        return computeCenteredIslandRect(prev.width, nextH, window.innerWidth, window.innerHeight);
      });
    },
    [syncMirrorStyle],
  );

  useEffect(() => {
    if (!newThreadModalOpen) return;

    const initialPrompt = editingDraft ? editingDraft.prompt : '';
    if (editingDraft) {
      const validDraftProj =
        editingDraft.projectId && talkableProjects.some((p) => p.id === editingDraft.projectId)
          ? editingDraft.projectId
          : null;
      setPrompt(editingDraft.prompt);
      setResolvedTitle(editingDraft.title);
      setResolvedProjectId(validDraftProj);
      setResolvedSummaryAgent(editingDraft.summaryAgent ?? null);
    } else {
      const preferred =
        newThreadDefaultProjectId &&
        talkableProjects.some((p) => p.id === newThreadDefaultProjectId)
          ? newThreadDefaultProjectId
          : null;
      setPrompt('');
      setResolvedTitle('');
      setResolvedProjectId(preferred);
      setResolvedSummaryAgent(null);
    }

    initialPromptRef.current = initialPrompt;
    setMentionState(null);
    setAgentDialogOpen(false);
    setDraftConfirmOpen(false);
    setPendingMentionRange(null);
    setAgentError(null);
    setIslandRect(
      computeCenteredIslandRect(
        NT_DEFAULT_WIDTH,
        NT_DEFAULT_HEIGHT,
        window.innerWidth,
        window.innerHeight,
      ),
    );

    const rafId = window.requestAnimationFrame(() => {
      promptRef.current?.focus();
      maybeAutoGrow(initialPrompt);
    });
    return () => window.cancelAnimationFrame(rafId);
    // Re-sync modal defaults only when opened, target draft changes, or default project changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [newThreadModalOpen, newThreadDefaultProjectId, editingThreadDraftId]);

  useEffect(() => {
    if (!newThreadModalOpen || !lastAgentRename) return;
    setPrompt((prev) =>
      replaceAgentMentionHandles(prev, lastAgentRename.fromAddress, lastAgentRename.toAddress),
    );
    setResolvedSummaryAgent((prev) =>
      prev === lastAgentRename.fromAddress ? lastAgentRename.toAddress : prev,
    );
  }, [lastAgentRename, newThreadModalOpen]);

  useEffect(() => {
    if (!newThreadModalOpen) return;
    const handleResize = () => {
      setIslandRect((prev) =>
        computeCenteredIslandRect(prev.width, prev.height, window.innerWidth, window.innerHeight),
      );
      syncInlineDialogSizes();
    };
    window.addEventListener('resize', handleResize);
    return () => window.removeEventListener('resize', handleResize);
  }, [newThreadModalOpen, syncInlineDialogSizes]);

  useEffect(() => {
    if (!newThreadModalOpen || typeof ResizeObserver === 'undefined') return;
    const el = editorWrapRef.current;
    if (!el) return;
    const observer = new ResizeObserver(() => {
      syncInlineDialogSizes();
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [newThreadModalOpen, syncInlineDialogSizes]);

  useEffect(() => {
    if (agentDialogOpen || draftConfirmOpen) {
      syncInlineDialogSizes();
    }
  }, [agentDialogOpen, draftConfirmOpen, islandRect, syncInlineDialogSizes]);

  const mentionQuery = mentionState?.token.query ?? null;

  const mentionMatches = useMemo(() => {
    if (mentionQuery === null) return [];
    const q = mentionQuery.toLowerCase();
    return identities.filter(
      (id) =>
        !(id.kind === 'agent' && (id.archived || id.status === 'archived')) &&
        (id.address.toLowerCase().includes(q) ||
          id.displayName.toLowerCase().includes(q) ||
          (id.model ?? '').toLowerCase().includes(q) ||
          (id.harness ?? '').toLowerCase().includes(q)),
    );
  }, [identities, mentionQuery]);

  const orderedMentionKeys = useMemo(() => {
    if (!mentionState) return [];
    return buildOrderedMentionKeys(
      mentionState.placement,
      mentionMatches.map((m) => m.address),
    );
  }, [mentionMatches, mentionState]);

  const activeMentionKey = useMemo(() => {
    if (!mentionState) return 'create';
    if (orderedMentionKeys.includes(mentionState.activeKey)) {
      return mentionState.activeKey;
    }
    return orderedMentionKeys[0] ?? 'create';
  }, [mentionState, orderedMentionKeys]);

  const getCaretCoords = useCallback(
    (charIndex: number) => {
      const promptEl = promptRef.current;
      const mirrorEl = mirrorRef.current;
      if (!promptEl || !mirrorEl) {
        return { left: 24, top: 24, bottom: 24 + NT_LINE_HEIGHT };
      }
      syncMirrorStyle();
      mirrorEl.textContent = promptEl.value.slice(0, charIndex);
      const marker = document.createElement('span');
      marker.textContent = '\u200b';
      mirrorEl.appendChild(marker);

      const taRect = promptEl.getBoundingClientRect();
      const mirrorRect = mirrorEl.getBoundingClientRect();
      const markerRect = marker.getBoundingClientRect();
      const relLeft = markerRect.left - mirrorRect.left;
      const relTop = markerRect.top - mirrorRect.top;

      return {
        left: taRect.left + relLeft - promptEl.scrollLeft,
        top: taRect.top + relTop - promptEl.scrollTop,
        bottom: taRect.top + relTop - promptEl.scrollTop + NT_LINE_HEIGHT,
      };
    },
    [syncMirrorStyle],
  );

  useEffect(() => {
    if (!mentionState || !mentionPopoverRef.current) return;
    const popRect = mentionPopoverRef.current.getBoundingClientRect();
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const nextLeft = Math.round(Math.max(12, Math.min(mentionState.caretLeft, vw - popRect.width - 12)));
    const nextTop = Math.round(
      mentionState.placement === 'below'
        ? Math.min(vh - popRect.height - 12, mentionState.caretBottom + 6)
        : Math.max(12, mentionState.caretTop - popRect.height - 6),
    );
    if (nextLeft !== mentionState.left || nextTop !== mentionState.top) {
      setMentionState((prev) => (prev ? { ...prev, left: nextLeft, top: nextTop } : null));
    }
  }, [mentionState, mentionMatches.length, islandRect]);

  useEffect(() => {
    if (!mentionState || !mentionPopoverRef.current) return;
    const activeEl = mentionPopoverRef.current.querySelector('.nt-mention-option.is-active');
    if (activeEl instanceof HTMLElement && typeof activeEl.scrollIntoView === 'function') {
      activeEl.scrollIntoView({ block: 'nearest' });
    }
  }, [activeMentionKey, mentionState]);

  const openOrUpdateMention = useCallback(
    (valueOverride?: string, cursorOverride?: number) => {
      if (agentDialogOpenRef.current || draftConfirmOpenRef.current) return;
      const promptEl = promptRef.current;
      const val = valueOverride ?? promptEl?.value ?? '';
      const cursor = cursorOverride ?? promptEl?.selectionStart ?? val.length;
      const token = findMentionToken(val, cursor);
      if (!token) {
        setMentionState(null);
        return;
      }

      const coords = getCaretCoords(token.start);
      const placement = computeMentionPlacement(coords.top, coords.bottom, window.innerHeight);
      const q = token.query.toLowerCase();
      const matches = identities.filter(
        (id) =>
          !(id.kind === 'agent' && (id.archived || id.status === 'archived')) &&
          (id.address.toLowerCase().includes(q) ||
            id.displayName.toLowerCase().includes(q) ||
            (id.model ?? '').toLowerCase().includes(q) ||
            (id.harness ?? '').toLowerCase().includes(q)),
      );

      setMentionState((prev) => {
        const queryChanged = !prev || prev.token.query !== token.query;
        const nextActiveKey = queryChanged
          ? token.query.length > 0 && matches.length > 0
            ? matches[0]!.address
            : 'create'
          : prev.activeKey;
        const left = Math.round(Math.max(12, Math.min(coords.left, window.innerWidth - 390 - 12)));
        const top = Math.round(
          placement === 'below' ? coords.bottom + 6 : Math.max(12, coords.top - 180),
        );
        return {
          token,
          placement,
          caretLeft: coords.left,
          caretTop: coords.top,
          caretBottom: coords.bottom,
          left: prev && !queryChanged ? prev.left : left,
          top: prev && !queryChanged ? prev.top : top,
          activeKey: nextActiveKey,
        };
      });
    },
    [getCaretCoords, identities],
  );

  const isDirty = prompt.trim().length > 0 && prompt !== initialPromptRef.current;

  const requestCancel = useCallback(() => {
    setMentionState(null);
    if (isDirty) {
      setDraftConfirmOpen(true);
      window.setTimeout(() => {
        draftSaveBtnRef.current?.focus();
      }, 0);
      return;
    }
    closeNewThreadModal();
  }, [closeNewThreadModal, isDirty]);

  useEffect(() => {
    if (!newThreadModalOpen) return;
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return;
      if (draftConfirmOpenRef.current) {
        e.preventDefault();
        setDraftConfirmOpen(false);
        promptRef.current?.focus();
        return;
      }
      if (agentDialogOpenRef.current) {
        e.preventDefault();
        setAgentDialogOpen(false);
        setPendingMentionRange(null);
        promptRef.current?.focus();
        return;
      }
      if (mentionState) {
        e.preventDefault();
        setMentionState(null);
        return;
      }
      e.preventDefault();
      requestCancel();
    };
    document.addEventListener('keydown', handleKeyDown);
    return () => document.removeEventListener('keydown', handleKeyDown);
  }, [mentionState, newThreadModalOpen, requestCancel]);

  useEffect(() => {
    if (!newThreadModalOpen || !mentionState) return;
    const handlePointerDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (
        target &&
        !mentionPopoverRef.current?.contains(target) &&
        target !== promptRef.current
      ) {
        setMentionState(null);
      }
    };
    document.addEventListener('mousedown', handlePointerDown);
    return () => document.removeEventListener('mousedown', handlePointerDown);
  }, [mentionState, newThreadModalOpen]);

  if (!newThreadModalOpen) return null;

  const insertAddressIntoRange = (range: { start: number; end: number }, address: string) => {
    const inserted = `${formatMentionHandle(address)} `;
    const current = promptRef.current?.value ?? prompt;
    const start = Math.max(0, Math.min(range.start, current.length));
    const end = Math.max(start, Math.min(range.end, current.length));
    const nextValue = `${current.slice(0, start)}${inserted}${current.slice(end)}`;
    const nextCaret = start + inserted.length;

    setPrompt(nextValue);
    window.requestAnimationFrame(() => {
      const el = promptRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(nextCaret, nextCaret);
      }
      maybeAutoGrow(nextValue);
    });
  };

  const openInlineAgentDialog = (range: { start: number; end: number }) => {
    setPendingMentionRange(range);
    setWorkerAddress('');
    setAgentName('');
    setAgentModel('');
    setReasoningEffort('');
    setSandboxMode('');
    setAgentSubmitting(false);
    setAgentError(null);
    setAgentDialogOpen(true);
    window.setTimeout(() => {
      agentWorkerRef.current?.focus();
    }, 0);
  };

  const confirmMentionItem = (key: string) => {
    if (!mentionState) return;
    const range = { start: mentionState.token.start, end: mentionState.token.end };
    setMentionState(null);
    if (key === 'create') {
      openInlineAgentDialog(range);
    } else {
      insertAddressIntoRange(range, key);
    }
  };

  const cycleMention = (delta: number) => {
    if (orderedMentionKeys.length === 0) return;
    const currentIdx = orderedMentionKeys.indexOf(activeMentionKey);
    const baseIdx = currentIdx === -1 ? 0 : currentIdx;
    const nextIdx = (baseIdx + delta + orderedMentionKeys.length) % orderedMentionKeys.length;
    const nextKey = orderedMentionKeys[nextIdx];
    if (!nextKey) return;
    setMentionState((prev) => (prev ? { ...prev, activeKey: nextKey } : null));
  };

  const handleSubmit = () => {
    const trimmedPrompt = prompt.trim();
    if (!trimmedPrompt) return;

    const mentionedAddrs = extractMentions(trimmedPrompt, identities);
    const hasMentionedAgent = mentionedAddrs.some((addr) => {
      const id = identities.find((item) => item.address === addr);
      return Boolean(id && id.kind === 'agent' && !id.archived && id.status !== 'archived');
    });
    const viewerSite =
      identities.find((item) => item.address === viewer)?.site ?? parseIdentityAddress(viewer).site;
    const defaultWorker = hasMentionedAgent
      ? null
      : pickDefaultThreadWorker(workerResources, viewerSite, viewer);

    const createdId = createThread({
      title: resolvedTitle.trim(),
      prompt: trimmedPrompt,
      projectId: resolvedProjectId,
      summaryAgent: resolvedSummaryAgent,
      spawnAgent: defaultWorker ? { workerAddress: defaultWorker.address } : undefined,
    });

    if (createdId && editingDraft) {
      deleteThreadDraft(editingDraft.id);
    }

    closeNewThreadModal();
    if (createdId) {
      openThread(createdId);
    }
  };

  const handleAgentSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (agentSubmitting || workerResources.length === 0) return;
    const worker = workerResources.find((w) => w.address === workerAddress);
    if (!worker) {
      setAgentError(t('newThreadAgentWorkerRequired'));
      agentWorkerRef.current?.focus();
      return;
    }

    const cleanName = agentName.trim();
    if (cleanName) {
      const dup = identities.some(
        (id) =>
          id.site === worker.site &&
          parseIdentityAddress(id.address).name.toLowerCase() === cleanName.toLowerCase(),
      );
      if (dup) {
        setAgentError(t('spawnAgentNameHint'));
        return;
      }
    }

    const payload: SpawnAgentInput = {
      workerAddress,
      name: cleanName || undefined,
      model: agentModel.trim() || undefined,
      reasoningEffort: reasoningEffort || undefined,
      sandboxMode: sandboxMode || undefined,
    };

    setAgentSubmitting(true);
    setAgentError(null);
    const res = await spawnAgent(payload);
    setAgentSubmitting(false);
    if (res.error) {
      setAgentError(res.error);
      return;
    }

    const range = pendingMentionRange ?? {
      start: promptRef.current?.selectionStart ?? prompt.length,
      end: promptRef.current?.selectionEnd ?? prompt.length,
    };
    setAgentDialogOpen(false);
    setPendingMentionRange(null);
    if (res.identity) {
      insertAddressIntoRange(range, res.identity.address);
    }
  };

  const handleResizePointerDown = (dir: ResizeDir) => (e: ReactPointerEvent<HTMLDivElement>) => {
    e.preventDefault();
    e.stopPropagation();
    const startX = e.clientX;
    const startY = e.clientY;
    const startW = islandRect.width;
    const startH = islandRect.height;

    const onMove = (ev: PointerEvent) => {
      setIslandRect(
        computeSymmetricResize(
          startW,
          startH,
          ev.clientX - startX,
          ev.clientY - startY,
          dir,
          window.innerWidth,
          window.innerHeight,
        ),
      );
    };

    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      if (!agentDialogOpenRef.current && !draftConfirmOpenRef.current) {
        promptRef.current?.focus({ preventScroll: true });
      }
    };

    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  };

  const handleSaveDraft = () => {
    saveThreadDraft({
      id: editingDraft?.id ?? null,
      title: resolvedTitle.trim(),
      prompt,
      projectId: resolvedProjectId,
      summaryAgent: resolvedSummaryAgent,
    });
    setDraftConfirmOpen(false);
    closeNewThreadModal();
  };

  const renderCreateOption = () => {
    const isActive = activeMentionKey === 'create';
    return (
      <button
        key="create"
        type="button"
        role="option"
        aria-selected={isActive}
        className={`nt-mention-option${isActive ? ' is-active' : ''}`}
        onMouseEnter={() =>
          setMentionState((prev) => (prev ? { ...prev, activeKey: 'create' } : null))
        }
        onClick={() => confirmMentionItem('create')}
      >
        <span className="nt-mention-option-main">
          <span className="nt-mention-create-icon" aria-hidden="true">
            <Plus size={12} strokeWidth={2.2} />
          </span>
          <span className="nt-mention-create-text">
            <span className="nt-mention-create-title">{t('newThreadMentionCreateTitle')}</span>
            <span className="nt-mention-create-sub">{t('newThreadMentionCreateSub')}</span>
          </span>
        </span>
        <span className="nt-mention-option-right">
          <span className="nt-mention-enter-hint">Enter ↵</span>
        </span>
      </button>
    );
  };

  const renderAgentsSection = () => {
    if (mentionMatches.length === 0) {
      return <div className="nt-mention-empty">{t('newThreadMentionEmpty')}</div>;
    }
    return (
      <>
        <div className="nt-mention-section-label">{t('newThreadMentionPrevious')}</div>
        {mentionMatches.map((id) => {
          const isActive = activeMentionKey === id.address;
          const meta =
            id.kind === 'agent'
              ? `${id.harness ?? tc('kindAgent')}${id.model ? ` · ${id.model}` : ''}`
              : id.displayName;
          return (
            <button
              key={id.address}
              type="button"
              role="option"
              aria-selected={isActive}
              className={`nt-mention-option${isActive ? ' is-active' : ''}`}
              onMouseEnter={() =>
                setMentionState((prev) => (prev ? { ...prev, activeKey: id.address } : null))
              }
              onClick={() => confirmMentionItem(id.address)}
            >
              <span className="nt-mention-option-main">
                <Avatar address={id.address} size="xs" disablePopover />
                <IdentityBadge address={id.address} alwaysFull disablePopover />
              </span>
              <span className="nt-mention-option-right">
                <span className="nt-mention-meta">{meta}</span>
                <span className="nt-mention-enter-hint">Enter ↵</span>
              </span>
            </button>
          );
        })}
      </>
    );
  };

  return (
    <div
      className="nt-island-overlay"
      role="dialog"
      aria-modal="true"
      aria-label={editingDraft ? t('newThreadEditDraftTitle') : t('newThreadModalTitle')}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) {
          requestCancel();
        }
      }}
    >
      <div
        className="nt-island"
        style={{
          left: `${islandRect.left}px`,
          top: `${islandRect.top}px`,
          width: `${islandRect.width}px`,
          height: `${islandRect.height}px`,
        }}
      >
        {RESIZE_DIRS.map((dir) => (
          <div
            key={dir}
            className={`nt-resize-handle ${dir}`}
            onPointerDown={handleResizePointerDown(dir)}
          />
        ))}

        <svg className="nt-grip-se" viewBox="0 0 10 10" aria-hidden="true">
          <path
            d="M9 3L3 9M9 6.5L6.5 9"
            stroke="currentColor"
            strokeWidth="1.2"
            strokeLinecap="round"
          />
        </svg>

        <div className="nt-editor-wrap" ref={editorWrapRef}>
          <textarea
            id="new-thread-prompt-input"
            ref={promptRef}
            className="nt-prompt"
            value={prompt}
            placeholder={t('newThreadPromptPlaceholder')}
            onChange={(e) => {
              const rawVal = e.target.value;
              const rawCursor = e.target.selectionStart ?? rawVal.length;
              const prettified = prettifyComposerChange(rawVal, rawCursor);
              const val = prettified.value;
              setPrompt(val);
              maybeAutoGrow(val);
              openOrUpdateMention(val, prettified.cursor);
              if (prettified.value !== rawVal && promptRef.current) {
                const targetEl = promptRef.current;
                window.requestAnimationFrame(() => {
                  targetEl.setSelectionRange(prettified.cursor, prettified.cursor);
                });
              }
            }}
            onClick={() => openOrUpdateMention()}
            onKeyUp={(e) => {
              if (
                e.key === 'ArrowLeft' ||
                e.key === 'ArrowRight' ||
                e.key === 'Home' ||
                e.key === 'End'
              ) {
                openOrUpdateMention();
              }
            }}
            onKeyDown={(e) => {
              if (mentionState) {
                if (e.key === 'Tab') {
                  e.preventDefault();
                  cycleMention(e.shiftKey ? -1 : 1);
                  return;
                }
                if (e.key === 'ArrowDown') {
                  e.preventDefault();
                  cycleMention(1);
                  return;
                }
                if (e.key === 'ArrowUp') {
                  e.preventDefault();
                  cycleMention(-1);
                  return;
                }
                if (e.key === 'Enter' && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
                  e.preventDefault();
                  confirmMentionItem(activeMentionKey);
                  return;
                }
                if (e.key === 'Escape') {
                  e.preventDefault();
                  e.stopPropagation();
                  setMentionState(null);
                  return;
                }
              }

              if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                e.preventDefault();
                handleSubmit();
              }
            }}
          />

          <button
            type="button"
            className="nt-send-btn"
            disabled={!prompt.trim()}
            onClick={handleSubmit}
            aria-label={t('newThreadSubmitBtn')}
            title={t('newThreadSubmitTitle')}
          >
            <ArrowUp size={14} strokeWidth={2.2} />
          </button>

          {agentDialogOpen && (
            <div
              className="nt-inline-scrim"
              onMouseDown={(e) => {
                if (e.target === e.currentTarget) {
                  setAgentDialogOpen(false);
                  setPendingMentionRange(null);
                  promptRef.current?.focus();
                }
              }}
            >
              <form
                className="nt-inline-dialog"
                style={{
                  width: `${agentDialogSize.width}px`,
                  maxHeight: `${agentDialogSize.maxHeight}px`,
                }}
                onSubmit={(e) => void handleAgentSubmit(e)}
                noValidate
              >
                <div className="nt-inline-dialog-head">
                  <strong>{t('spawnAgentModalTitle')}</strong>
                  <button
                    type="button"
                    className="btn-subtle btn-sm"
                    aria-label={tc('close')}
                    onClick={() => {
                      setAgentDialogOpen(false);
                      setPendingMentionRange(null);
                      promptRef.current?.focus();
                    }}
                  >
                    ×
                  </button>
                </div>

                <div className="nt-inline-dialog-body">
                  {workerResources.length === 0 ? (
                    <div className="gl-spawn-empty-warn" role="status">
                      {t('spawnAgentNoWorkers')}
                    </div>
                  ) : (
                    <>
                      <div className="nt-agent-grid-2">
                        <label className="gl-field-col">
                          <span className="gl-field-label">{t('spawnAgentWorkerLabel')}</span>
                          <select
                            ref={agentWorkerRef}
                            value={workerAddress}
                            onChange={(e) => setWorkerAddress(e.target.value)}
                          >
                            <option value="">{t('newThreadAgentSelectWorker')}</option>
                            {workerResources.map((w) => (
                              <option key={w.address} value={w.address}>
                                {w.name} ({w.harness}@{w.site})
                              </option>
                            ))}
                          </select>
                        </label>

                        <label className="gl-field-col">
                          <span className="gl-field-label">{t('spawnAgentNameLabel')}</span>
                          <input
                            type="text"
                            value={agentName}
                            onChange={(e) => setAgentName(e.target.value)}
                            placeholder={t('spawnAgentNamePlaceholder')}
                          />
                        </label>
                      </div>

                      <div className="nt-agent-grid-2">
                        <label className="gl-field-col">
                          <span className="gl-field-label">{t('spawnAgentModelLabel')}</span>
                          <input
                            type="text"
                            value={agentModel}
                            onChange={(e) => setAgentModel(e.target.value)}
                            placeholder={t('spawnAgentModelPlaceholder')}
                          />
                        </label>

                        <label className="gl-field-col">
                          <span className="gl-field-label">{t('spawnAgentEffortLabel')}</span>
                          <select
                            value={reasoningEffort}
                            onChange={(e) => setReasoningEffort(e.target.value)}
                          >
                            <option value="">{t('spawnAgentEffortDefault')}</option>
                            <option value="low">low</option>
                            <option value="medium">medium</option>
                            <option value="high">high</option>
                          </select>
                        </label>
                      </div>

                      <label className="gl-field-col">
                        <span className="gl-field-label">{t('spawnAgentPermissionLabel')}</span>
                        <select
                          value={sandboxMode}
                          onChange={(e) => setSandboxMode(e.target.value)}
                        >
                          <option value="">{t('spawnAgentPermissionDefault')}</option>
                          <option value="read-only">{t('spawnAgentPermissionReadOnly')}</option>
                          <option value="workspace-write">
                            {t('spawnAgentPermissionWorkspaceWrite')}
                          </option>
                          <option value="full-access">
                            {t('spawnAgentPermissionFullAccess')}
                          </option>
                        </select>
                      </label>
                    </>
                  )}

                  {agentError && (
                    <div className="gl-form-error" role="alert">
                      {agentError}
                    </div>
                  )}
                </div>

                <div className="nt-inline-dialog-foot">
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => {
                      setAgentDialogOpen(false);
                      setPendingMentionRange(null);
                      promptRef.current?.focus();
                    }}
                  >
                    {t('spawnAgentCancelBtn')}
                  </button>
                  <button
                    type="submit"
                    className="btn-confirm btn-sm"
                    disabled={agentSubmitting || workerResources.length === 0}
                  >
                    {t('newThreadAgentCreateBtn')}
                  </button>
                </div>
              </form>
            </div>
          )}

          {draftConfirmOpen && (
            <div
              className="nt-inline-scrim is-confirm"
              onMouseDown={(e) => {
                if (e.target === e.currentTarget) {
                  setDraftConfirmOpen(false);
                  promptRef.current?.focus();
                }
              }}
            >
              <div
                className="nt-inline-dialog"
                role="alertdialog"
                aria-modal="true"
                aria-labelledby="nt-draft-confirm-title"
                style={{
                  width: `${draftDialogSize.width}px`,
                  maxHeight: `${draftDialogSize.maxHeight}px`,
                }}
              >
                <div className="nt-inline-dialog-head">
                  <strong id="nt-draft-confirm-title">{t('newThreadDraftConfirmTitle')}</strong>
                  <button
                    type="button"
                    className="btn-subtle btn-sm"
                    aria-label={tc('close')}
                    onClick={() => {
                      setDraftConfirmOpen(false);
                      promptRef.current?.focus();
                    }}
                  >
                    ×
                  </button>
                </div>
                <div className="nt-inline-dialog-body">
                  <p className="nt-draft-copy">{t('newThreadDraftConfirmBody')}</p>
                </div>
                <div className="nt-inline-dialog-foot">
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => {
                      setDraftConfirmOpen(false);
                      closeNewThreadModal();
                    }}
                  >
                    {t('newThreadDraftDiscard')}
                  </button>
                  <button
                    type="button"
                    className="btn-sm"
                    onClick={() => {
                      setDraftConfirmOpen(false);
                      promptRef.current?.focus();
                    }}
                  >
                    {t('newThreadDraftKeep')}
                  </button>
                  <button
                    ref={draftSaveBtnRef}
                    type="button"
                    className="btn-confirm btn-sm"
                    onClick={handleSaveDraft}
                  >
                    {t('newThreadSaveDraftBtn')}
                  </button>
                </div>
              </div>
            </div>
          )}
        </div>
      </div>

      {mentionState && (
        <div
          ref={mentionPopoverRef}
          className="nt-mention-popover"
          role="listbox"
          aria-label="Agent completion"
          style={{ left: `${mentionState.left}px`, top: `${mentionState.top}px` }}
          onMouseDown={(e) => e.preventDefault()}
        >
          {mentionState.placement === 'below' ? (
            <>
              {renderCreateOption()}
              <div className="nt-mention-sep" />
              {renderAgentsSection()}
            </>
          ) : (
            <>
              {renderAgentsSection()}
              <div className="nt-mention-sep" />
              {renderCreateOption()}
            </>
          )}
        </div>
      )}

      <div ref={mirrorRef} className="nt-textarea-mirror" aria-hidden="true" />
    </div>
  );
}
