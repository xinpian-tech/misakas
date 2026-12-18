import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it, vi } from 'vitest';
import { StudioContext, type StudioContextValue } from '../../api/studioContext';
import { I18nProvider } from '../../i18n';
import type { WorkerResource } from '../../types/models';
import {
  SpawnAgentFields,
  SpawnAgentModal,
  reconcileSpawnWorkerSelection,
  resolveModelOnWorkerChange,
} from './SpawnAgentModal';

const AGY_WORKER: WorkerResource = {
  id: 'worker-agy',
  address: 'agy@local',
  name: 'agy',
  site: 'local',
  harness: 'agy',
  status: 'online',
  description: 'Local agy worker (running)',
  owners: [],
  sharable: true,
};

const CODEX_WORKER: WorkerResource = {
  id: 'worker-codex',
  address: 'codex@local',
  name: 'codex',
  site: 'local',
  harness: 'codex',
  status: 'online',
  description: 'Local codex worker (running)',
  owners: [],
  sharable: true,
};

function makeContext(overrides: Partial<StudioContextValue>): StudioContextValue {
  return {
    identities: [],
    workerResources: [AGY_WORKER, CODEX_WORKER],
    spawnAgentModalOpen: false,
    spawnAgentOriginThreadId: null,
    closeSpawnAgentModal: vi.fn(),
    completeSpawnAgentModal: vi.fn(),
    spawnAgent: vi.fn(),
    ...overrides,
  } as unknown as StudioContextValue;
}

describe('reconcileSpawnWorkerSelection', () => {
  it('preserves a non-first worker selection across workerResources refreshes', () => {
    const refreshed = [{ ...AGY_WORKER }, { ...CODEX_WORKER }];
    expect(reconcileSpawnWorkerSelection('codex@local', refreshed)).toBeNull();
  });

  it('falls back to the first worker when the selected worker disappears', () => {
    expect(
      reconcileSpawnWorkerSelection('codex@local', [
        { address: 'agy@local', defaultModel: 'gemini-default' },
      ]),
    ).toEqual({
      workerAddress: 'agy@local',
      defaultModel: 'gemini-default',
    });
  });

  it('selects the first worker once resources finish loading from empty', () => {
    expect(reconcileSpawnWorkerSelection('', [AGY_WORKER, CODEX_WORKER])).toEqual({
      workerAddress: 'agy@local',
      defaultModel: '',
    });
  });

  it('returns null when both selection and worker list remain empty', () => {
    expect(reconcileSpawnWorkerSelection('', [])).toBeNull();
  });
});

describe('resolveModelOnWorkerChange', () => {
  it('uses the next worker defaultModel when available', () => {
    expect(
      resolveModelOnWorkerChange(
        'gemini-default',
        { defaultModel: 'gemini-default' },
        { defaultModel: 'gpt-5.4' },
      ),
    ).toBe('gpt-5.4');
  });

  it('clears the previous worker defaultModel when switching to a worker without one', () => {
    expect(
      resolveModelOnWorkerChange(
        'gemini-default',
        { defaultModel: 'gemini-default' },
        { defaultModel: undefined },
      ),
    ).toBe('');
  });

  it('preserves a user-entered custom model when switching to a worker without a defaultModel', () => {
    expect(
      resolveModelOnWorkerChange(
        'custom-model',
        { defaultModel: 'gemini-default' },
        { defaultModel: undefined },
      ),
    ).toBeNull();
  });
});

describe('SpawnAgentModal & SpawnAgentFields rendering', () => {
  it('renders nothing when spawnAgentModalOpen is false', () => {
    const html = renderToStaticMarkup(
      <I18nProvider>
        <StudioContext.Provider value={makeContext({ spawnAgentModalOpen: false })}>
          <SpawnAgentModal />
        </StudioContext.Provider>
      </I18nProvider>,
    );
    expect(html).toBe('');
  });

  it('renders dialog above standard overlays and lists every worker option when open', () => {
    const html = renderToStaticMarkup(
      <I18nProvider>
        <StudioContext.Provider value={makeContext({ spawnAgentModalOpen: true })}>
          <SpawnAgentModal />
        </StudioContext.Provider>
      </I18nProvider>,
    );
    expect(html).toContain('role="dialog"');
    expect(html).toContain('z-index:70');
    expect(html).toContain('value="agy@local"');
    expect(html).toContain('value="codex@local"');
    expect(html).not.toContain('<select disabled=""');
  });

  it('renders the selected codex worker and respects workerReadOnly for edit mode', () => {
    const html = renderToStaticMarkup(
      <I18nProvider>
        <StudioContext.Provider value={makeContext({})}>
          <SpawnAgentFields
            workerAddress="codex@local"
            onWorkerAddressChange={vi.fn()}
            workerReadOnly
            name="codex-worker"
            onNameChange={vi.fn()}
            model=""
            onModelChange={vi.fn()}
            reasoningEffort=""
            onReasoningEffortChange={vi.fn()}
          />
        </StudioContext.Provider>
      </I18nProvider>,
    );
    expect(html).toContain('disabled=""');
    expect(html).toContain('value="codex@local" selected=""');
  });

  it('shows empty-worker warning when no worker resources are registered', () => {
    const html = renderToStaticMarkup(
      <I18nProvider>
        <StudioContext.Provider
          value={makeContext({ spawnAgentModalOpen: true, workerResources: [] })}
        >
          <SpawnAgentModal />
        </StudioContext.Provider>
      </I18nProvider>,
    );
    expect(html).toContain('gl-spawn-empty-warn');
  });
});
