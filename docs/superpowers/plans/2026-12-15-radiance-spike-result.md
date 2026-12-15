# Resultado del spike de Radiance (Task 7 del plan v0.3)

**Fecha:** 2026-12-15
**Veredicto:** gate de hardware no superado. Spike no ejecutado, a propósito.

## Gate

La condición de entrada de la Task 7 es tener la Radeon AI PRO R9700 (gfx1201). Enumeración actual de adaptadores de pantalla en el PC de referencia:

- AMD Radeon RX 7800 XT (presente)
- AMD Radeon(TM) Graphics, la integrada del 7900X3D (presente)
- IddSampleDriver Device (virtual)

No hay R9700 instalada. Sin ella no se cumple la condición y no se corrió ninguna petición contra Radiance.

## Por qué no se intenta de todos modos

El 2026-12-15, Radiance 2.9.0 bajo WSL2/DXG sobre RDNA3 (gfx1101) cargó el modelo pero colgó la GPU en la primera inferencia (`MEMORY_APERTURE_VIOLATION`), con 15+ reinicios del controlador gráfico (LiveKernelEvent 141) entre las 11:29 y las 12:10, y degradó el escritorio hasta obligar a cerrar Discord y Ollama. Repetir esa prueba sin cambio de hardware ni de entorno va contra el criterio de aborto de la propia tarea.

## Qué queda fuera de v0.2.0

- `RadianceEngine`: no implementado. En la pestaña Motores solo hay Ollama, llama-server y Strata.
- Políticas de mover el modelo entre GPUs y de reparto activo más allá de lo que cada motor hace por su cuenta (`spread` de Ollama, `--split-mode` de llama-server): el árbitro libera la GPU del juego descargando el modelo; mover/recargar en la otra tarjeta queda para cuando existan dos discretas.

## Cuándo reabrirlo

Cuando la R9700 esté instalada: una sola petición corta (saludo de 8 tokens) contra Radiance en Linux nativo o WSL2/RDNA4, con límite de tiempo y criterio de aborto ante el primer `LiveKernelEvent` nuevo. Si pasa, se implementa el adaptador con el contrato del plan (puerto de `ollama_url`, salud por HTTP, `unload` = parar el proceso).
