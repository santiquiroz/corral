import { useCallback, useEffect, useState } from "react";
import { engineStatus, getConfig, saveConfig, switchEngine } from "../lib/api";
import type { Config, EngineKind, EnginesConfig, EngineStatusView } from "../lib/types";

export const DEFAULT_ENGINES: EnginesConfig = {
  active: "ollama",
  active_model: "",
  llama: { binary_path: "", model_path: "", split_mode: "layer", tensor_split: "" },
  strata: { bridge: "", profile: "" },
};

export function withEngineDefaults(partial?: Partial<EnginesConfig> | null): EnginesConfig {
  return {
    ...DEFAULT_ENGINES,
    ...partial,
    llama: { ...DEFAULT_ENGINES.llama, ...partial?.llama },
    strata: { ...DEFAULT_ENGINES.strata, ...partial?.strata },
  };
}

const ENGINE_CARDS: { kind: EngineKind; title: string; description: string }[] = [
  { kind: "ollama", title: "Ollama", description: "El motor habitual: descarga y recarga modelos en caliente por API." },
  { kind: "llama", title: "llama-server", description: "Sirve un GGUF en el mismo puerto, publicado como --alias del modelo activo." },
  { kind: "strata", title: "Strata", description: "Arranca un perfil guardado de Strata por su puente de gestión (JSON por stdin/stdout)." },
];

const SPLIT_MODES = ["layer", "row", "tensor"];

type Availability = { label: string; available: boolean; pill: string };

function availability(kind: EngineKind, engines: EnginesConfig, status: EngineStatusView | null): Availability {
  if (status?.kind === kind || engines.active === kind) {
    return status?.running
      ? { label: "Activo", available: true, pill: "pill-running" }
      : { label: "Activo (detenido)", available: true, pill: "pill-paused" };
  }
  if (kind === "llama" && !engines.llama.model_path.trim()) {
    return { label: "No disponible: falta el modelo GGUF (engines.llama.model_path)", available: false, pill: "pill-down" };
  }
  if (kind === "strata" && !engines.strata.bridge.trim()) {
    return { label: "No disponible: falta el puente de Strata (engines.strata.bridge)", available: false, pill: "pill-down" };
  }
  if (kind === "strata" && !engines.strata.profile.trim()) {
    return { label: "No disponible: falta el perfil de Strata (engines.strata.profile)", available: false, pill: "pill-down" };
  }
  return { label: "En espera", available: true, pill: "pill-paused" };
}

export default function MotoresTab() {
  const [config, setConfig] = useState<Config | null>(null);
  const [status, setStatus] = useState<EngineStatusView | null>(null);
  const [confirming, setConfirming] = useState<EngineKind | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    const [nextConfig, nextStatus] = await Promise.all([getConfig(), engineStatus()]);
    setConfig(nextConfig);
    setStatus(nextStatus);
  }, []);

  useEffect(() => {
    refresh().catch((error) => setMessage(String(error)));
  }, [refresh]);

  if (!config) return <p className="muted">{message ?? "Cargando motores…"}</p>;

  const engines = withEngineDefaults(config.engines);
  const setEngines = (patch: Partial<EnginesConfig>) =>
    setConfig({ ...config, engines: { ...engines, ...patch } });
  const setLlama = (patch: Partial<EnginesConfig["llama"]>) =>
    setConfig({ ...config, engines: { ...engines, llama: { ...engines.llama, ...patch } } });
  const setStrata = (patch: Partial<EnginesConfig["strata"]>) =>
    setConfig({ ...config, engines: { ...engines, strata: { ...engines.strata, ...patch } } });

  async function changeEngine(kind: EngineKind) {
    setBusy(true);
    try {
      await switchEngine(kind);
      setConfirming(null);
      await refresh();
      setMessage("Motor cambiado.");
    } catch (error) {
      setConfirming(null);
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    setBusy(true);
    try {
      await saveConfig({ ...config!, engines });
      setMessage("Guardado.");
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="tab motores">
      <h2>Motor activo</h2>
      <div className="gpus">
        {ENGINE_CARDS.map((card) => {
          const state = availability(card.kind, engines, status);
          const isActive = engines.active === card.kind || status?.kind === card.kind;
          return (
            <section className="gpu engine-card" key={card.kind} aria-label={card.title}>
              <div className="gpu-head">
                <h3>{card.title}</h3>
                <span className={`pill ${state.pill}`}>{state.label}</span>
              </div>
              <p className="muted">{card.description}</p>
              {isActive && status?.models.length ? <p className="muted">Modelo: {status.models.join(", ")}</p> : null}
              {confirming === card.kind ? (
                <div className="row">
                  <span>¿Cambiar a {card.title}? El motor actual se detiene y el nuevo arranca en el mismo puerto.</span>
                  <button className="btn-danger-confirm" disabled={busy} onClick={() => changeEngine(card.kind)}>
                    Confirmar cambio
                  </button>
                  <button disabled={busy} onClick={() => setConfirming(null)}>Cancelar</button>
                </div>
              ) : (
                <button disabled={isActive || !state.available || busy} onClick={() => setConfirming(card.kind)}>
                  Usar este motor
                </button>
              )}
            </section>
          );
        })}
      </div>

      <h2>Configuración por motor</h2>
      <label className="row">Modelo activo (alias en llama-server)
        <input type="text" aria-label="Modelo activo" value={engines.active_model} placeholder="qwen3.5-mem:latest"
          onChange={(e) => setEngines({ active_model: e.target.value })} />
      </label>
      <label className="row">Ruta del modelo GGUF (llama-server)
        <input type="text" aria-label="Ruta del modelo GGUF" value={engines.llama.model_path} placeholder="C:\\modelos\\modelo.gguf"
          onChange={(e) => setLlama({ model_path: e.target.value })} />
      </label>
      <label className="row">Ruta de llama-server (vacío = junto a Ollama o en PATH)
        <input type="text" aria-label="Ruta de llama-server" value={engines.llama.binary_path}
          onChange={(e) => setLlama({ binary_path: e.target.value })} />
      </label>
      <label className="row">Modo de reparto (llama-server)
        <select aria-label="Modo de reparto llama" value={engines.llama.split_mode}
          onChange={(e) => setLlama({ split_mode: e.target.value })}>
          {SPLIT_MODES.map((mode) => <option key={mode} value={mode}>{mode}</option>)}
        </select>
      </label>
      <label className="row">Reparto tensor (solo con modo tensor, p. ej. 3,1)
        <input type="text" aria-label="Reparto tensor" value={engines.llama.tensor_split} placeholder="3,1"
          onChange={(e) => setLlama({ tensor_split: e.target.value })} />
      </label>
      <label className="row">Puente de Strata
        <input type="text" aria-label="Puente de Strata" value={engines.strata.bridge} placeholder="C:\\strata\\bin\\strata.cmd"
          onChange={(e) => setStrata({ bridge: e.target.value })} />
      </label>
      <label className="row">Perfil de Strata
        <input type="text" aria-label="Perfil de Strata" value={engines.strata.profile} placeholder="four-gpu"
          onChange={(e) => setStrata({ profile: e.target.value })} />
      </label>
      <div className="row">
        <button className="primary" disabled={busy} onClick={save}>{busy ? "Guardando…" : "Guardar"}</button>
        {message && <span role="status">{message}</span>}
      </div>
    </div>
  );
}
