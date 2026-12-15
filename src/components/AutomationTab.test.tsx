import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { vi } from "vitest";
import AutomationTab from "./AutomationTab";
import { runningSnapshot, yieldedSnapshot } from "../test/fixtures";
import type { Config, JournalGroup } from "../lib/types";

const api = vi.hoisted(() => ({
  getConfig: vi.fn(),
  saveConfig: vi.fn(() => Promise.resolve()),
  listJournalGroups: vi.fn(),
  undoJournalGroup: vi.fn((_id: string) => Promise.resolve()),
}));
vi.mock("../lib/api", () => api);

const config: Config = {
  ollama_url: "http://127.0.0.1:11434", ollama_install_dir: "C:\\Ollama", poll_panel_secs: 2, poll_tray_secs: 10,
  spill_floor_mb: 64, resume_timeout_secs: 30, load_keep_alive: "30m", gpu_hierarchy: null, hooks: [],
};

const pending: JournalGroup = {
  id: "g1", state: "pending", action: "unload", reason: "juego.exe usa la GPU del modelo", exe: "juego.exe",
  gpu: "AMD Radeon RX 7800 XT", prev_fallback: "openrouter", models: ["qwen3.5-mem:latest"], ts_ms: 1765800000000,
};
const committed: JournalGroup = { ...pending, id: "g0", state: "committed", reason: "viejo.exe usa la GPU del modelo" };

beforeEach(() => {
  vi.clearAllMocks();
  api.getConfig.mockResolvedValue(config);
  api.listJournalGroups.mockResolvedValue([]);
});

test("el interruptor maestro nace apagado y no actúa", async () => {
  render(<AutomationTab snapshot={runningSnapshot} />);
  const toggle = await screen.findByLabelText("Liberar la GPU automáticamente");
  expect(toggle).not.toBeChecked();
  expect(screen.getByText(/no toca el modelo/)).toBeInTheDocument();
  expect(screen.getByLabelText("Al detectar un juego")).toHaveValue("unload");
  expect(screen.getByLabelText("Espera tras cerrar el juego (s)")).toHaveValue(30);
  expect(screen.getByLabelText("Espera a que termine una generación (s)")).toHaveValue(10);
  expect(screen.getByLabelText("Apagar el respaldo de pago de claude-mem mientras el modelo está fuera")).toBeChecked();
  expect(screen.getByText("Todavía no hay acciones automáticas.")).toBeInTheDocument();
});

test("encender el interruptor y cambiar la acción se guarda en [yield] y [engines]", async () => {
  render(<AutomationTab snapshot={runningSnapshot} />);
  await userEvent.click(await screen.findByLabelText("Liberar la GPU automáticamente"));
  await userEvent.selectOptions(screen.getByLabelText("Al detectar un juego"), "unload_then_pause");
  const holdoff = screen.getByLabelText("Espera tras cerrar el juego (s)");
  await userEvent.clear(holdoff);
  await userEvent.type(holdoff, "45");
  await userEvent.type(screen.getByLabelText("Modelo a recargar"), "qwen3.5-mem:latest");
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith({
    ...config,
    yield: { enabled: true, action: "unload_then_pause", confirm_polls: 2, clear_holdoff_secs: 45, drain_timeout_secs: 10, claude_mem: { guard_fallback: true } },
    engines: {
      active: "ollama", active_model: "qwen3.5-mem:latest",
      llama: { binary_path: "", model_path: "", split_mode: "layer", tensor_split: "" },
      strata: { bridge: "", profile: "" },
    },
  });
  expect(await screen.findByText("Guardado.")).toBeInTheDocument();
});

test("el journal muestra el motivo y Deshacer solo en acciones activas", async () => {
  api.listJournalGroups.mockResolvedValue([pending, committed]);
  render(<AutomationTab snapshot={yieldedSnapshot} />);
  expect(await screen.findByText("juego.exe usa la GPU del modelo")).toBeInTheDocument();
  expect(screen.getByText("viejo.exe usa la GPU del modelo")).toBeInTheDocument();
  expect(screen.getAllByRole("button", { name: /Deshacer/ })).toHaveLength(1);
  expect(screen.getByLabelText("Estado del árbitro")).toHaveTextContent("GPU cedida al juego · juego.exe");
});

test("Deshacer llama al backend y recarga el journal", async () => {
  api.listJournalGroups.mockResolvedValueOnce([pending]).mockResolvedValue([{ ...pending, state: "undone" }]);
  render(<AutomationTab snapshot={yieldedSnapshot} />);
  await userEvent.click(await screen.findByRole("button", { name: "Deshacer juego.exe usa la GPU del modelo" }));
  expect(api.undoJournalGroup).toHaveBeenCalledWith("g1");
  await waitFor(() => expect(screen.getByText("Deshecha")).toBeInTheDocument());
  expect(screen.queryByRole("button", { name: /Deshacer/ })).not.toBeInTheDocument();
});

test("un error al deshacer se muestra", async () => {
  api.listJournalGroups.mockResolvedValue([pending]);
  api.undoJournalGroup.mockRejectedValueOnce("La acción ya está cerrada; no hay nada que deshacer");
  render(<AutomationTab snapshot={yieldedSnapshot} />);
  await userEvent.click(await screen.findByRole("button", { name: /Deshacer/ }));
  expect(await screen.findByText("La acción ya está cerrada; no hay nada que deshacer")).toBeInTheDocument();
});
