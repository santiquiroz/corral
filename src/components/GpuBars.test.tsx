import { render, screen } from "@testing-library/react";
import GpuBars from "./GpuBars";
import { runningSnapshot } from "../test/fixtures";

const adapter = runningSnapshot.adapters.kind === "ok" ? runningSnapshot.adapters.value[0] : null!;

test("separa la memoria del juego de otros y muestra su nombre", () => {
  render(<GpuBars adapters={{ kind: "ok", value: [{ ...adapter, used_mb: 9000, game_mb: 512, game_exe: "juego.exe" }] }} />);
  expect(screen.getByLabelText("Juego 512 MB")).toHaveClass("seg-game");
  expect(screen.getByLabelText("Otros procesos 669 MB")).toBeInTheDocument();
  expect(screen.getByText("juego.exe · 512 MB")).toBeInTheDocument();
});

test("no muestra otros negativos cuando las lecturas no coinciden", () => {
  render(<GpuBars adapters={{ kind: "ok", value: [{ ...adapter, used_mb: 8000, game_mb: 512, game_exe: "juego.exe" }] }} />);
  expect(screen.getByLabelText("Otros procesos 0 MB")).toHaveStyle({ width: "0%" });
});

test("con memoria usada desconocida conserva los segmentos conocidos", () => {
  render(<GpuBars adapters={{ kind: "ok", value: [{ ...adapter, used_mb: null, game_mb: 512, game_exe: "juego.exe" }] }} />);
  expect(screen.getByLabelText("Juego 512 MB")).toBeInTheDocument();
  expect(screen.getByLabelText("Otros procesos 0 MB")).toBeInTheDocument();
  expect(screen.getByLabelText("Libre 7.8 GB")).toBeInTheDocument();
});
