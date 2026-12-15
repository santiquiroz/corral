import type { EngineStatusView, Snapshot } from "../lib/types";

export const ollamaEngineStatus: EngineStatusView = { kind: "ollama", running: true, models: ["qwen3.5-mem:latest"] };

const RX = 0x1685a;

export const runningSnapshot: Snapshot = {
  taken_at_ms: 1,
  state: { kind: "running" },
  status: "running",
  version: "0.35.1",
  activity: [],
  arbiter: { phase: "idle", game: null, group: null, reload_at_ms: null, suppressed: null },
  adapters: { kind: "ok", value: [{ luid: RX, name: "AMD Radeon RX 7800 XT", total_mb: 16368, used_mb: 14691, ollama_mb: 7819, game_mb: null, game_exe: null, uma: false }] },
  runners: { kind: "ok", value: [{ pid: 7, model: "qwen3.5-mem:latest", gpus: [{ luid: RX, dedicated_mb: 7819, shared_mb: 0 }], dedicated_mb: 7819, shared_mb: 0, cpu_pct: 3.2, ram_mb: 900, spilling: false }] },
  loaded: { kind: "ok", value: [{ name: "qwen3.5-mem:latest", digest: "41d7", size_mb: 6279, vram_mb: 6279, context_length: 32768, expires_at: "" }] },
};

export const spillingSnapshot: Snapshot = {
  ...runningSnapshot,
  status: "spilling",
  runners: { kind: "ok", value: [{ pid: 7, model: "qwen3.5-mem:latest", gpus: [{ luid: RX, dedicated_mb: 7819, shared_mb: 729 }], dedicated_mb: 7819, shared_mb: 729, cpu_pct: 3.2, ram_mb: 900, spilling: true }] },
};

export const yieldedSnapshot: Snapshot = {
  ...runningSnapshot,
  status: "yielded",
  activity: [{ luid: RX, game: { pid: 42, exe_name: "juego.exe", signals: ["Catalog"] } }],
  arbiter: { phase: "yielded", game: "juego.exe", group: "g1", reload_at_ms: null, suppressed: null },
  runners: { kind: "ok", value: [] },
  loaded: { kind: "ok", value: [] },
};

export const pausedSnapshot: Snapshot = {
  ...runningSnapshot,
  state: { kind: "paused", by: "user" },
  status: "paused",
  version: null,
  runners: { kind: "ok", value: [] },
  loaded: { kind: "unavailable", value: "Ollama no está corriendo" },
};
