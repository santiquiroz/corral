export type Field<T> = { kind: "ok"; value: T } | { kind: "unavailable"; value: string };
export type PausedBy = "user" | "rule";
export type OllamaState = { kind: "running" } | { kind: "paused"; by: PausedBy } | { kind: "down" };
export type TrayStatus = "running" | "spilling" | "paused" | "down" | "yielded";

export interface Adapter { luid: number; name: string; total_mb: number; used_mb: number | null; ollama_mb: number; game_mb: number | null; game_exe: string | null; uma: boolean }
export type GameSignal = "Catalog" | "Engine3d" | "Foreground";
export interface GameHit { pid: number; exe_name: string; signals: GameSignal[] }
export interface GpuActivity { luid: number; game: GameHit | null }
export type Activity = GpuActivity;
export interface RunnerGpu { luid: number; dedicated_mb: number | null; shared_mb: number | null }
export interface Runner {
  pid: number; model: string | null; gpus: RunnerGpu[]; dedicated_mb: number | null;
  shared_mb: number | null; cpu_pct: number; ram_mb: number; spilling: boolean;
}
export interface LoadedModel { name: string; digest: string; size_mb: number; vram_mb: number; context_length: number; expires_at: string }
export type ArbiterPhase = "idle" | "draining" | "unloading" | "yielded" | "holdoff";
export interface ArbiterView {
  phase: ArbiterPhase; game: string | null; group: string | null; reload_at_ms: number | null; suppressed: string | null;
}
export interface Snapshot {
  taken_at_ms: number; state: OllamaState; status: TrayStatus; version: string | null;
  adapters: Field<Adapter[]>; runners: Field<Runner[]>; loaded: Field<LoadedModel[]>; activity: GpuActivity[];
  arbiter: ArbiterView;
}
export type JournalState = "pending" | "committed" | "undone";
export interface JournalGroup {
  id: string; state: JournalState; action: string; reason: string; exe: string | null; gpu: string | null;
  prev_fallback: string | null; models: string[]; ts_ms: number;
}
export type EngineKind = "ollama" | "llama" | "strata";
export interface LlamaConfig { binary_path: string; model_path: string; split_mode: string; tensor_split: string }
export interface StrataConfig { bridge: string; profile: string }
export interface EnginesConfig { active: EngineKind; active_model: string; llama: LlamaConfig; strata: StrataConfig }
export interface EngineStatusView { kind: EngineKind; running: boolean; models: string[] }
export interface InstalledModel {
  name: string; digest: string; size_mb: number; family: string; parameter_size: string;
  quantization: string; context_length: number | null; modified_at: string;
}
export interface PullProgress { name: string; status: string; completed: number | null; total: number | null }
export interface PullDone { name: string; error: string | null }
export interface Hook { name: string; url: string; body: string; enabled: boolean }
export type GpuProfile = { kind: "auto" } | { kind: "spread" } | { kind: "single"; library: string; filter_id: string };
export interface OllamaGpu {
  id: string; filter_id: string; library: string; description: string; kind: string; total_mb: number | null; dropped: boolean;
  pci_id?: string | null;
}
export type HierarchyMode = "allowed" | "first_only" | "spread";
export type NewGpuPolicy = "enabled" | "disabled";
export type GpuKind = "discrete" | "integrated";
export type MatchStatus = "matched" | "moved" | "absent" | "new" | "ambiguous";
export interface GpuEntry {
  hwid: string; pci: string | null; name: string; kind: GpuKind; enabled: boolean;
}
export interface GpuHierarchy {
  mode: HierarchyMode; new_discrete: NewGpuPolicy; enforce_on_start: boolean; devices: GpuEntry[];
}
export interface ResolvedGpu {
  entry: GpuEntry; status: MatchStatus; hip_index: number | null; vulkan_index: number | null;
  rocm_usable: boolean; real_memory_mb: number | null;
}
export interface Mismatch { gpu: string; expected: string; observed: string }
export interface Check { id: string; level: "ok" | "warn" | "fail"; message: string }
export interface ClaudeMemStatus {
  provider: string; base_url: string; model: string; queue_depth: number | null; checks: Check[];
}
export interface Config {
  ollama_url: string; ollama_install_dir: string; poll_panel_secs: number; poll_tray_secs: number;
  spill_floor_mb: number; resume_timeout_secs: number; load_keep_alive: string; hooks: Hook[];
  gpu_profile?: GpuProfile; igpu_enabled?: boolean; gpu_hierarchy: GpuHierarchy | null;
  yield?: YieldConfig; engines?: EnginesConfig;
}
export interface YieldConfig {
  enabled: boolean; action: "unload" | "pause" | "unload_then_pause"; confirm_polls: number;
  clear_holdoff_secs: number; drain_timeout_secs: number; claude_mem: { guard_fallback: boolean };
}
