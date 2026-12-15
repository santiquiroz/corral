import { useEffect, useMemo, useState } from "react";
import { applyGpuHierarchy, getConfig, listGpuInventory, listGpuLocations, previewGpuHierarchy } from "../lib/api";
import { formatMb } from "../lib/format";
import type { GpuHierarchy, HierarchyMode, Mismatch, ResolvedGpu } from "../lib/types";

const MODE_OPTIONS: { mode: HierarchyMode; label: string }[] = [
  { mode: "allowed", label: "Permitidas: Ollama elige entre ellas según la memoria libre" },
  { mode: "first_only", label: "Solo la primera de la lista" },
  { mode: "spread", label: "Repartir siempre entre las permitidas" },
];

const PERSISTED = new Set(["OLLAMA_IGPU_ENABLE", "OLLAMA_VULKAN", "OLLAMA_LLM_LIBRARY", "OLLAMA_SCHED_SPREAD"]);

const emptyHierarchy = (): GpuHierarchy => ({
  mode: "allowed",
  new_discrete: "enabled",
  enforce_on_start: false,
  devices: [],
});

function statusLabel(status: ResolvedGpu["status"]): string | null {
  switch (status) {
    case "absent": return "Ausente";
    case "new": return "Nueva";
    case "ambiguous": return "Necesita confirmación";
    default: return null;
  }
}

function memoryLabel(gpu: ResolvedGpu): string {
  if (gpu.entry.kind === "integrated") {
    const shared = gpu.real_memory_mb === null ? "" : `, ${formatMb(gpu.real_memory_mb)} de la RAM`;
    return `memoria compartida (UMA)${shared}`;
  }
  return gpu.real_memory_mb === null ? "—" : `${formatMb(gpu.real_memory_mb)} de VRAM`;
}

function isPresent(gpu: ResolvedGpu): boolean {
  return gpu.status === "matched" || gpu.status === "moved" || gpu.status === "new";
}

function hierarchyFromResolved(resolved: ResolvedGpu[], previous: GpuHierarchy | null): GpuHierarchy {
  return {
    mode: previous?.mode ?? "allowed",
    new_discrete: previous?.new_discrete ?? "enabled",
    enforce_on_start: previous?.enforce_on_start ?? false,
    devices: resolved.map((gpu) => gpu.entry),
  };
}

function moveDevice(devices: ResolvedGpu[], index: number, delta: number): ResolvedGpu[] {
  const target = index + delta;
  if (target < 0 || target >= devices.length) return devices;
  const next = devices.slice();
  const [item] = next.splice(index, 1);
  next.splice(target, 0, item);
  return next;
}

function formatVar([name, value]: [string, string | null]): string {
  return value === null ? `${name} (borrar)` : `${name}=${value}`;
}

function restoreSavedDevices(gpus: ResolvedGpu[], hierarchy: GpuHierarchy | null): ResolvedGpu[] {
  if (!hierarchy) return gpus;
  const remaining = gpus.slice();
  const saved = hierarchy.devices.flatMap((entry) => {
    const index = remaining.findIndex((gpu) => gpu.entry.hwid === entry.hwid && gpu.entry.pci === entry.pci);
    if (index < 0) return [];
    const [gpu] = remaining.splice(index, 1);
    return [{ ...gpu, entry: { ...gpu.entry, enabled: entry.enabled } }];
  });
  return [...saved, ...remaining];
}

function GpuLocationConfirmation({ gpu, occupied, disabled, onConfirm }: {
  gpu: ResolvedGpu; occupied: (string | null)[]; disabled: boolean; onConfirm: (pci: string) => void;
}) {
  const [locations, setLocations] = useState<string[]>([]);
  const [selected, setSelected] = useState("");
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    listGpuLocations(gpu.entry.hwid)
      .then((values) => { if (!cancelled) setLocations(values); })
      .catch((reason) => { if (!cancelled) setError(String(reason)); });
    return () => { cancelled = true; };
  }, [gpu.entry.hwid]);
  const available = locations.filter((pci) => !occupied.includes(pci));
  const valid = available.includes(selected);
  return (
    <div className="row">
      <label>Ubicación PCI
        <select aria-label={`Ubicación PCI de ${gpu.entry.name}`} disabled={disabled} value={selected} onChange={(event) => setSelected(event.target.value)}>
          <option value="">Selecciona la ubicación de esta tarjeta</option>
          {available.map((pci) => <option key={pci} value={pci}>{pci}</option>)}
        </select>
      </label>
      <button type="button" disabled={disabled || !valid} onClick={() => { if (valid) onConfirm(selected); }}>Confirmar ubicación</button>
      {error && <span role="status">{error}</span>}
    </div>
  );
}

export default function GpuSettings({ hierarchy, onApplied, onBusy, disabled }: {
  hierarchy: GpuHierarchy | null; onApplied: (hierarchy: GpuHierarchy) => void;
  onBusy: (busy: boolean) => void; disabled: boolean;
}) {
  const [resolved, setResolved] = useState<ResolvedGpu[]>([]);
  const [draft, setDraft] = useState<GpuHierarchy>(hierarchy ?? emptyHierarchy());
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [preview, setPreview] = useState<[string, string | null][]>([]);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [mismatches, setMismatches] = useState<Mismatch[] | null>(null);
  const [draggedIndex, setDraggedIndex] = useState<number | null>(null);

  useEffect(() => {
    let cancelled = false;
    listGpuInventory()
      .then(async (gpus) => {
        const saved = hierarchy ?? (await getConfig()).gpu_hierarchy;
        if (cancelled) return;
        const restored = restoreSavedDevices(gpus, saved);
        setResolved(restored);
        setDraft(hierarchyFromResolved(restored, saved));
        if (!hierarchy && saved) onApplied(saved);
      })
      .catch((error) => { if (!cancelled) setMessage(String(error)); });
    return () => { cancelled = true; };
  }, [hierarchy]);

  useEffect(() => {
    if (resolved.length === 0) return;
    const next = hierarchyFromResolved(resolved, draft);
    let cancelled = false;
    previewGpuHierarchy(next)
      .then((vars) => { if (!cancelled) { setPreview(vars); setPreviewError(null); } })
      .catch((error) => { if (!cancelled) { setPreview([]); setPreviewError(String(error)); } });
    return () => { cancelled = true; };
  }, [resolved, draft]);

  const hasMarkedPresent = useMemo(
    () => resolved.some((gpu, index) => (draft.devices[index]?.enabled ?? gpu.entry.enabled) && isPresent(gpu)),
    [resolved, draft.devices],
  );

  const integratedEnabled = draft.devices.some((device, index) => device.enabled && (resolved[index]?.entry.kind ?? device.kind) === "integrated");

  function updateDevices(nextResolved: ResolvedGpu[]) {
    setResolved(nextResolved);
    setDraft((current) => ({ ...current, devices: nextResolved.map((gpu) => gpu.entry) }));
    setConfirm(false);
    setMismatches(null);
  }

  function setEnabled(index: number, enabled: boolean) {
    updateDevices(resolved.map((gpu, i) => i === index ? { ...gpu, entry: { ...gpu.entry, enabled } } : gpu));
  }

  function confirmLocation(index: number, pci: string) {
    updateDevices(resolved.map((gpu, i) => i === index ? { ...gpu, entry: { ...gpu.entry, pci }, status: "matched" } : gpu));
  }

  function excludeIntegrated() {
    updateDevices(resolved.map((gpu) => gpu.entry.kind === "integrated" ? { ...gpu, entry: { ...gpu.entry, enabled: false } } : gpu));
  }

  function dropDevice(target: number) {
    if (draggedIndex === null) return;
    updateDevices(moveDevice(resolved, draggedIndex, target - draggedIndex));
    setDraggedIndex(null);
  }

  function useModeWithoutIndices() {
    updateDevices(resolved.map((gpu) => gpu.entry.kind === "discrete" ? { ...gpu, entry: { ...gpu.entry, enabled: true } } : gpu));
    setDraft((current) => ({ ...current, mode: "allowed" }));
  }

  async function apply() {
    setBusy(true);
    onBusy(true);
    setMessage(null);
    setMismatches(null);
    const next = hierarchyFromResolved(resolved, draft);
    try {
      const result = await applyGpuHierarchy(next);
      onApplied(next);
      setMismatches(result);
      setMessage(result.length === 0 ? "Jerarquía de GPUs aplicada." : "Jerarquía aplicada con diferencias en el descubrimiento.");
    } catch (error) {
      await refreshSaved(String(error));
    } finally {
      setBusy(false);
      onBusy(false);
      setConfirm(false);
    }
  }

  async function refreshSaved(applyError: string) {
    try {
      const saved = await getConfig();
      if (saved.gpu_hierarchy) {
        const restored = restoreSavedDevices(resolved, saved.gpu_hierarchy);
        setResolved(restored);
        setDraft(hierarchyFromResolved(restored, saved.gpu_hierarchy));
        onApplied(saved.gpu_hierarchy);
      }
      setMessage(applyError);
    } catch (error) {
      setMessage(`${applyError}; ${String(error)}`);
    }
  }

  const persisted = preview.filter(([name]) => PERSISTED.has(name));
  const childOnly = preview.filter(([name]) => !PERSISTED.has(name));
  const expectedVisible = resolved.filter((gpu) => gpu.entry.enabled && isPresent(gpu));
  const verifiedDevices = draft.mode === "first_only" ? expectedVisible.slice(0, 1) : expectedVisible;

  return (
    <section aria-label="GPUs para Ollama">
      <h2>GPUs para Ollama</h2>
      <ul className="gpu-hierarchy">
        {resolved.map((gpu, index) => {
          const enabled = draft.devices[index]?.enabled ?? gpu.entry.enabled;
          const status = statusLabel(gpu.status);
          return (
            <li key={`${gpu.entry.hwid}:${gpu.entry.pci ?? index}`} className="gpu-hierarchy-row"
              onDragOver={(event) => { if (!busy && !disabled) event.preventDefault(); }}
              onDrop={() => { if (!busy && !disabled) dropDevice(index); }}>
              <div className="row">
                <span className="gpu-drag-handle" aria-label={`Arrastrar ${gpu.entry.name}`} draggable={!busy && !disabled}
                  onDragStart={() => setDraggedIndex(index)} onDragEnd={() => setDraggedIndex(null)}>⠿</span>
                <button type="button" className="btn-sm" aria-label="Subir" disabled={busy || disabled || index === 0} onClick={() => updateDevices(moveDevice(resolved, index, -1))}>↑</button>
                <button type="button" className="btn-sm" aria-label="Bajar" disabled={busy || disabled || index === resolved.length - 1} onClick={() => updateDevices(moveDevice(resolved, index, 1))}>↓</button>
                <label className="row">
                  <input type="checkbox" aria-label={`Usar ${gpu.entry.name}`} checked={enabled} disabled={busy || disabled} onChange={(event) => setEnabled(index, event.target.checked)} />
                  Usar
                </label>
                <strong>{gpu.entry.name}</strong>
                <span className="badge">{gpu.entry.kind === "integrated" ? "Integrada" : "Discreta"}</span>
                <span className="badge">{gpu.rocm_usable ? "ROCm" : "Vulkan"}</span>
                <span className="muted">{memoryLabel(gpu)}</span>
                {gpu.entry.pci && <span className="muted mono">PCI {gpu.entry.pci}</span>}
                {status && <span className="warning-tag" role="status"><span aria-hidden="true">⚠ </span>{status}</span>}
              </div>
              {gpu.status === "ambiguous" && <GpuLocationConfirmation
                gpu={gpu} disabled={busy || disabled}
                occupied={resolved.filter((other, otherIndex) => otherIndex !== index && other.entry.hwid === gpu.entry.hwid).map((other) => other.entry.pci)}
                onConfirm={(pci) => confirmLocation(index, pci)}
              />}
            </li>
          );
        })}
      </ul>
      <p className="muted">Ollama no sigue un orden: entre las GPUs permitidas usa la discreta con más memoria libre. El orden decide cuál se usa en «Solo la primera».</p>
      <p className="muted">Un modelo nunca se reparte entre ROCm y Vulkan: habilitar la integrada no suma memoria a la discreta, agrega otro destino más lento.</p>
      <fieldset disabled={busy || disabled}>
        <legend>Modo</legend>
        {MODE_OPTIONS.map((option) => (
          <label className="row" key={option.mode}>
            <input
              type="radio"
              name="gpu-hierarchy-mode"
              checked={draft.mode === option.mode}
              onChange={() => { setDraft((current) => ({ ...current, mode: option.mode })); setConfirm(false); setMismatches(null); }}
            />
            {option.label}
          </label>
        ))}
        <label className="row">
          <input
            type="checkbox"
            checked={draft.new_discrete === "enabled"}
            onChange={(event) => { setDraft((current) => ({ ...current, new_discrete: event.target.checked ? "enabled" : "disabled" })); setConfirm(false); }}
          />
          Usar automáticamente las GPUs discretas nuevas
        </label>
        <label className="row">
          <input
            type="checkbox"
            checked={draft.enforce_on_start}
            onChange={(event) => { setDraft((current) => ({ ...current, enforce_on_start: event.target.checked })); setConfirm(false); }}
          />
          Al iniciar Corral, reiniciar Ollama si arrancó sin esta lista
        </label>
      </fieldset>
      {integratedEnabled && (
        <div className="notice" role="status">
          <p>Con la integrada habilitada, un modelo que no quepa en la discreta puede cargarse entero en la integrada, que es mucho más lenta.</p>
          <button type="button" className="btn-sm" disabled={busy || disabled} onClick={excludeIntegrated}>Excluir la integrada</button>
        </div>
      )}
      <details open={previewOpen} onToggle={(event) => setPreviewOpen((event.target as HTMLDetailsElement).open)}>
        <summary>Variables que se aplicarán</summary>
        <h3>Guardadas en tu usuario (también para un Ollama iniciado fuera de Corral)</h3>
        <ul>{persisted.map((entry) => <li key={entry[0]} className="mono">{formatVar(entry)}</li>)}</ul>
        <h3>Solo para el Ollama que lanza Corral</h3>
        <ul>{childOnly.length === 0 ? <li className="muted">Ninguna variable con índices</li> : childOnly.map((entry) => <li key={entry[0]} className="mono">{formatVar(entry)}</li>)}</ul>
      </details>
      {previewError && <p className="notice" role="status">{previewError}</p>}
      <p className="muted">Ollama se reiniciará; claude-mem conserva su cola</p>
      <button disabled={busy || disabled || !hasMarkedPresent || previewError !== null} onClick={confirm ? apply : () => setConfirm(true)}>
        {busy ? "Reiniciando…" : confirm ? "Confirmar y reiniciar Ollama" : "Aplicar y reiniciar Ollama"}
      </button>
      {mismatches && (
        <div aria-label="Ollama ve">
          <h3>Ollama ve:</h3>
          <ul>
            {verifiedDevices.map((gpu, index) => {
              const mismatch = mismatches.find((item) => item.gpu === gpu.entry.name);
              return <li key={`${gpu.entry.hwid}:${gpu.entry.pci ?? index}`}>{mismatch ? "✗" : "✓"} {gpu.entry.name}</li>;
            })}
            {mismatches.filter((item) => item.expected === "excluida").map((item) => (
              <li key={`extra-${item.gpu}`}>✗ {item.gpu} (de más)</li>
            ))}
          </ul>
          {mismatches.length > 0 && <button type="button" disabled={busy || disabled} onClick={useModeWithoutIndices}>Usar el modo sin índices</button>}
        </div>
      )}
      {message && <p className="notice" role="status">{message}</p>}
      <p className="muted">Esto solo decide qué GPUs usa Ollama. Para juegos y apps, usa Cambiavía.</p>
    </section>
  );
}
