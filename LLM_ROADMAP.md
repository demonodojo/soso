# Hoja de ruta del LLM: acercarse a llama.cpp

Seguimiento de lo que falta para que la inferencia nativa de soso (sin CUDA, GPU por
nouveau/GSP) se acerque a los tiempos de llama.cpp en el mismo hardware. Cada
tarea tiene un id, un estado y la medición que la cierra. Al cerrar una tarea,
apunta la cifra en el [registro de mediciones](#registro-de-mediciones).

- **Máquina de referencia:** la ROG (RTX 3080 Laptop, GA104, sm_86, 448 GB/s).
- **Modelo de referencia:** `qwen27-iq3` (Qwen3.6 27B denso, 48 capas GDN + 16 de
  atención; 11,8 GB leídos por token).
- **Fuera de alcance aquí:** el camino CUDA del host (`soso-llm-api/cuda.rs`) y las
  ideas de [docs/PLAN-INFERENCIA-ULTRAFAST.md](docs/PLAN-INFERENCIA-ULTRAFAST.md),
  que van en su propio plan.

## Dónde estamos

| Métrica (ROG, qwen27-iq3) | soso hoy | llama.cpp | Techo físico |
|---|---|---|---|
| Decode | **20,6 tok/s** (48,5 ms/token: GPU 42,6 + host ~6) | ¿28–32? (estimado, sin medir: R0) | ~37 tok/s (11,8 GB a 448 GB/s ≈ 26 ms) |
| Prefill | **~260 tok/s** (64 tokens en ~237 ms) | ¿>1000? (estimado, sin medir: R0) | limitado por cómputo |
| Prompt de 433 tokens + 16 generados | **2,97 s** | sin medir | — |

Las cifras de llama.cpp son estimaciones hasta cerrar R0; con ellas no se decide
nada.

## Cómo medir

- **Extremo a extremo:**
  `ssh soso "SOSO_GPU_PERFIL=1 /tmp/soso-llm run qwen27-iq3 --max 16 --prompt \"$P\""`.
  Fíjate en la línea `generado (N tokens, ms, tok/s)` y en la tabla `gpu-perfil`:
  `126 64×5120` es el grafo de prefill (filas = tokens por lanzamiento) y
  `125 248320×5120` el decode.
- **Comparar con el camino anterior:** `SOSO_PREFILL_GPU=0`, `SOSO_DECODE_GPU=0` y
  `SOSO_DEC_XQ=0`.
- **Repartir el tiempo del decode:** `SOSO_DEC_OMITIR=mv|otros|vacio` deja fuera
  los matvec, el resto o todo.
- **Kernels sueltos en la GPU del host:** `tools/gpu-iq/validar.py` y
  `tools/gpu-dec/validar.py` dan la corrección y el tiempo. Sólo sirven para
  comparar, no como cifra de la placa.
- **`ask` lanza `/bin/soso-llm`:** para probar un binario nuevo con `ask`, cópialo
  ahí y restaura el original después.
- **Corrección:** el mismo texto con la opción encendida y apagada, con el prompt
  de referencia y con contar del 1 al 40.

## Hecho

| Id | Qué | Efecto medido | Commit |
|---|---|---|---|
| D1 | Grafo de decode: un token = un `GRAFL` con ~1060 lanzamientos | 10,5 → 18,1 tok/s | 368a2b88f, 860b29564 |
| D2 | `x` cuantizada una sola vez por su productor; QMD y banco 0 en VRAM | 18,1 → 20,6 tok/s | fca15b7b3 |
| P1 | Grafo de prefill de 64 tokens: `matmul_iq`, GDN, atención causal y normas en la GPU | prefill ~18 → ~260 tok/s; 433 tokens: 23,4 → 2,97 s | efe113b74 |

## Pendiente

Las ganancias son estimaciones hasta que se miden. Estados: `pendiente`,
`en curso`, `hecho` o `descartado`.

### R — Referencia

| Id | Tarea | Por qué | Cierre | Estado |
|---|---|---|---|---|
| R0 | Medir llama.cpp con el mismo GGUF en la ROG (Linux + `ghcr.io/ggml-org/llama.cpp:server-cuda`, `llama-bench -p 512 -n 128`) | Sin esta cifra no sabemos cuánto hueco queda | pp512 y tg128 en el registro | pendiente |
| R1 | La misma medición en el host (5070 Ti) con soso-llm-api CUDA y llama.cpp | Segunda referencia, sin depender de la placa | cifras en el registro | pendiente |

### D — Decode

| Id | Tarea | Ganancia estimada | Cierre | Estado |
|---|---|---|---|---|
| D3 | Host por token (~6 ms): muestrear en la GPU y bajar sólo los candidatos en vez de 1 MB de logits; revisar la impresión y las syscalls | hasta ~5 ms/token (≈ +2–3 tok/s) | desglose antes y después; tok/s | pendiente |
| D4 | Eficiencia del matvec: ~36 ms frente a ~26 ideales (~74 % del pico; el MMVQ de llama.cpp ronda el 80–90 %). Primero, marcas de tiempo por lanzamiento dentro del grafo | 4–6 ms/token | perfil por lanzamiento; tok/s | pendiente |
| D5 | Q6_K nativo: `gguf2som` convierte Q6_K a Q8_0 (9 frente a 6,6 bits/peso; `ssm_out` lee 1,7 GB por token donde llama.cpp lee ~1,24). Kernel Q6_K y reconvertir el modelo | ~1 ms/token | GB/token y tok/s | pendiente |
| D6 | Fusiones: gate+up+SwiGLU en un solo kernel; rmsnorm con su multiplicación | <1 ms/token (lanzar ya sólo cuesta ~1,4 ms) | tok/s | pendiente |
| D7 | Quitar el WFI entre matvecs independientes | 0 o peor | — | descartado |
| D8 | Matvec con ≤ 42 registros para tener 6 CTAs/SM | 1 ms **peor** en GA104 | — | descartado |

Con D3, D4 y D5 hechos, el decode quedaría en ~37 ms/token (~27 tok/s).

### P — Prefill

| Id | Tarea | Ganancia estimada | Cierre | Estado |
|---|---|---|---|---|
| P2 | Repartir el tiempo del grafo de prefill (matmul / GDN / atención / normas), con un `SOSO_DEC_OMITIR` para el de prefill | decide P3–P5 | reparto en el registro | pendiente |
| P3 | `matmul_iq` con tensor cores (`mma.sync` int8, como el MMQ de llama.cpp en Ampere); hoy va por `dp4a` | probablemente la mayor del prefill (×2–4 en los matmul) | tok/s de prefill | pendiente |
| P4 | Embeddings en la GPU (gather desde la tabla Q3_K residente): la ventana de E/S (`IO_MAX` 2,75 MB) limita hoy el bloque a 64 tokens de f32 | permite bloques de 128–256 tokens y ahorra la subida | tok/s de prefill | pendiente |
| P5 | Bloques parciales: el último bloque cuesta como 64 tokens aunque lleve menos (49 tokens: 235 ms) | relevante en prompts cortos | tiempo del último bloque | pendiente |
| P6 | El primer bloque cuesta ~300 ms frente a ~237: cambio de grafo, subida del estado y embeddings en la CPU | ~60 ms por petición | tiempo del primer bloque | pendiente |
| P7 | Coste de leer el estado GDN (~150 MB) para la instantánea después del prefill | por medir | ms en `ask` | pendiente |
| P8 | Atención por bloques para contextos largos (estilo flash attention) | crece con el contexto | prefill de 4k y 8k tokens | pendiente |

### C — Cobertura

| Id | Tarea | Hoy | Estado |
|---|---|---|---|
| C1 | GB205 (sm_120): SASS de `matvec_iq`/`matmul_iq` y QMD de Blackwell para los grafos | la GB205 usa el camino anterior | pendiente |
| C2 | Modelos MoE por el grafo nativo | van por CUDA (o CPU en soso) | pendiente |
| C3 | Contexto mayor de 8192: KV más grande o cuantizado en VRAM | pasado 8192 el decode vuelve a la CPU | pendiente |
| C4 | Otras arquitecturas (Gemma 4, Mellum) por los grafos nativos | sólo Qwen3.5/3.6 densos | pendiente |

## Registro de mediciones

Una línea por medición. Pon siempre la fecha, el commit, la máquina y el comando.

| Fecha | Commit | Máquina | Medición | Resultado |
|---|---|---|---|---|
| 2026-12-09 | 368a2b88f | ROG | decode, 170 tokens | 18,06 tok/s (antes 10,52) |
| 2026-12-09 | fca15b7b3 | ROG | decode | 20,6 tok/s; GPU 42,6 ms/token |
| 2026-12-09 | efe113b74 | ROG | `run`, prompt de 433 tokens + 16, `SOSO_GPU_PERFIL=1` | 2,97 s (con `SOSO_PREFILL_GPU=0`: 23,4 s), mismo texto |
| 2026-12-09 | efe113b74 | ROG | `ask`, prefill de 340 tokens | 1,5 s (antes 14,4 s); decode ~21 tok/s |
