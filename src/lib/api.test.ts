import { vi } from "vitest";
import { applyGpuHierarchy, claudeMemStatus, listGpuInventory, listOllamaGpus, loadModel, previewGpuHierarchy } from "./api";
import type { GpuHierarchy } from "./types";

const invoke = vi.hoisted(() => vi.fn(() => Promise.resolve()));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

test("cargar invoca el comando con el nombre exacto", async () => {
  await loadModel("hf.co/modelo:Q4_K_M");
  expect(invoke).toHaveBeenCalledWith("load_model", { name: "hf.co/modelo:Q4_K_M" });
});

test("consulta las GPUs detectadas por Ollama", async () => {
  await listOllamaGpus();
  expect(invoke).toHaveBeenCalledWith("list_ollama_gpus");
});

test("consulta el inventario de GPUs", async () => {
  await listGpuInventory();
  expect(invoke).toHaveBeenCalledWith("list_gpu_inventory");
});

test("consulta el estado de claude-mem", async () => {
  await claudeMemStatus();
  expect(invoke).toHaveBeenCalledWith("claude_mem_status");
});

test("aplica la jerarquía de GPUs", async () => {
  const hierarchy: GpuHierarchy = {
    mode: "allowed",
    new_discrete: "enabled",
    enforce_on_start: false,
    devices: [],
  };
  await applyGpuHierarchy(hierarchy);
  expect(invoke).toHaveBeenCalledWith("apply_gpu_hierarchy", { hierarchy });
});

test("previsualiza las variables de la jerarquía", async () => {
  const hierarchy: GpuHierarchy = {
    mode: "spread",
    new_discrete: "disabled",
    enforce_on_start: true,
    devices: [],
  };
  await previewGpuHierarchy(hierarchy);
  expect(invoke).toHaveBeenCalledWith("preview_gpu_hierarchy", { hierarchy });
});
