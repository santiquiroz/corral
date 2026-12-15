import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { vi } from "vitest";
import SettingsTab from "./SettingsTab";
import type { ResolvedGpu } from "../lib/types";

const inventory: ResolvedGpu[] = [
  {
    entry: { hwid: "1002:747e:2427148c", pci: "0000:03:00.0", name: "AMD Radeon RX 7800 XT", kind: "discrete", enabled: true },
    status: "matched", hip_index: 0, vulkan_index: 1, rocm_usable: true, real_memory_mb: 16368,
  },
  {
    entry: { hwid: "1002:164e:88771043", pci: "0000:0f:00.0", name: "AMD Radeon(TM) Graphics", kind: "integrated", enabled: false },
    status: "matched", hip_index: 1, vulkan_index: 0, rocm_usable: false, real_memory_mb: 16384,
  },
];

const api = vi.hoisted(() => ({
  getConfig: vi.fn(),
  saveConfig: vi.fn(() => Promise.resolve()),
  listGpuInventory: vi.fn(),
  previewGpuHierarchy: vi.fn(() => Promise.resolve([["OLLAMA_IGPU_ENABLE", "0"]] as [string, string | null][])),
  applyGpuHierarchy: vi.fn(() => Promise.resolve([])),
}));
const autostart = vi.hoisted(() => ({ isEnabled: vi.fn(() => Promise.resolve(false)), enable: vi.fn(() => Promise.resolve()), disable: vi.fn(() => Promise.resolve()) }));
vi.mock("../lib/api", () => api);
vi.mock("@tauri-apps/plugin-autostart", () => autostart);

const config = {
  ollama_url: "http://127.0.0.1:11434", ollama_install_dir: "C:\\Ollama", poll_panel_secs: 2, poll_tray_secs: 10,
  spill_floor_mb: 64, resume_timeout_secs: 30, load_keep_alive: "30m",
  gpu_hierarchy: null as null,
  hooks: [{ name: "claude-mem", url: "http://127.0.0.1:37777/api/processing", body: "{\"isProcessing\":false}", enabled: true }],
};

beforeEach(() => {
  vi.clearAllMocks();
  api.getConfig.mockReset().mockResolvedValue(config);
  api.listGpuInventory.mockResolvedValue(inventory);
  api.previewGpuHierarchy.mockResolvedValue([["OLLAMA_IGPU_ENABLE", "0"]]);
  api.applyGpuHierarchy.mockResolvedValue([]);
});

test("muestra la jerarquía de GPUs en Ajustes", async () => {
  render(<SettingsTab />);
  expect(await screen.findByRole("heading", { name: "GPUs para Ollama" })).toBeInTheDocument();
  expect(await screen.findByText("AMD Radeon RX 7800 XT")).toBeInTheDocument();
  expect(screen.getByText("Integrada")).toBeInTheDocument();
});

test("aplicar GPU exige confirmación, bloquea mientras reinicia y conserva la jerarquía al guardar", async () => {
  let finish!: () => void;
  api.applyGpuHierarchy.mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve([]); }));
  render(<SettingsTab />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByLabelText("Usar AMD Radeon(TM) Graphics"));
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).not.toHaveBeenCalled();
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).toHaveBeenCalled();
  expect(screen.getByRole("button", { name: "Reiniciando…" })).toBeDisabled();
  await act(async () => finish());
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith(expect.objectContaining({
    gpu_hierarchy: expect.objectContaining({
      devices: expect.arrayContaining([
        expect.objectContaining({ name: "AMD Radeon(TM) Graphics", enabled: true }),
      ]),
    }),
  }));
});

test("impide guardar ajustes mientras la jerarquía se aplica", async () => {
  let finish!: () => void;
  api.applyGpuHierarchy.mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve([]); }));
  render(<SettingsTab />);
  await userEvent.click(await screen.findByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(screen.getByRole("button", { name: "Guardar" })).toBeDisabled();
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).not.toHaveBeenCalled();
  await act(async () => finish());
  expect(screen.getByRole("button", { name: "Guardar" })).toBeEnabled();
});

test("impide aplicar GPU mientras se guardan ajustes", async () => {
  let finish!: () => void;
  api.saveConfig.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
  render(<SettingsTab />);
  await userEvent.click(await screen.findByRole("button", { name: "Guardar" }));
  expect(screen.getByRole("button", { name: "Guardando…" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" })).toBeDisabled();
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).not.toHaveBeenCalled();
  await act(async () => finish());
  expect(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" })).toBeEnabled();
});

test.each([["30m", "30 min"], ["1h", "1 h"], ["-1", "Siempre"]])("guarda la duración de carga %s desde Memoria", async (value, label) => {
  render(<SettingsTab />);
  const select = await screen.findByLabelText("Mantener modelos cargados");
  expect(select).toHaveValue("30m");
  expect(screen.getByRole("heading", { name: "Memoria" })).toBeInTheDocument();
  expect(screen.getByRole("option", { name: label })).toHaveValue(value);
  await userEvent.selectOptions(select, value);
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith({ ...config, load_keep_alive: value });
});

test("guarda el umbral de desborde cambiado", async () => {
  render(<SettingsTab />);
  const floor = await screen.findByLabelText("Umbral de desborde (MB)");
  await userEvent.clear(floor);
  await userEvent.type(floor, "128");
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith({ ...config, spill_floor_mb: 128 });
  expect(await screen.findByText("Guardado.")).toBeInTheDocument();
});

test("desactiva un aviso", async () => {
  render(<SettingsTab />);
  await userEvent.click(await screen.findByLabelText("Aviso claude-mem"));
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith({ ...config, hooks: [{ ...config.hooks[0], enabled: false }] });
});

test("activa el inicio con Windows", async () => {
  render(<SettingsTab />);
  await userEvent.click(await screen.findByLabelText("Iniciar con Windows"));
  expect(autostart.enable).toHaveBeenCalled();
});

test("muestra el error de validación del backend", async () => {
  api.saveConfig.mockRejectedValueOnce("las cadencias deben ser de al menos 1 segundo");
  render(<SettingsTab />);
  await userEvent.click(await screen.findByRole("button", { name: "Guardar" }));
  expect(await screen.findByText("las cadencias deben ser de al menos 1 segundo")).toBeInTheDocument();
});

test("si el inicio con Windows falla lo dice y no marca la casilla", async () => {
  autostart.enable.mockRejectedValueOnce("permiso denegado");
  render(<SettingsTab />);
  const box = await screen.findByLabelText("Iniciar con Windows");
  await userEvent.click(box);
  expect(await screen.findByText("permiso denegado")).toBeInTheDocument();
  expect(box).not.toBeChecked();
});

test("tras un fallo de aplicar sincroniza la jerarquía guardada", async () => {
  api.applyGpuHierarchy.mockRejectedValueOnce("Falló el reinicio");
  render(<SettingsTab />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  api.getConfig.mockResolvedValueOnce({
    ...config,
    gpu_hierarchy: {
      mode: "spread",
      new_discrete: "enabled",
      enforce_on_start: false,
      devices: inventory.map((gpu) => ({ ...gpu.entry, enabled: true })),
    },
  });
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(await screen.findByText("Falló el reinicio")).toBeInTheDocument();
  await waitFor(() => expect(screen.getByLabelText("Usar AMD Radeon(TM) Graphics")).toBeChecked());
  expect(screen.getByLabelText("Repartir siempre entre las permitidas")).toBeChecked();
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith(expect.objectContaining({
    gpu_hierarchy: expect.objectContaining({
      mode: "spread",
      devices: inventory.map((gpu) => ({ ...gpu.entry, enabled: true })),
    }),
  }));
});
