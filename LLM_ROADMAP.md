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

La referencia de llama.cpp se mide en la GPU del host, no en la ROG: es el
mismo GGUF (`Qwen3.6-27B-UD-IQ3_XXS`) y la imagen `server-cuda` con `-fa 1`.
El host es una RTX 5070 Ti portátil (sm_120, 672 GB/s nominales); la ROG, una
RTX 3080 portátil (448 GB/s). Para el decode, que va limitado por memoria, se
compara el **porcentaje del ancho de banda** de cada GPU, no los tok/s a secas.
En el prefill el host tiene algo más de cálculo, así que su ventaja es una cota
superior del hueco.

| Métrica | soso (ROG) | llama.cpp (host) | Comparación |
|---|---|---|---|
| Decode | **20,6 tok/s**: 243 GB/s, el 54 % del pico (sólo la GPU: 42,6 ms/token, el 62 %) | **31,8 tok/s**: 381 GB/s, el 57 % del pico | prácticamente empatados; el techo de la ROG son ~37 tok/s |
| Prefill, lotes de 64 tokens | **~270 tok/s** (237 ms por bloque; el 92 % son los matmul) | **570 tok/s** (pp64); **703** con pp512 en lotes de 64 | ~2× |
| Prefill, lotes de 128 | — (el bloque es de 64: P4) | **980 tok/s** (pp128) | ~3,5× |
| Prompt de 433 tokens + 16 generados | **2,97 s** | — | — |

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
- **Repartir el tiempo del prefill:** `SOSO_PF_OMITIR=mm|gdn|attn|otros|todo` y
  la fila `126 64×5120` de `SOSO_GPU_PERFIL` (µs por bloque en la columna
  `lanzar`).
- **llama.cpp en el host sin el toolkit de NVIDIA en Docker:** monta
  `libcuda.so.*`, `libnvidia-{ptxjitcompiler,nvvm,ml,gpucomp}.so.*` y
  `/dev/nvidia*`, y lanza `/app/llama bench` (la imagen no trae `llama-bench`
  suelto). Con 12 GB de VRAM, pp512 sólo cabe con `-ub 64`.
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
| R0 | Medir llama.cpp con el mismo GGUF en la ROG | Sustituida por R1, normalizando por el pico de cada GPU | — | descartado |
| R1 | llama.cpp en el host (5070 Ti) con el mismo GGUF | La referencia (ver «Dónde estamos») | cifras en el registro | hecho (llama.cpp; soso CUDA del host sin medir) |

### D — Decode

| Id | Tarea | Ganancia estimada | Cierre | Estado |
|---|---|---|---|---|
| D3 | Host por token (~6 ms): muestrear en la GPU y bajar sólo los candidatos en vez de 1 MB de logits; revisar la impresión y las syscalls | hasta ~5 ms/token (≈ +2–3 tok/s) | desglose antes y después; tok/s | pendiente |
| D4 | Eficiencia del matvec: ~36 ms frente a ~26 ideales (~74 % del pico; el MMVQ de llama.cpp ronda el 80–90 %). Primero, marcas de tiempo por lanzamiento dentro del grafo | 4–6 ms/token | perfil por lanzamiento; tok/s | pendiente |
| D5 | Q6_K nativo: `gguf2som` convierte Q6_K a Q8_0 (9 frente a 6,6 bits/peso; `ssm_out` lee 1,7 GB por token donde llama.cpp lee ~1,24). Hecho como `DTYPE_Q6_K`, un Q6_K **reordenado** (216 B por bloque, 6,75 bits/peso): con el de GGML cada hilo leía ~80 B para quedarse con 24 y salía más lento que el Q8_0. Se activa al convertir con `GGUF2SOM_Q6K=1`; el camino CUDA del host no lo lee | host: ssm_out −0,46 GB de VRAM; matvec −5 % frente a Q8_0 (lo frena releer `x`: D4) | reconvertir qwen27 y medir en la ROG. Ojo: los 48 `ssm_out` son los únicos Q6_K (1,60 → 1,27 GB, un 2,8 % de lo que se lee por token), y `/models` sólo se escribe con el importador del kernel (`soso-hf`), así que hay que reimportar el modelo entero | hecho en host; sin medir en placa |
| D6 | Fusiones: gate+up+SwiGLU en un solo kernel; rmsnorm con su multiplicación | <1 ms/token (lanzar ya sólo cuesta ~1,4 ms) | tok/s | pendiente |
| D7 | Quitar el WFI entre matvecs independientes | 0 o peor | — | descartado |
| D8 | Matvec con ≤ 42 registros para tener 6 CTAs/SM | 1 ms **peor** en GA104 | — | descartado |

Con D3, D4 y D5 hechos, el decode quedaría en ~37 ms/token (~27 tok/s).

### P — Prefill

| Id | Tarea | Ganancia estimada | Cierre | Estado |
|---|---|---|---|---|
| P2 | Repartir el tiempo del grafo de prefill (`SOSO_PF_OMITIR`) | matmul 217 de 237 ms por bloque (92 %); todo lo demás junto, ~20 ms; lanzar, <1 ms | reparto en el registro | hecho |
| P3 | `matmul_iq` con tensor cores (`mma.sync` int8, como el MMQ de llama.cpp en Ampere) en vez de `dp4a`, con pasos de 128 columnas | matmul del bloque 217 → 153 ms (−30 %); prefill ~270 → ~370 tok/s | tok/s de prefill | hecho (9b0abe1de) |
| P4 | Embeddings en la GPU (gather desde la tabla Q3_K residente): la ventana de E/S (`IO_MAX` 2,75 MB) limita hoy el bloque a 64 tokens de f32. Ojo: con el `matmul_iq` actual, un bloque de 128 tokens por CTA (`MMQ_FT=128`) sólo ganaba ~7 % en el host, porque lo que pesa es el coste por mma (decodificar y escalar), no releer pesos | por medir con un kernel nuevo | tok/s de prefill | pendiente |
| P5 | Bloques parciales: el último bloque cuesta como 64 tokens aunque lleve menos (49 tokens: 235 ms) | relevante en prompts cortos | tiempo del último bloque | pendiente |
| P6 | El primer bloque costaba ~300 ms frente a ~179: era la subida del estado GDN a cero desde la CPU (~150 MB, 130 ms). Ahora un grafo copia ceros de un búfer de la VRAM | subir estado 130 → 1 ms por petición | `SOSO_PF_TRAZA=1` | hecho |
| P7 | Leer el estado GDN (~150 MB) para la instantánea tras el prefill: 63 ms, más 32 ms del KV. Bajar por DMA a las páginas del proceso (espejo de la subida) salió **más lento**: 126 ms (trozos de 1 MiB esperados uno a uno y páginas de 4 KiB dispersas), descartado. Hecho: una ranura de VRAM (un solo búfer, reservado tras el grafo de prefill: con 96 reservas sueltas el prefill se quedaba sin VRAM) recibe la copia del estado en 1 ms, y el KV del prefill queda pendiente; las dos cosas se bajan al cerrar la sesión. En la ROG, ~87 ms menos hasta el primer token (435 tokens); el total de la petición no cambia | ~87 ms hasta el primer token | `SOSO_PF_TRAZA=1` (`copiar instantánea`, `bajar instantánea`) | hecho (e9dfb1a16) |
| P8 | Atención por bloques para contextos largos (estilo flash attention) | crece con el contexto | prefill de 4k y 8k tokens | pendiente |
| P9 | `matmul_iq`: `ksigns` calculado y la rejilla de IQ3_XXS/IQ3_S en memoria compartida | bloque 173 → 168 ms en la ROG (−3 %) | `mmq_bench.py --modelo --ab` | hecho |
| P10 | `matmul_iq`: el coste por mma. En el host, sin decodificar pesos va un 33 % más rápido y sin el epílogo en coma flotante un 20 %; sin los dos, al 45 % del tiempo. Probado sin ganancia: la tabla `ksigns64` en compartida (+8,6 %, conflictos de banco), accesos a compartida en C en vez de `asm volatile` (±0) . Epílogo entero por paso (Σ k·s en int y una escala float por paso de 128, con `x` a una escala por 128): medido su techo con una variante que no calcula bien (`MMQ_EXP=4`, un IMAD por unidad), sobre la mezcla de qwen27 a T=64: −3,8 % en total, casi todo de Q4_K y Q8_0, que no pueden ir en entero (escala f32 por unidad, término del mínimo); IQ3_XXS, la mayoría de los bytes, −0,1 a −1,7 %. El «−20 % sin epílogo» de antes quitaba también la dependencia de cada mma; lo que manda en IQ3_XXS es decodificar | ~−1–2 % real | `mmq_bench.py --modelo --ab` | descartado |
| P11 | `matmul_iq`: decodificar sale caro porque espera a la memoria global, no por el cálculo (quitar `__vsub4`, que sm_86 emula, sólo dio −0,8 %). Pesos en bruto de IQ3_XXS, IQ3_S y Q8_0, y la `x` de todos, pedidos un paso antes y decodificados después de los mma del paso en curso (con Q4_K, IQ4_XS e IQ2 perdía un 3–9 %: más registros vivos). Y 128 tokens por CTA y por lanzamiento del grafo (`MMQ_FT`, `GSP_MMQ_FT`, `PF_T`), con la ventana de E/S del grafo de 2,75 a 4,75 MiB (128 embeddings f32 + logits) | host: matmul de qwen27 por token −29 %; ROG: bloque de 128 tokens 258 ms frente a 2 × 168 (−23 % por token) | `mmq_bench.py --modelo [--t 128]`, `SOSO_PF_TRAZA=1` | hecho |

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
| 2026-12-09 | 324328289+ | ROG | reparto del prefill, `SOSO_PF_OMITIR`, 435 tokens | por bloque de 64: todo 237 ms; sin matmul 20 ms; sin GDN 216; sin atención 220; sin normas/swiglu 217; sin nada 0,7 |
| 2026-12-09 | — | host 5070 Ti | llama.cpp `server-cuda`, mismo GGUF, `-fa 1` | tg128 31,8 tok/s; pp64 570; pp512 (ub 64) 703; pp128 (ub 128) 980 |
| 2026-12-09 | P3 (sin commit) | host 5070 Ti | `tools/gpu-iq/validar.py`, MMQ con T=256 | `dp4a`: ~32 TOPS; `mma.sync` int8 con pasos de 256 columnas: ~45; con pasos de 128: ~48–52 (IQ2_XS/Q4_K/Q5_K, 38–43). Sin el cálculo, 165 de 291 µs; sólo cargas, 66 |
| 2026-12-09 | D5 (sin commit) | host 5070 Ti | `validar.py`, Q6_K reordenado frente a Q8_0, matvec con `x` cuantizada | 17408×5120: 148 frente a 157 µs; 5120×17408: 153 frente a 159; MMQ 44–55 TOPS; correcto frente a numpy (≤4,4e-7). Con el Q6_K de GGML tal cual, 175–187 µs (peor que Q8_0) |
| 2026-12-09 | 9b0abe1de | ROG | `run`, prompt de 435 tokens + 16, `SOSO_GPU_PERFIL=1`, mismo texto | por bloque de 64: 173 ms (antes 237); sin matmul 20 ms, así que el matmul pasa de 217 a 153 ms (~22 TOPS) |
| 2026-12-09 | P6, P9 (sin commit) | ROG | `run`, 435 tokens + 16, `SOSO_PF_TRAZA=1`, mismo texto | subir estado 130 → 1 ms; bloque de 64 173 → 168 ms; leer KV 32 ms y estado 63 ms; `run` 2537 → 2403 ms (sólo P6) |
| 2026-12-09 | P9 | host 5070 Ti | `mmq_bench.py --modelo` (matmul de qwen27, T = 64) | 74 ms por bloque de 64 tokens (~860 tok/s si sólo fuera el matmul); llama.cpp entero, pp64 570 tok/s en el mismo host |
| 2026-12-10 | P11 | host 5070 Ti | `mmq_bench.py --modelo` | T=64: 73,8 → 69,1 ms con la carga adelantada; T=128 con 128 tokens por CTA: 104,6 ms por bloque (~1220 tok/s si sólo fuera el matmul) |
| 2026-12-10 | P11 | ROG | `run`, 435 tokens + 16, `SOSO_PF_TRAZA=1`, mismo texto | bloque de 128: 254–262 ms (antes 64 en 168); prefill 1190 → 1025 ms (el bloque final de 49 cuesta casi como uno lleno); `run` 2357 → 2177 ms |
