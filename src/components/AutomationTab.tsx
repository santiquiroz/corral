import { useCallback, useEffect, useState } from "react";
import { getConfig, listJournalGroups, saveConfig, undoJournalGroup } from "../lib/api";
import type { Config, EnginesConfig, JournalGroup, Snapshot, YieldConfig } from "../lib/types";
import { withEngineDefaults } from "./MotoresTab";

export const DEFAULT_YIELD: YieldConfig = {
  enabled: false, action: "unload", confirm_polls: 2, clear_holdoff_secs: 30, drain_timeout_secs: 10,
  claude_mem: { guard_fallback: true },
};

const ACTIONS: { value: YieldConfig["action"]; label: string }[] = [
  { value: "unload", label: "Descargar el modelo (recomendado)" },
  { value: "unload_then_pause", label: "Descargar y, si no basta, pausar Ollama" },
  { value: "pause", label: "Pausar Ollama" },
];

type NumberKey = "clear_holdoff_secs" | "drain_timeout_secs" | "confirm_polls";
const NUMBER_FIELDS: { key: NumberKey; label: string; min: number }[] = [
  { key: "clear_holdoff_secs", label: "Espera tras cerrar el juego (s)", min: 0 },
  { key: "drain_timeout_secs", label: "Espera a que termine una generación (s)", min: 0 },
  { key: "confirm_polls", label: "Lecturas para confirmar un juego", min: 1 },
];

const ACTION_LABELS: Record<string, string> = { unload: "Descarga", pause: "Pausa" };
const STATE_LABELS: Record<JournalGroup["state"], string> = { pending: "Activa", committed: "Recuperada", undone: "Deshecha" };
const PHASE_LABELS: Record<Snapshot["arbiter"]["phase"], string> = {
  idle: "Vigilando", draining: "Esperando a que termine una generación", unloading: "Descargando el modelo",
  yielded: "GPU cedida al juego", holdoff: "Juego cerrado, recarga en espera",
};

function formatTime(ts: number) {
  return new Date(ts).toLocaleString("es", { dateStyle: "short", timeStyle: "short" });
}

export default function AutomationTab({ snapshot }: { snapshot: Snapshot | null }) {
  const [config, setConfig] = useState<Config | null>(null);
  const [journal, setJournal] = useState<JournalGroup[]>([]);
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [undoing, setUndoing] = useState<string | null>(null);

  const refreshJournal = useCallback(() => listJournalGroups().then(setJournal).catch((e) => setMessage(String(e))), []);

  useEffect(() => {
    getConfig().then(setConfig).catch((e) => setMessage(String(e)));
  }, []);

  // El journal se relee al abrir y cada vez que el árbitro cambia de fase o de grupo.
  const arbiterKey = `${snapshot?.arbiter?.phase ?? ""}:${snapshot?.arbiter?.group ?? ""}`;
  useEffect(() => {
    void refreshJournal();
  }, [arbiterKey, refreshJournal]);

  if (!config) return <p className="muted">{message ?? "Cargando automatización…"}</p>;

  const yieldCfg: YieldConfig = { ...DEFAULT_YIELD, ...config.yield, claude_mem: { ...DEFAULT_YIELD.claude_mem, ...config.yield?.claude_mem } };
  const engines: EnginesConfig = withEngineDefaults(config.engines);
  const activeModel = engines.active_model;
  const setYield = (patch: Partial<YieldConfig>) => setConfig({ ...config, yield: { ...yieldCfg, ...patch } });

  async function save() {
    setBusy(true);
    try {
      await saveConfig(config!);
      setMessage("Guardado.");
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function undo(id: string) {
    setUndoing(id);
    try {
      await undoJournalGroup(id);
      await refreshJournal();
    } catch (error) {
      setMessage(String(error));
    } finally {
      setUndoing(null);
    }
  }

  const arbiter = snapshot?.arbiter;

  return (
    <div className="tab automation">
      <h2>Liberar la GPU para juegos</h2>
      <label className="row">
        <input type="checkbox" aria-label="Liberar la GPU automáticamente" checked={yieldCfg.enabled} onChange={(e) => setYield({ enabled: e.target.checked })} />
        <span>Liberar la GPU automáticamente cuando un juego use la GPU del modelo</span>
      </label>
      {!yieldCfg.enabled && <p className="muted">Apagado: Corral detecta los juegos y los muestra, pero no toca el modelo. Recomendado encenderlo.</p>}
      {arbiter && <p className="muted" role="status" aria-label="Estado del árbitro">
        {PHASE_LABELS[arbiter.phase]}{arbiter.game ? ` · ${arbiter.game}` : ""}{arbiter.suppressed ? ` · en pausa hasta que ${arbiter.suppressed} cambie` : ""}
      </p>}
      <label className="row">Al detectar un juego
        <select aria-label="Al detectar un juego" value={yieldCfg.action} onChange={(e) => setYield({ action: e.target.value as YieldConfig["action"] })}>
          {ACTIONS.map((a) => <option key={a.value} value={a.value}>{a.label}</option>)}
        </select>
      </label>
      {NUMBER_FIELDS.map((f) => (
        <label className="row" key={f.key}>{f.label}
          <input type="number" min={f.min} aria-label={f.label} value={yieldCfg[f.key]} onChange={(e) => setYield({ [f.key]: Number(e.target.value) } as Partial<YieldConfig>)} />
        </label>
      ))}
      <label className="row">
        <input type="checkbox" aria-label="Apagar el respaldo de pago de claude-mem mientras el modelo está fuera" checked={yieldCfg.claude_mem.guard_fallback}
          onChange={(e) => setYield({ claude_mem: { guard_fallback: e.target.checked } })} />
        <span>Apagar el respaldo de pago de claude-mem mientras el modelo está fuera</span>
      </label>
      <label className="row">Modelo a recargar (vacío = los que estaban cargados)
        <input type="text" aria-label="Modelo a recargar" value={activeModel} placeholder="qwen3.5-mem:latest"
          onChange={(e) => setConfig({ ...config, engines: { ...engines, active_model: e.target.value } })} />
      </label>
      <div className="row">
        <button className="primary" disabled={busy} onClick={save}>{busy ? "Guardando…" : "Guardar"}</button>
        {message && <span role="status">{message}</span>}
      </div>

      <h2>Registro de acciones</h2>
      {journal.length === 0 ? <p className="muted">Todavía no hay acciones automáticas.</p> : (
        <table aria-label="Registro de acciones">
          <thead><tr><th>Cuándo</th><th>Acción</th><th>Motivo</th><th>GPU</th><th>Estado</th><th>Acciones</th></tr></thead>
          <tbody>
            {journal.map((group) => (
              <tr key={group.id}>
                <td className="mono">{formatTime(group.ts_ms)}</td>
                <td>{ACTION_LABELS[group.action] ?? group.action}{group.models.length ? ` · ${group.models.join(", ")}` : ""}</td>
                <td>{group.reason}</td>
                <td>{group.gpu ?? "—"}</td>
                <td>{STATE_LABELS[group.state]}</td>
                <td>{group.state === "pending" && (
                  <button aria-label={`Deshacer ${group.reason}`} disabled={undoing !== null} onClick={() => undo(group.id)}>
                    {undoing === group.id ? "Deshaciendo…" : "Deshacer"}
                  </button>
                )}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}
