import { useEffect, useState, type DragEvent } from 'react';
import { Cpu, Plus, Save, Trash2, Zap } from 'lucide-react';
import {
  getOllamaGpuPlacement,
  manageOllamaGpuWorker,
  putOllamaGpuPlacement,
  setOllamaModelResidency,
} from '@/lib/api';
import {
  canonicalOllamaModel,
  placementWorkerId,
  primaryRuntimeLabel,
  withModelPlacement,
} from '@/lib/gpuPlacement';
import type { OllamaGpuPlacement, OllamaGpuWorker, OllamaModelPlacement } from '@/types/api';

function workerEndpoint(id: string) {
  return `http://llamafarm-ollama-worker-${id.trim().toLowerCase().replace(/_/g, '-')}:11434`;
}

interface OllamaGpuPlacementPanelProps {
  models: string[];
  currentModel: string;
}

export default function OllamaGpuPlacementPanel({
  models,
  currentModel,
}: OllamaGpuPlacementPanelProps) {
  const [data, setData] = useState<OllamaGpuPlacement | null>(null);
  const [workers, setWorkers] = useState<OllamaGpuWorker[]>([]);
  const [placements, setPlacements] = useState<OllamaModelPlacement[]>([]);
  const [autoWorkers, setAutoWorkers] = useState(false);
  const [busy, setBusy] = useState('');
  const [message, setMessage] = useState('');

  const refresh = async () => {
    const next = await getOllamaGpuPlacement();
    setData(next);
    setWorkers(next.workers);
    setPlacements(next.placements);
    setAutoWorkers(next.auto_workers ?? false);
  };

  useEffect(() => {
    void refresh().catch((error: unknown) => setMessage(error instanceof Error ? error.message : 'GPU placement unavailable'));
  }, []);

  const addWorker = () => {
    let number = workers.length + 1;
    while (workers.some((worker) => worker.id === `gpu${number}`)) number += 1;
    const id = `gpu${number}`;
    const managed = data?.managed_workers_supported !== false;
    setWorkers([
      ...workers,
      {
        id,
        label: managed ? `GPU pool ${number}` : `External runtime ${number}`,
        endpoint: managed ? workerEndpoint(id) : '',
        gpu_ids: [],
        spread: false,
        cpu_only: false,
        managed,
      },
    ]);
  };

  const updateWorker = (index: number, patch: Partial<OllamaGpuWorker>) => {
    setWorkers(workers.map((worker, current) => current === index ? { ...worker, ...patch } : worker));
  };

  const renameWorker = (index: number, id: string) => {
    const previousId = workers[index]?.id;
    const worker = workers[index];
    if (!previousId || !worker) return;
    updateWorker(index, {
      id,
      endpoint: worker.managed ? workerEndpoint(id) : worker.endpoint,
    });
    setPlacements(placements.map((placement) => (
      placement.worker_id === previousId ? { ...placement, worker_id: id } : placement
    )));
  };

  const isPrimaryGpu = (uuid: string, index: number) => {
    const binding = data?.primary_gpu_devices?.trim();
    return binding ? binding.split(',').some((item) => item.trim() === uuid || item.trim() === String(index)) : index === 0;
  };

  const gpuWorker = (current: OllamaGpuWorker[], uuid: string, index: number) => {
    const existing = current.find((worker) => worker.managed && !worker.cpu_only && worker.gpu_ids.length === 1 && worker.gpu_ids[0] === uuid);
    if (existing) return { workers: current, workerId: existing.id };
    let id = `auto-gpu-${index}`;
    let suffix = 2;
    while (current.some((worker) => worker.id === id)) id = `auto-gpu-${index}-${suffix++}`;
    return {
      workers: [...current, { id, label: `GPU ${index} model worker`, endpoint: workerEndpoint(id), gpu_ids: [uuid], spread: false, cpu_only: false, managed: true }],
      workerId: id,
    };
  };

  const pinOnGpu = async (uuid: string, index: number) => {
    if (!currentModel) return;
    setBusy(`pin:${uuid}`); setMessage('');
    try {
      if (isPrimaryGpu(uuid, index)) {
        await setOllamaModelResidency(currentModel, null, 'load');
      } else {
        const next = gpuWorker(workers, uuid, index);
        if (next.workers !== workers) await putOllamaGpuPlacement({ workers: next.workers, placements, auto_workers: autoWorkers });
        const worker = next.workers.find((item) => item.id === next.workerId);
        if (worker && !worker.reachable) await manageOllamaGpuWorker(next.workerId, 'reconcile');
        await setOllamaModelResidency(currentModel, next.workerId, 'load');
      }
      setMessage(`${currentModel} loaded on GPU ${index}.`);
      await refresh();
    } catch (error) { setMessage(error instanceof Error ? error.message : 'Could not load model copy'); }
    finally { setBusy(''); }
  };

  const save = async () => {
    setBusy('save'); setMessage('');
    try {
      let nextWorkers = workers;
      if (autoWorkers && data) {
        for (const gpu of data.gpus) {
          if (isPrimaryGpu(gpu.uuid, gpu.index)) continue;
          nextWorkers = gpuWorker(nextWorkers, gpu.uuid, gpu.index).workers;
        }
      }
      await putOllamaGpuPlacement({ workers: nextWorkers, placements: placements.filter((item) => item.model && item.worker_id), auto_workers: autoWorkers });
      for (const worker of nextWorkers) {
        const shouldStart = worker.managed && !worker.reachable && (autoWorkers || placements.some((item) => item.worker_id === worker.id));
        if (!shouldStart) continue;
        await manageOllamaGpuWorker(worker.id, 'reconcile');
        const modelsToLoad = placements.filter((item) => item.worker_id === worker.id).map((item) => item.model);
        for (const model of modelsToLoad) await setOllamaModelResidency(model, worker.id, 'load');
      }
      setMessage(autoWorkers ? 'Automatic workers enabled. They will use a free GPU for overlapping requests.' : 'Runtime definitions and model routes applied live.');
      await refresh();
    } catch (error) { setMessage(error instanceof Error ? error.message : 'Save failed'); }
    finally { setBusy(''); }
  };

  const savePreference = async (workerId: string) => {
    if (!currentModel || !data) return;
    setBusy(`preference:${currentModel}`); setMessage('');
    const nextPlacements = withModelPlacement(placements, currentModel, workerId);
    try {
      await putOllamaGpuPlacement({ workers, placements: nextPlacements, auto_workers: autoWorkers });
      const selectedWorker = workers.find((worker) => worker.id === workerId);
      setMessage(
        `${currentModel} now prefers ${selectedWorker?.label || selectedWorker?.id || primaryRuntimeLabel(data.gpus, data.primary_gpu_devices)}.`,
      );
      await refresh();
    } catch (error) {
      setMessage(error instanceof Error ? error.message : 'Runtime preference could not be saved');
    } finally {
      setBusy('');
    }
  };

  const workerAction = async (worker: OllamaGpuWorker, action: 'reconcile' | 'remove') => {
    setBusy(`${action}:${worker.id}`); setMessage('');
    try { await manageOllamaGpuWorker(worker.id, action); setMessage(`${worker.label || worker.id} ${action === 'remove' ? 'removed' : 'started'}.`); await refresh(); }
    catch (error) { setMessage(error instanceof Error ? error.message : 'Worker action failed'); }
    finally { setBusy(''); }
  };

  const residency = async (model: string, workerId: string, action: 'load' | 'unload') => {
    setBusy(`${action}:${model}`); setMessage('');
    try { await setOllamaModelResidency(model, workerId || null, action); setMessage(`${model} ${action === 'load' ? 'loaded and pinned' : 'unloaded'}.`); await refresh(); }
    catch (error) { setMessage(error instanceof Error ? error.message : 'Model action failed'); }
    finally { setBusy(''); }
  };

  const primaryLabel = primaryRuntimeLabel(data?.gpus ?? [], data?.primary_gpu_devices);
  const currentWorkerId = placementWorkerId(data?.placements ?? placements, currentModel);
  const missingCurrentWorker = currentWorkerId
    && !workers.some((worker) => worker.id === currentWorkerId);
  const routableModels = currentModel
    && !models.some((model) => canonicalOllamaModel(model) === canonicalOllamaModel(currentModel))
    ? [currentModel, ...models]
    : models;
  const routeDroppedModel = (event: DragEvent<HTMLElement>, workerId: string) => {
    event.preventDefault();
    const model = event.dataTransfer.getData('text/plain');
    if (!routableModels.includes(model)) return;
    setPlacements((current) => withModelPlacement(current, model, workerId));
    setMessage(`${model} route staged. Save to apply.`);
  };
  const routeDroppedModelToGpu = (event: DragEvent<HTMLElement>, uuid: string, index: number) => {
    event.preventDefault();
    const model = event.dataTransfer.getData('text/plain');
    if (!routableModels.includes(model)) return;
    if (isPrimaryGpu(uuid, index)) {
      setPlacements((current) => withModelPlacement(current, model, ''));
    } else {
      const next = gpuWorker(workers, uuid, index);
      setWorkers(next.workers);
      setPlacements((current) => withModelPlacement(current, model, next.workerId));
    }
    setMessage(`${model} assigned to GPU ${index}. Save GPU setup to apply.`);
  };
  const routeDroppedModelToCombined = (event: DragEvent<HTMLElement>) => {
    event.preventDefault();
    const model = event.dataTransfer.getData('text/plain');
    if (!data || data.gpus.length < 2 || !routableModels.includes(model)) return;
    const gpuIds = data.gpus.map((gpu) => gpu.uuid);
    const existing = workers.find((worker) => worker.managed && worker.spread && gpuIds.every((id) => worker.gpu_ids.includes(id)));
    let id = existing?.id ?? 'dual-gpu';
    if (!existing) {
      let suffix = 2;
      while (workers.some((worker) => worker.id === id)) id = `dual-gpu-${suffix++}`;
      setWorkers([...workers, { id, label: 'Combined GPU model worker', endpoint: workerEndpoint(id), gpu_ids: gpuIds, spread: true, cpu_only: false, managed: true }]);
    }
    setPlacements((current) => withModelPlacement(current, model, id));
    setMessage(`${model} assigned to the combined GPU worker. Save GPU setup to apply.`);
  };

  return (
    <section className="rounded-xl border border-gray-800 bg-gray-900 p-5">
      <div className="flex items-center gap-2">
        <Cpu className="h-5 w-5 text-violet-400" />
        <h3 className="font-semibold text-white">Runtime preference</h3>
      </div>
      <p className="mt-2 text-sm text-gray-400">
        Choose where the effective model runs. Primary stays the default until you select a configured runtime.
      </p>
      <div className="mt-4 grid gap-2 md:grid-cols-[minmax(0,1fr)_minmax(15rem,1fr)] md:items-center">
        <div className="min-w-0">
          <p className="text-xs uppercase tracking-wide text-gray-500">Effective model</p>
          <p className="mt-1 truncate text-sm font-medium text-white">{currentModel || 'No model selected'}</p>
        </div>
        <div>
          <label htmlFor="ollama-preferred-runtime" className="sr-only">Preferred runtime</label>
          <select
            id="ollama-preferred-runtime"
            value={currentWorkerId}
            onChange={(event) => void savePreference(event.target.value)}
            disabled={!data || !currentModel || !!busy}
            className="w-full rounded-lg border border-gray-700 bg-gray-950 px-3 py-2 text-sm text-gray-200 disabled:opacity-50"
          >
            <option value="">{primaryLabel}</option>
            {missingCurrentWorker && (
              <option value={currentWorkerId}>Unavailable runtime · {currentWorkerId}</option>
            )}
            {workers.map((worker) => (
              <option key={worker.id} value={worker.id}>
                {worker.label || worker.id}{worker.reachable ? ' · online' : ' · offline'}
              </option>
            ))}
          </select>
        </div>
      </div>
      <p className="mt-3 text-xs text-gray-500">
        Primary endpoint: {data?.primary_endpoint ?? 'loading…'} · GPU binding: {data?.primary_gpu_devices || 'automatic'}
      </p>
      {data && data.gpus.length > 1 && !data.primary_gpu_devices && (
        <p className="mt-2 text-xs text-amber-300">
          The bundled Ollama process can use every GPU. Set LLAMAFARM_OLLAMA_GPU_DEVICES to a GPU UUID before reserving another card for a worker or training.
        </p>
      )}

      <div className="mt-5 border-t border-gray-800 pt-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h4 className="text-sm font-medium text-white">GPU layout</h4>
            <p className="mt-1 text-xs text-gray-400">Drag a model onto a GPU to set its preferred route. Use Pin copy to keep the same model loaded on another GPU.</p>
          </div>
          <label className="flex items-center gap-2 text-sm text-gray-200">
            <input type="checkbox" checked={autoWorkers} onChange={(event) => setAutoWorkers(event.target.checked)} disabled={!!busy} />
            Auto add a model worker when GPU 0 is busy
          </label>
        </div>
        <p className="mt-2 text-xs text-gray-500">Automatic workers are off by default. Explicit model routes always take priority.</p>
        <div className="mt-3 flex flex-wrap gap-2">
          {routableModels.map((model) => (
            <span key={model} draggable onDragStart={(event) => event.dataTransfer.setData('text/plain', model)} className="cursor-grab rounded border border-gray-700 bg-gray-950 px-2 py-1 text-xs text-gray-200" title="Drag onto a GPU card">{model}</span>
          ))}
        </div>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          {data?.gpus.map((gpu) => {
            const gpuWorkers = workers.filter((worker) => worker.gpu_ids.includes(gpu.uuid));
            const loaded = [...new Set(gpuWorkers.flatMap((worker) => worker.loaded_models ?? []))];
            return (
              <div key={gpu.uuid} onDragOver={(event) => event.preventDefault()} onDrop={(event) => routeDroppedModelToGpu(event, gpu.uuid, gpu.index)} className="rounded-lg border border-dashed border-gray-600 bg-gray-950 p-4">
                <div className="flex items-start justify-between gap-2">
                  <div><p className="font-medium text-white">GPU {gpu.index} · {gpu.name}</p><p className="text-xs text-gray-500">{Math.round(gpu.memory_total_mb / 1024)} GB · {isPrimaryGpu(gpu.uuid, gpu.index) ? 'Primary at startup' : `${gpuWorkers.length} worker(s)`}</p></div>
                  <button type="button" disabled={!!busy || !currentModel} onClick={() => void pinOnGpu(gpu.uuid, gpu.index)} className="rounded border border-violet-600 px-2 py-1 text-xs text-violet-200 disabled:opacity-40">Pin copy</button>
                </div>
                <p className="mt-3 text-xs text-gray-400">{loaded.length ? `Loaded: ${loaded.join(', ')}` : 'Drop a model here or pin a copy.'}</p>
              </div>
            );
          })}
        </div>
        {data && data.gpus.length > 1 && (
          <div onDragOver={(event) => event.preventDefault()} onDrop={routeDroppedModelToCombined} className="mt-3 rounded-lg border border-dashed border-violet-700 bg-gray-950 p-4 text-sm text-gray-200">
            <p className="font-medium">Combined GPUs · larger models</p>
            <p className="mt-1 text-xs text-gray-400">Drop a model here to create a worker with all detected GPUs and Ollama spread enabled. Check actual GPU memory after loading; Ollama may keep a model that fits on one GPU there.</p>
          </div>
        )}
        <div className="mt-3 flex justify-end"><button type="button" disabled={!!busy} onClick={() => void save()} className="inline-flex items-center gap-2 rounded bg-blue-600 px-3 py-2 text-sm text-white disabled:opacity-40"><Save className="h-4 w-4" />Save GPU setup</button></div>
      </div>

      <details className="group mt-5 border-t border-gray-800 pt-4">
        <summary className="cursor-pointer select-none text-sm font-medium text-gray-300 hover:text-white">
          Advanced runtime pools and per-model routes
          <span className="ml-2 text-xs font-normal text-gray-500">
            {workers.length} configured
          </span>
        </summary>
        <div className="mt-4">
          <div
            className="rounded-lg border border-dashed border-gray-600 p-3 text-sm text-gray-300"
            onDragOver={(event) => event.preventDefault()}
            onDrop={(event) => routeDroppedModel(event, '')}
          >
            Drop a model here for {primaryLabel}.
          </div>
          <div className="flex flex-wrap items-start justify-between gap-3">
            <p className="max-w-3xl text-sm text-gray-400">
              A managed runtime binds a local GPU set. An external runtime can point to another Ollama-compatible endpoint.
            </p>
            <button type="button" onClick={addWorker} className="inline-flex items-center gap-2 rounded-lg border border-gray-700 px-3 py-2 text-sm text-gray-200 hover:bg-gray-800">
              <Plus className="h-4 w-4" />Add runtime
            </button>
          </div>
          <div className="mt-4 space-y-3">
            {workers.map((worker, index) => (
              <div key={worker.id} className="rounded-lg border border-gray-800 bg-gray-950 p-4" onDragOver={(event) => event.preventDefault()} onDrop={(event) => routeDroppedModel(event, worker.id)}>
                <p className="mb-2 text-xs text-gray-500">Drop a model here to assign it to this runtime.</p>
                <div className="grid gap-3 lg:grid-cols-[0.8fr_1fr_1.4fr_auto]">
                  <div>
                    <label htmlFor={`ollama-worker-id-${index}`} className="text-xs text-gray-500">Runtime ID</label>
                    <input id={`ollama-worker-id-${index}`} value={worker.id} onChange={(event) => renameWorker(index, event.target.value)} className="mt-1 w-full rounded border border-gray-700 bg-gray-900 px-2 py-2 text-sm text-white" />
                  </div>
                  <div>
                    <label htmlFor={`ollama-worker-label-${index}`} className="text-xs text-gray-500">Label</label>
                    <input id={`ollama-worker-label-${index}`} value={worker.label ?? ''} onChange={(event) => updateWorker(index, { label: event.target.value || null })} placeholder="Dedicated GPU runtime" className="mt-1 w-full rounded border border-gray-700 bg-gray-900 px-2 py-2 text-sm text-white" />
                  </div>
                  <div>
                    <label htmlFor={`ollama-worker-endpoint-${index}`} className="text-xs text-gray-500">Endpoint</label>
                    <input id={`ollama-worker-endpoint-${index}`} value={worker.endpoint} onChange={(event) => updateWorker(index, { endpoint: event.target.value })} disabled={worker.managed} placeholder="http://ollama-worker:11434" className="mt-1 w-full rounded border border-gray-700 bg-gray-900 px-2 py-2 text-sm text-white disabled:text-gray-500" />
                  </div>
                  <div className="flex items-end gap-2">
                    {worker.managed && (
                      <button type="button" disabled={!!busy} onClick={() => void workerAction(worker, 'reconcile')} className="rounded bg-violet-700 px-3 py-2 text-sm text-white disabled:opacity-40">Start / reconcile</button>
                    )}
                    {worker.reachable && worker.managed && (
                      <button type="button" disabled={!!busy} onClick={() => void workerAction(worker, 'remove')} className="rounded border border-gray-700 px-3 py-2 text-sm text-gray-300 disabled:opacity-40">Stop</button>
                    )}
                    <button type="button" title="Remove runtime definition" disabled={!!busy} onClick={() => { setWorkers(workers.filter((_, current) => current !== index)); setPlacements(placements.filter((placement) => placement.worker_id !== worker.id)); }} className="rounded border border-gray-700 p-2 text-gray-300 disabled:opacity-40"><Trash2 className="h-4 w-4" /></button>
                  </div>
                </div>
                <div className="mt-3 flex flex-wrap items-center gap-3">
                  <label className="text-xs text-gray-500" htmlFor={`ollama-worker-kind-${index}`}>Runtime type</label>
                  <select
                    id={`ollama-worker-kind-${index}`}
                    value={worker.managed ? 'managed' : 'external'}
                    onChange={(event) => {
                      const managed = event.target.value === 'managed';
                      updateWorker(index, managed
                        ? { managed: true, endpoint: workerEndpoint(worker.id) }
                        : { managed: false, endpoint: '', gpu_ids: [], spread: false, cpu_only: false });
                    }}
                    className="rounded border border-gray-700 bg-gray-900 px-2 py-1.5 text-sm text-gray-200"
                  >
                    <option value="managed" disabled={!data?.managed_workers_supported}>Managed local GPUs</option>
                    <option value="external">External Ollama-compatible runtime</option>
                  </select>
                  {worker.managed ? (
                    <>
                      <label className="flex items-center gap-2 text-sm text-gray-300">
                        <input type="checkbox" checked={worker.cpu_only ?? false} onChange={(event) => updateWorker(index, { cpu_only: event.target.checked, gpu_ids: event.target.checked ? [] : worker.gpu_ids, spread: event.target.checked ? false : worker.spread })} />
                        CPU only
                      </label>
                      {!worker.cpu_only && (
                        <>
                      {data?.gpus.map((gpu) => (
                        <label key={gpu.uuid} className="flex items-center gap-2 rounded border border-gray-800 px-3 py-2 text-sm text-gray-300">
                          <input type="checkbox" checked={worker.gpu_ids.includes(gpu.uuid)} onChange={(event) => updateWorker(index, { gpu_ids: event.target.checked ? [...worker.gpu_ids, gpu.uuid] : worker.gpu_ids.filter((id) => id !== gpu.uuid) })} />
                          <span>GPU {gpu.index}: {gpu.name} ({Math.round(gpu.memory_total_mb / 1024)} GB)</span>
                        </label>
                      ))}
                      <label className="flex items-center gap-2 text-sm text-gray-300">
                        <input type="checkbox" checked={worker.spread} onChange={(event) => updateWorker(index, { spread: event.target.checked })} />
                        Spread across selected GPUs
                      </label>
                        </>
                      )}
                    </>
                  ) : (
                    <span className="text-xs text-gray-500">The external Ollama-compatible service owns its GPU allocation.</span>
                  )}
                  <span className={worker.reachable ? 'text-sm text-emerald-400' : 'text-sm text-gray-500'}>
                    {worker.reachable ? `Online · ${worker.loaded_models?.length ?? 0} loaded` : 'Offline'}
                  </span>
                </div>
              </div>
            ))}
          </div>

          <div className="mt-5">
            <h4 className="text-sm font-medium text-white">Per-model routes and residency</h4>
            <div className="mt-2 space-y-2">
              {routableModels.map((model) => {
                const workerId = placementWorkerId(placements, model);
                return (
                  <div key={model} className="grid items-center gap-2 rounded-lg border border-gray-800 px-3 py-2 md:grid-cols-[1fr_1fr_auto]">
                    <span className="cursor-grab break-all text-sm text-gray-200" draggable onDragStart={(event) => event.dataTransfer.setData('text/plain', model)} title="Drag to a runtime above">{model}</span>
                    <select value={workerId} onChange={(event) => setPlacements(withModelPlacement(placements, model, event.target.value))} className="rounded border border-gray-700 bg-gray-950 px-2 py-2 text-sm text-gray-200">
                      <option value="">{primaryLabel}</option>
                      {workers.map((worker) => <option key={worker.id} value={worker.id}>{worker.label || worker.id}</option>)}
                    </select>
                    <div className="flex gap-2">
                      <button type="button" disabled={!!busy} onClick={() => void residency(model, workerId, 'load')} className="inline-flex items-center gap-1 rounded bg-emerald-700 px-2 py-2 text-xs text-white disabled:opacity-40"><Zap className="h-3 w-3" />Load + pin</button>
                      <button type="button" disabled={!!busy} onClick={() => void residency(model, workerId, 'unload')} className="rounded border border-gray-700 px-2 py-2 text-xs text-gray-300 disabled:opacity-40">Unload</button>
                    </div>
                  </div>
                );
              })}
            </div>
          </div>
          <div className="mt-4 flex items-center justify-end">
            <button type="button" disabled={!!busy} onClick={() => void save()} className="inline-flex items-center gap-2 rounded-lg bg-blue-600 px-4 py-2 text-sm text-white disabled:opacity-40"><Save className="h-4 w-4" />{busy === 'save' ? 'Saving…' : 'Save advanced settings'}</button>
          </div>
        </div>
      </details>
      <p aria-live="polite" className="mt-4 text-sm text-gray-400">{message || data?.note}</p>
    </section>
  );
}
