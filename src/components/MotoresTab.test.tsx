import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { vi } from "vitest";
import MotoresTab from "./MotoresTab";
import type { Config } from "../lib/types";

const api = vi.hoisted(() => ({
  getConfig: vi.fn(),
  engineStatus: vi.fn(),
  switchEngine: vi.fn(() => Promise.resolve()),
  saveConfig: vi.fn(() => Promise.resolve()),
}));
vi.mock("../lib/api", () => api);

const config: Config = {
  ollama_url: "http://127.0.0.1:11434", ollama_install_dir: "C:\\Ollama", poll_panel_secs: 2, poll_tray_secs: 10,
  spill_floor_mb: 64, resume_timeout_secs: 30, load_keep_alive: "30m", gpu_hierarchy: null, hooks: [],
  engines: {
    active: "ollama", active_model: "qwen3.5-mem:latest",
    llama: { binary_path: "", model_path: "C:\\modelos\\modelo.gguf", split_mode: "layer", tensor_split: "" },
    strata: { bridge: "C:\\strata\\strata.cmd", profile: "" },
  },
};

beforeEach(() => {
  vi.clearAllMocks();
  api.switchEngine.mockResolvedValue(undefined);
  api.saveConfig.mockResolvedValue(undefined);
  api.getConfig.mockResolvedValue(config);
  api.engineStatus.mockResolvedValue({ kind: "ollama", running: true, models: ["qwen3.5-mem:latest"] });
});

test("muestra las tarjetas con Activo, En espera y No disponible con motivo", async () => {
  render(<MotoresTab />);
  expect(await screen.findByText("Activo")).toBeInTheDocument();
  expect(screen.getByText("En espera")).toBeInTheDocument();
  expect(screen.getByText(/No disponible: falta el perfil de Strata/)).toBeInTheDocument();
  const buttons = screen.getAllByRole("button", { name: "Usar este motor" });
  expect(buttons[0]).toBeDisabled();
});

test("el cambio de motor pide confirmación en dos pasos y llama a switchEngine una vez", async () => {
  render(<MotoresTab />);
  await screen.findByText("Activo");
  const buttons = screen.getAllByRole("button", { name: "Usar este motor" });
  await userEvent.click(buttons[1]);
  expect(api.switchEngine).not.toHaveBeenCalled();
  await userEvent.click(screen.getByRole("button", { name: "Confirmar cambio" }));
  await waitFor(() => expect(api.switchEngine).toHaveBeenCalledTimes(1));
  expect(api.switchEngine).toHaveBeenCalledWith("llama");
  expect(await screen.findByText("Motor cambiado.")).toBeInTheDocument();
});

test("los campos por motor se guardan con saveConfig", async () => {
  render(<MotoresTab />);
  await screen.findByText("Activo");
  const modelPath = screen.getByLabelText("Ruta del modelo GGUF");
  await userEvent.clear(modelPath);
  await userEvent.type(modelPath, "otro.gguf");
  await userEvent.selectOptions(screen.getByLabelText("Modo de reparto llama"), "tensor");
  await userEvent.type(screen.getByLabelText("Reparto tensor"), "3,1");
  await userEvent.type(screen.getByLabelText("Perfil de Strata"), "four-gpu");
  await userEvent.click(screen.getByRole("button", { name: "Guardar" }));
  expect(api.saveConfig).toHaveBeenCalledWith(expect.objectContaining({
    engines: expect.objectContaining({
      active_model: "qwen3.5-mem:latest",
      llama: expect.objectContaining({ model_path: "otro.gguf", split_mode: "tensor", tensor_split: "3,1" }),
      strata: expect.objectContaining({ profile: "four-gpu" }),
    }),
  }));
  expect(await screen.findByText("Guardado.")).toBeInTheDocument();
});
