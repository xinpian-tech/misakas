import { useEffect, useRef, useState } from 'react';
import { useStudio } from '../../api/studioContext';
import { parseIdentityAddress } from '../../api/wakePlan';
import { useI18n, useSliceT } from '../../i18n';
import { SHELL_MESSAGES } from '../../i18n/shellMessages';
import type { SpawnAgentInput, WorkerResource } from '../../types/models';

export function reconcileSpawnWorkerSelection(
  currentWorkerAddress: string,
  workerResources: readonly Pick<WorkerResource, 'address' | 'defaultModel'>[],
): { workerAddress: string; defaultModel: string } | null {
  if (
    currentWorkerAddress &&
    workerResources.some((w) => w.address === currentWorkerAddress)
  ) {
    return null;
  }
  const fallback = workerResources[0];
  const nextAddress = fallback?.address ?? '';
  if (nextAddress === currentWorkerAddress) {
    return null;
  }
  return {
    workerAddress: nextAddress,
    defaultModel: fallback?.defaultModel ?? '',
  };
}

export function resolveModelOnWorkerChange(
  currentModel: string,
  prevWorker: Pick<WorkerResource, 'defaultModel'> | null | undefined,
  nextWorker: Pick<WorkerResource, 'defaultModel'> | null | undefined,
): string | null {
  const nextDefault = nextWorker?.defaultModel ?? '';
  if (nextDefault) {
    return nextDefault;
  }
  const prevDefault = prevWorker?.defaultModel ?? '';
  if (prevDefault && currentModel === prevDefault) {
    return '';
  }
  return null;
}

export interface SpawnAgentFieldsProps {
  workerAddress: string;
  onWorkerAddressChange: (addr: string) => void;
  workerReadOnly?: boolean;
  name: string;
  onNameChange: (name: string) => void;
  model: string;
  onModelChange: (model: string) => void;
  reasoningEffort: string;
  onReasoningEffortChange: (effort: string) => void;
  sandboxMode?: string;
  onSandboxModeChange?: (mode: string) => void;
  error?: string | null;
}

export function SpawnAgentFields({
  workerAddress,
  onWorkerAddressChange,
  workerReadOnly = false,
  name,
  onNameChange,
  model,
  onModelChange,
  reasoningEffort,
  onReasoningEffortChange,
  sandboxMode = '',
  onSandboxModeChange,
  error,
}: SpawnAgentFieldsProps) {
  const t = useSliceT(SHELL_MESSAGES);
  const { workerResources } = useStudio();
  const selectedWorker = workerResources.find((w) => w.address === workerAddress) ?? null;

  if (workerResources.length === 0) {
    return (
      <div className="gl-spawn-empty-warn" role="status">
        {t('spawnAgentNoWorkers')}
      </div>
    );
  }

  return (
    <div className="gl-spawn-fields">
      <label className="gl-field-col">
        <span className="gl-field-label">{t('spawnAgentWorkerLabel')}</span>
        <select
          value={workerAddress}
          disabled={workerReadOnly}
          onChange={(e) => {
            const nextAddr = e.target.value;
            onWorkerAddressChange(nextAddr);
            const nextWorker = workerResources.find((w) => w.address === nextAddr);
            const nextModel = resolveModelOnWorkerChange(model, selectedWorker, nextWorker);
            if (nextModel !== null) {
              onModelChange(nextModel);
            }
          }}
        >
          {workerResources.map((w) => (
            <option key={w.address} value={w.address}>
              {w.name} ({w.harness}@{w.site})
              {w.defaultModel ? ` · ${w.defaultModel}` : ''}
            </option>
          ))}
        </select>
      </label>

      <label className="gl-field-col">
        <span className="gl-field-label">
          {t('spawnAgentNameLabel')}{' '}
          <span className="gl-field-opt">{t('optionalTag')}</span>
        </span>
        <input
          type="text"
          value={name}
          onChange={(e) => onNameChange(e.target.value)}
          placeholder={t('spawnAgentNamePlaceholder')}
        />
        <span className="gl-field-hint">{t('spawnAgentNameHint')}</span>
      </label>

      <div className="gl-spawn-two-col">
        <label className="gl-field-col">
          <span className="gl-field-label">
            {t('spawnAgentModelLabel')}{' '}
            <span className="gl-field-opt">{t('optionalTag')}</span>
          </span>
          <input
            type="text"
            value={model}
            onChange={(e) => onModelChange(e.target.value)}
            placeholder={
              selectedWorker?.defaultModel ?? t('spawnAgentModelPlaceholder')
            }
          />
        </label>

        <label className="gl-field-col">
          <span className="gl-field-label">{t('spawnAgentEffortLabel')}</span>
          <select
            value={reasoningEffort}
            onChange={(e) => onReasoningEffortChange(e.target.value)}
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
          data-testid="agent-permission-select"
          value={sandboxMode}
          onChange={(e) => onSandboxModeChange?.(e.target.value)}
        >
          <option value="">{t('spawnAgentPermissionDefault')}</option>
          <option value="read-only">{t('spawnAgentPermissionReadOnly')}</option>
          <option value="workspace-write">{t('spawnAgentPermissionWorkspaceWrite')}</option>
          <option value="full-access">{t('spawnAgentPermissionFullAccess')}</option>
          {sandboxMode &&
          sandboxMode !== 'read-only' &&
          sandboxMode !== 'workspace-write' &&
          sandboxMode !== 'full-access' ? (
            <option value={sandboxMode}>{sandboxMode}</option>
          ) : null}
        </select>
      </label>

      {error && (
        <div className="gl-form-error" role="alert">
          {error}
        </div>
      )}
    </div>
  );
}

export function SpawnAgentModal() {
  const { tc } = useI18n();
  const t = useSliceT(SHELL_MESSAGES);
  const {
    identities,
    workerResources,
    spawnAgentModalOpen,
    spawnAgentOriginThreadId,
    closeSpawnAgentModal,
    completeSpawnAgentModal,
    spawnAgent,
  } = useStudio();

  const [workerAddress, setWorkerAddress] = useState('');
  const [name, setName] = useState('');
  const [model, setModel] = useState('');
  const [reasoningEffort, setReasoningEffort] = useState('');
  const [sandboxMode, setSandboxMode] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const wasOpenRef = useRef(false);

  useEffect(() => {
    if (!spawnAgentModalOpen) {
      wasOpenRef.current = false;
      return;
    }
    if (!wasOpenRef.current) {
      wasOpenRef.current = true;
      const firstWorker = workerResources[0];
      setWorkerAddress(firstWorker?.address ?? '');
      setName('');
      setModel(firstWorker?.defaultModel ?? '');
      setReasoningEffort('');
      setSandboxMode('');
      setSubmitting(false);
      setError(null);
      return;
    }
    const next = reconcileSpawnWorkerSelection(workerAddress, workerResources);
    if (next !== null) {
      setWorkerAddress(next.workerAddress);
      setModel((prev) => (prev.trim() ? prev : next.defaultModel));
    }
  }, [spawnAgentModalOpen, workerAddress, workerResources]);

  useEffect(() => {
    if (!spawnAgentModalOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        closeSpawnAgentModal();
      }
    };
    document.addEventListener('keydown', onKeyDown, true);
    return () => document.removeEventListener('keydown', onKeyDown, true);
  }, [spawnAgentModalOpen, closeSpawnAgentModal]);

  if (!spawnAgentModalOpen) return null;

  const handleSubmit = async () => {
    if (submitting || workerResources.length === 0) return;
    const worker = workerResources.find((w) => w.address === workerAddress);
    if (!worker) {
      setError(t('spawnAgentNoWorkers'));
      return;
    }

    const cleanName = name.trim();
    if (cleanName) {
      const dup = identities.some(
        (id) =>
          id.site === worker.site &&
          parseIdentityAddress(id.address).name.toLowerCase() === cleanName.toLowerCase(),
      );
      if (dup) {
        setError(t('spawnAgentNameHint'));
        return;
      }
    }

    const payload: SpawnAgentInput = {
      workerAddress,
      name: cleanName || undefined,
      model: model.trim() || undefined,
      reasoningEffort: reasoningEffort || undefined,
      sandboxMode: sandboxMode || undefined,
      originThreadId: spawnAgentOriginThreadId ?? undefined,
    };

    setSubmitting(true);
    setError(null);
    const res = await spawnAgent(payload);
    setSubmitting(false);
    if (res.error) {
      setError(res.error);
      return;
    }
    if (res.identity) {
      completeSpawnAgentModal(res.identity);
    } else {
      closeSpawnAgentModal();
    }
  };

  return (
    <div
      className="overlay center"
      style={{ zIndex: 70 }}
      role="dialog"
      aria-modal="true"
      aria-labelledby="spawnAgentModalTitle"
      onClick={(e) => {
        if (e.target === e.currentTarget) {
          closeSpawnAgentModal();
        }
      }}
    >
      <div className="modal" style={{ maxWidth: 480 }}>
        <div className="modal-head">
          <strong id="spawnAgentModalTitle">{t('spawnAgentModalTitle')}</strong>
          <button type="button" className="btn-sm" onClick={closeSpawnAgentModal}>
            {tc('close')}
          </button>
        </div>

        <div className="modal-body">
          <SpawnAgentFields
            workerAddress={workerAddress}
            onWorkerAddressChange={setWorkerAddress}
            name={name}
            onNameChange={setName}
            model={model}
            onModelChange={setModel}
            reasoningEffort={reasoningEffort}
            onReasoningEffortChange={setReasoningEffort}
            sandboxMode={sandboxMode}
            onSandboxModeChange={setSandboxMode}
            error={error}
          />

          <div className="gl-modal-footer-end">
            <button type="button" onClick={closeSpawnAgentModal}>
              {t('spawnAgentCancelBtn')}
            </button>
            <button
              type="button"
              className="btn-confirm"
              disabled={submitting || workerResources.length === 0}
              onClick={() => void handleSubmit()}
            >
              {t('spawnAgentSubmitBtn')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
