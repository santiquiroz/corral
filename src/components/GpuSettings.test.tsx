import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { vi } from "vitest";
import GpuSettings from "./GpuSettings";
import type { Mismatch, ResolvedGpu } from "../lib/types";

const api = vi.hoisted(() => ({
  listGpuInventory: vi.fn(),
  listGpuLocations: vi.fn<() => Promise<string[]>>(),
  previewGpuHierarchy: vi.fn(() => Promise.resolve([["OLLAMA_IGPU_ENABLE", "0"]] as [string, string | null][])),
  applyGpuHierarchy: vi.fn((): Promise<Mismatch[]> => Promise.resolve([])),
  getConfig: vi.fn(),
}));
vi.mock("../lib/api", () => api);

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

beforeEach(() => {
  vi.clearAllMocks();
  api.listGpuInventory.mockResolvedValue(inventory);
  api.listGpuLocations.mockResolvedValue([]);
  api.getConfig.mockResolvedValue({ gpu_hierarchy: null });
  api.previewGpuHierarchy.mockResolvedValue([["OLLAMA_IGPU_ENABLE", "0"]]);
  api.applyGpuHierarchy.mockResolvedValue([]);
});

test("reordena con botones Subir y Bajar", async () => {
  const { container } = render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  expect(await screen.findByText("AMD Radeon RX 7800 XT")).toBeInTheDocument();
  await userEvent.click(screen.getAllByLabelText("Bajar")[0]);
  const rows = () => [...container.querySelectorAll(".gpu-hierarchy-row")].map((item) => item.textContent ?? "");
  expect(rows()[0]).toContain("AMD Radeon(TM) Graphics");
  await userEvent.click(screen.getAllByLabelText("Subir")[1]);
  expect(rows()[0]).toContain("AMD Radeon RX 7800 XT");
});

test("recupera el modo migrado por el backend y sincroniza la configuración padre", async () => {
  const migrated = { mode: "spread", new_discrete: "enabled", enforce_on_start: false, devices: inventory.map((gpu) => gpu.entry) };
  api.getConfig.mockResolvedValue({ gpu_hierarchy: migrated });
  const onApplied = vi.fn();
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={onApplied} />);
  await waitFor(() => expect(screen.getByLabelText("Repartir siempre entre las permitidas")).toBeChecked());
  expect(onApplied).toHaveBeenCalledWith(migrated);
});

test("confirma una ubicación PCI presente sin duplicar otra tarjeta", async () => {
  const twin = { ...inventory[0], entry: { ...inventory[0].entry, pci: "0000:04:00.0" } };
  api.listGpuInventory.mockResolvedValue([
    { ...inventory[0], status: "ambiguous" }, twin,
  ]);
  api.listGpuLocations.mockResolvedValue(["0000:04:00.0", "0000:05:00.0"]);
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  const select = await screen.findByLabelText("Ubicación PCI de AMD Radeon RX 7800 XT");
  expect(screen.getByRole("button", { name: "Confirmar ubicación" })).toBeDisabled();
  await screen.findByRole("option", { name: "0000:05:00.0" });
  expect(screen.queryByRole("option", { name: "0000:04:00.0" })).not.toBeInTheDocument();
  await userEvent.selectOptions(select, "0000:05:00.0");
  await userEvent.click(screen.getByRole("button", { name: "Confirmar ubicación" }));
  expect(screen.queryByText("Necesita confirmación")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).toHaveBeenCalledWith(expect.objectContaining({ devices: [
    expect.objectContaining({ pci: "0000:05:00.0" }), expect.objectContaining({ pci: "0000:04:00.0" }),
  ] }));
});

test("muestra el rechazo de excluir NVIDIA y bloquea aplicar", async () => {
  api.previewGpuHierarchy.mockRejectedValue("Excluir GPUs NVIDIA todavía no está soportado");
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  expect(await screen.findByText("Excluir GPUs NVIDIA todavía no está soportado")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" })).toBeDisabled();
});

test("reordena usando el teclado", async () => {
  const { container } = render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  screen.getAllByLabelText("Bajar")[0].focus();
  await userEvent.keyboard("{Enter}");
  expect(container.querySelector(".gpu-hierarchy-row")?.textContent).toContain("AMD Radeon(TM) Graphics");
  screen.getAllByLabelText("Subir")[1].focus();
  await userEvent.keyboard(" ");
  expect(container.querySelector(".gpu-hierarchy-row")?.textContent).toContain("AMD Radeon RX 7800 XT");
});

test("la previsualización separa persistencia y entorno del hijo, incluidos borrados", async () => {
  api.previewGpuHierarchy.mockResolvedValue([
    ["OLLAMA_IGPU_ENABLE", "0"], ["HIP_VISIBLE_DEVICES", "1"], ["CUDA_VISIBLE_DEVICES", null],
  ]);
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByText("Variables que se aplicarán"));
  const persisted = screen.getByText(/Guardadas en tu usuario/).nextElementSibling;
  const child = screen.getByText("Solo para el Ollama que lanza Corral").nextElementSibling;
  await waitFor(() => expect(persisted?.textContent).toContain("OLLAMA_IGPU_ENABLE=0"));
  expect(persisted?.textContent).not.toContain("HIP_VISIBLE_DEVICES");
  expect(child?.textContent).toContain("HIP_VISIBLE_DEVICES=1");
  expect(child?.textContent).toContain("CUDA_VISIBLE_DEVICES (borrar)");
});

test("casillas Usar y advertencia de integrada", async () => {
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  expect(screen.queryByText(/puede cargarse entero en la integrada/)).not.toBeInTheDocument();
  await userEvent.click(screen.getByLabelText("Usar AMD Radeon(TM) Graphics"));
  expect(screen.getByText(/puede cargarse entero en la integrada/)).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Excluir la integrada" }));
  expect(screen.getByLabelText("Usar AMD Radeon(TM) Graphics")).not.toBeChecked();
});

test("deshabilita aplicar si ninguna marcada está presente", async () => {
  api.listGpuInventory.mockResolvedValue(inventory.map((gpu) => ({
    ...gpu,
    entry: { ...gpu.entry, enabled: false },
    status: "absent" as const,
  })));
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  expect(await screen.findByRole("button", { name: "Aplicar y reiniciar Ollama" })).toBeDisabled();
});

test("insignias: integrada nunca como discreta", async () => {
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("Integrada");
  expect(screen.getByText("Discreta")).toBeInTheDocument();
  expect(screen.getByText("ROCm")).toBeInTheDocument();
  expect(screen.getByText("Vulkan")).toBeInTheDocument();
  const integratedRow = screen.getByText("AMD Radeon(TM) Graphics").closest("li");
  expect(integratedRow?.textContent).toContain("Integrada");
  expect(integratedRow?.textContent).not.toMatch(/Discreta/);
});

test("tras aplicar muestra Ollama ve con marcas", async () => {
  api.applyGpuHierarchy.mockResolvedValueOnce([{ gpu: "AMD Radeon RX 7800 XT", expected: "ROCm", observed: "ausente" }]);
  const onApplied = vi.fn();
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={onApplied} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(await screen.findByLabelText("Ollama ve")).toBeInTheDocument();
  expect(screen.getByText(/✗ AMD Radeon RX 7800 XT/)).toBeInTheDocument();
  expect(onApplied).toHaveBeenCalled();
});

test("solo verifica la primera GPU presente en modo solo la primera", async () => {
  api.listGpuInventory.mockResolvedValue(inventory.map((gpu) => ({ ...gpu, entry: { ...gpu.entry, enabled: true } })));
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByLabelText("Solo la primera de la lista"));
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  const verification = await screen.findByLabelText("Ollama ve");
  expect(verification.textContent).toContain("✓ AMD Radeon RX 7800 XT");
  expect(verification.textContent).not.toContain("AMD Radeon(TM) Graphics");
});

test("el modo sin índices conserva dos pasos antes de reiniciar", async () => {
  api.applyGpuHierarchy.mockResolvedValueOnce([{ gpu: "AMD Radeon RX 7800 XT", expected: "ROCm", observed: "ausente" }]);
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByLabelText("Solo la primera de la lista"));
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  await userEvent.click(await screen.findByRole("button", { name: "Usar el modo sin índices" }));
  expect(api.applyGpuHierarchy).toHaveBeenCalledTimes(1);
  expect(screen.getByLabelText("Permitidas: Ollama elige entre ellas según la memoria libre")).toBeChecked();
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).toHaveBeenCalledTimes(1);
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).toHaveBeenLastCalledWith(expect.objectContaining({ mode: "allowed" }));
});

test("confirmación en dos pasos y mensaje de cola", async () => {
  let finish!: () => void;
  api.applyGpuHierarchy.mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve([]); }));
  render(<GpuSettings hierarchy={null} disabled={false} onBusy={() => {}} onApplied={() => {}} />);
  await screen.findByText("AMD Radeon RX 7800 XT");
  await userEvent.click(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" }));
  expect(api.applyGpuHierarchy).not.toHaveBeenCalled();
  expect(screen.getByText("Ollama se reiniciará; claude-mem conserva su cola")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Confirmar y reiniciar Ollama" }));
  expect(screen.getByRole("button", { name: "Reiniciando…" })).toBeDisabled();
  await act(async () => finish());
  await waitFor(() => expect(screen.getByRole("button", { name: "Aplicar y reiniciar Ollama" })).toBeEnabled());
});
