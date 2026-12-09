#!/usr/bin/env python3
"""Banco del kernel nativo `matvec_iq` (MMVQ, matvec_iq_nativo.cu) en la GPU del host.

Para cada tipo, con pesos aleatorios (bytes al azar y escalas f16 razonables) y `x` gaussiana:
  1. Compila el kernel nativo con -DIQN_HOST (la memoria compartida dinámica del cargador de CUDA no
     empieza en 0) y la referencia `iq_matvec` de matvec_iq.cu (decodificación en f32, la del camino CUDA,
     validada contra la CPU).
  2. Compara: el nativo cuantiza `x` a int8 (escala por 32 valores), así que contra la `x` original no es
     exacto. La comprobación de verdad es contra la referencia alimentada con esa misma `x` ya cuantizada
     (`x8`): ahí sólo cambia el orden de las sumas, criterio RMS(error)/RMS(y) < 1e-4. Contra la `x`
     original se informa del ruido de cuantizar (≈0,5 % RMS con `x` gaussiana; se exige < 1 %).
  3. Mide los dos en varias formas de matriz, el nativo con la rejilla que elige el driver (`rejilla`,
     igual que `iq_grid` en gsp_compute.c) y con otras filas por CTA para comparar.

Uso: python3 tools/gpu-iq/validar.py [--rapido]      (GPU NVIDIA en el host, libcuda y libnvrtc de pip)
La GPU del host no es la de la placa: las cifras sirven para comparar kernels, no para predecir tok/s.
"""
import ctypes, os, pathlib, re, sys

import numpy as np

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools/gpu-iq"))
import cubin  # noqa: E402

NOUV = REPO / "lxdde/ports/nouveau"
# id GGML → (nombre, bytes por bloque de 256, desplazamientos de los f16 de escala)
TIPOS = {18: ("IQ3_XXS", 98, (0,)), 21: ("IQ3_S", 110, (0,)), 22: ("IQ2_S", 82, (0,)),
         17: ("IQ2_XS", 74, (0,)), 23: ("IQ4_XS", 136, (0,)), 13: ("Q5_K", 176, (0, 2)),
         12: ("Q4_K", 144, (0, 2)), 8: ("Q8_0", 288, ()), 14: ("Q6_K", 216, ())}
# Q4_K y Q8_0 (el de soso: escala f32 + 32 int8) no están en iq_matvec: su referencia es su kernel en f32.
REF_PROPIA = {12: ("matvec_q4k.cu", b"matvec_q4k"), 8: ("matvec_q80.cu", b"matvec_q80")}
# Q6_K no tiene kernel de referencia en CUDA: los pesos se generan como bloques de GGML (210 B), se descuantizan en numpy
# (dequantize_row_q6_K) y se multiplican en la CPU; al kernel le llega el mismo bloque reordenado (reordenar_q6k, 216 B).
REF_NUMPY = {14}


def reordenar_q6k(g):
    """sosomodel::iq::reordenar_q6_k para todos los bloques: (nb, 210) de GGML → (nb, 216) de soso."""
    nb = g.shape[0]
    ql, qh = g[:, 0:128].astype(np.uint8), g[:, 128:192].astype(np.uint8)
    q = np.empty((nb, 256), np.uint8)
    for n in range(2):
        a, b, h = ql[:, 64 * n:64 * n + 32], ql[:, 64 * n + 32:64 * n + 64], qh[:, 32 * n:32 * n + 32]
        q[:, 128 * n:128 * n + 32] = (a & 15) | ((h & 3) << 4)
        q[:, 128 * n + 32:128 * n + 64] = (b & 15) | (((h >> 2) & 3) << 4)
        q[:, 128 * n + 64:128 * n + 96] = (a >> 4) | (((h >> 4) & 3) << 4)
        q[:, 128 * n + 96:128 * n + 128] = (b >> 4) | (((h >> 6) & 3) << 4)
    s = np.zeros((nb, 216), np.uint8)
    for u in range(8):
        v = q[:, 32 * u:32 * u + 32]
        s[:, 24 * u:24 * u + 16] = (v[:, :16] & 15) | ((v[:, 16:] & 15) << 4)
        for idx in range(32):
            k, b = idx // 4, idx % 4
            s[:, 24 * u + 16 + 4 * (k & 1) + b] |= ((v[:, idx] >> 4) & 3) << (2 * (k >> 1))
    s[:, 192:210] = g[:, 192:210]
    return s


def dequant_q6k(w, rows, cols):
    """`dequantize_row_q6_K`: w son bloques de 210 B → matriz rows × cols en f32."""
    nb = w.shape[0]
    ql, qh = w[:, 0:128].astype(np.int32), w[:, 128:192].astype(np.int32)
    sc = w[:, 192:208].view(np.int8).astype(np.float32)
    d = w[:, 208:210].copy().view(np.float16).astype(np.float32).reshape(nb)
    y = np.empty((nb, 256), np.float32)
    for n in range(2):
        a, b, h = ql[:, 64 * n:64 * n + 32], ql[:, 64 * n + 32:64 * n + 64], qh[:, 32 * n:32 * n + 32]
        qs = [(a & 15) | ((h & 3) << 4), (b & 15) | (((h >> 2) & 3) << 4),
              (a >> 4) | (((h >> 4) & 3) << 4), (b >> 4) | (((h >> 6) & 3) << 4)]
        for k, q in enumerate(qs):
            s = np.repeat(sc[:, 8 * n + 2 * k:8 * n + 2 * k + 2], 16, axis=1)
            y[:, 128 * n + 32 * k:128 * n + 32 * k + 32] = d[:, None] * s * (q - 32).astype(np.float32)
    return y.reshape(rows, cols)
# Memoria compartida de matmul_iq (MMQ_SMEM en matvec_iq_nativo.cu).
MMQ_U = 4
# Tokens por CTA (MMQ_FT; IQN_EXTRA="-DMMQ_FT=128" lo cambia).
MMQ_FT = int(next((e.split("=")[1] for e in os.environ.get("IQN_EXTRA", "").split() if e.startswith("-DMMQ_FT=")), 128))
MMQ_SMEM = 64 * (MMQ_U * 32 + 16) + 64 * MMQ_U * 16 + MMQ_FT * (MMQ_U * 32 + 16) + MMQ_FT * (MMQ_U * 8 + 8) + 2048
FORMAS = [(5120, 5120), (17408, 5120), (5120, 17408), (1024, 5120)]

cu = ctypes.CDLL("libcuda.so.1")


def ok(r, que):
    if r != 0:
        sys.exit(f"{que}: error CUDA {r}")


def iniciar():
    ok(cu.cuInit(0), "cuInit")
    dev = ctypes.c_int()
    ok(cu.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet")
    nombre = ctypes.create_string_buffer(128)
    cu.cuDeviceGetName(nombre, 128, dev)
    sms = ctypes.c_int()
    cu.cuDeviceGetAttribute(ctypes.byref(sms), 16, dev)  # MULTIPROCESSOR_COUNT
    ctx = ctypes.c_void_p()
    ok(cu.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev), "cuCtxCreate")
    return nombre.value.decode(), sms.value


def modulo(ptx, fn_nombre, dinamica=True):
    mod = ctypes.c_void_p()
    ok(cu.cuModuleLoadData(ctypes.byref(mod), ptx + b"\0"), "cuModuleLoadData")
    fn = ctypes.c_void_p()
    ok(cu.cuModuleGetFunction(ctypes.byref(fn), mod, fn_nombre), "cuModuleGetFunction")
    if dinamica:
        ok(cu.cuFuncSetAttribute(fn, 8, 96 * 1024), "MAX_DYNAMIC_SHARED_SIZE")
    return fn


def subir(arr):
    b = np.ascontiguousarray(arr).tobytes()
    d = ctypes.c_uint64()
    ok(cu.cuMemAlloc_v2(ctypes.byref(d), max(len(b), 16)), "cuMemAlloc")
    ok(cu.cuMemcpyHtoD_v2(d, b, len(b)), "HtoD")
    return d


def bajar(d, n):
    out = np.empty(n, dtype=np.float32)
    ok(cu.cuMemcpyDtoH_v2(out.ctypes.data_as(ctypes.c_void_p), d, n * 4), "DtoH")
    return out


def lanzar(fn, grid, smem, args):
    keep = []
    for tipo, v in args:
        keep.append(tipo(v.value if isinstance(v, ctypes.c_uint64) else v))
    ptrs = (ctypes.c_void_p * len(keep))(*[ctypes.cast(ctypes.byref(k), ctypes.c_void_p) for k in keep])
    gx, gy = grid if isinstance(grid, tuple) else (grid, 1)
    ok(cu.cuLaunchKernel(fn, gx, gy, 1, 256, 1, 1, smem, None, ptrs, None), "cuLaunchKernel")


def cronometrar(f, veces):
    e0, e1 = ctypes.c_void_p(), ctypes.c_void_p()
    cu.cuEventCreate(ctypes.byref(e0), 0)
    cu.cuEventCreate(ctypes.byref(e1), 0)
    f()
    ok(cu.cuCtxSynchronize(), "sync")
    cu.cuEventRecord(e0, None)
    for _ in range(veces):
        f()
    cu.cuEventRecord(e1, None)
    ok(cu.cuEventSynchronize(e1), "sync evento")
    ms = ctypes.c_float()
    cu.cuEventElapsedTime(ctypes.byref(ms), e0, e1)
    return ms.value / veces


def pesos(rng, dtype, rows, cols):
    _, blk, f16s = TIPOS[dtype]
    nb = rows * cols // 256
    w = rng.integers(0, 256, size=(nb, blk), dtype=np.uint8)
    for off in f16s:
        d = rng.uniform(0.002, 0.01, size=nb).astype(np.float16)
        w[:, off:off + 2] = d.view(np.uint8).reshape(nb, 2)
    if dtype == 14:  # bloques de GGML con su d f16 en 208: los reordena quien llama (reordenar_q6k)
        w = rng.integers(0, 256, size=(nb, 210), dtype=np.uint8)
        w[:, 208:210] = rng.uniform(0.002, 0.01, size=nb).astype(np.float16).view(np.uint8).reshape(nb, 2)
        return w
    if dtype == 8:  # 8 bloques Q8_0 de 36 B con su escala f32
        w = w.reshape(nb * 8, 36)
        w[:, 0:4] = rng.uniform(0.002, 0.01, size=nb * 8).astype(np.float32).view(np.uint8).reshape(-1, 4)
    return w


def rejilla(rows):
    """Lo mismo que `iq_grid` en gsp_compute.c: 8 filas por CTA hasta 256 CTAs, y a partir de ahí más filas
    por CTA (hasta 32) en vez de más CTAs, porque cada CTA cuantiza `x` entera."""
    return max((rows + 31) // 32, min((rows + 7) // 8, 256))


def x8(x):
    """`x` cuantizada como la cuantiza el kernel (f32, redondeo al par), y vuelta a f32."""
    u = x.reshape(-1, 32)
    a = np.abs(u).max(axis=1, keepdims=True).astype(np.float32)
    ide = np.where(a > 0, np.float32(127.0) / np.where(a > 0, a, 1), 0).astype(np.float32)
    q = np.rint((u * ide).astype(np.float32))
    return (q * (a / np.float32(127.0)).astype(np.float32)).astype(np.float32).reshape(-1)


def x8_bytes(x):
    """`x` cuantizada en el formato de `matvec_iq` con ntok = 0: int8[cols] y una escala f32 por cada 32."""
    u = x.reshape(-1, 32).astype(np.float32)
    a = np.abs(u).max(axis=1).astype(np.float32)
    ide = np.where(a > 0, np.float32(127.0) / np.where(a > 0, a, 1), 0).astype(np.float32)
    q = np.rint((u * ide[:, None]).astype(np.float32)).astype(np.int8)
    return np.concatenate([q.view(np.uint8).reshape(-1), (a / np.float32(127.0)).astype(np.float32).view(np.uint8)])


def max_tok(cols):
    """Lo mismo que `iq_max_tok` en gsp_compute.c: tantos vectores como quepan en 96 KiB de memoria
    compartida, hasta 8 (los acumuladores del kernel)."""
    return max(1, min(8, (96 * 1024) // (cols + cols // 32 * 4)))


def rel(a, b):
    rms = float(np.sqrt(np.mean(b.astype(np.float64) ** 2)))
    return float(np.sqrt(np.mean((a.astype(np.float64) - b) ** 2))) / rms if rms else float("inf")


def fuente_c(nombre):
    txt = (NOUV / nombre).read_text()
    return re.sub(r'#include "([^"]+)"', lambda m: (NOUV / m.group(1)).read_text(), txt)


def fuente_ref():
    txt = (NOUV / "matvec_iq.cu").read_text()
    return txt.replace('#include "iq_tablas.cuh"', (NOUV / "iq_tablas.cuh").read_text())


def main():
    rapido = "--rapido" in sys.argv
    nombre, sms = iniciar()
    lib, _ = cubin.nvrtc()
    print(f"GPU del host: {nombre} ({sms} SM)")
    ref_fn = modulo(cubin.compilar(lib, "compute_86", fuente_ref(), 0, ptx=True), b"iq_matvec")
    tab = subir(np.frombuffer(cubin.tablas_blob(), dtype=np.uint8))
    nat_src = cubin.fuente()
    rng = np.random.default_rng(7)
    fallos = 0
    formas = FORMAS[:1] if rapido else FORMAS
    refs = {d: modulo(cubin.compilar(lib, "compute_86", fuente_c(f), 0, ptx=True), n, False)
            for d, (f, n) in REF_PROPIA.items()}
    for dtype, (tnombre, blk, _) in TIPOS.items():
        ptx_nat = cubin.compilar(lib, "compute_86", nat_src, dtype, extra=("-DIQN_HOST",) + tuple(os.environ.get("IQN_EXTRA", "").split()), ptx=True)
        fn = modulo(ptx_nat, b"matvec_iq")
        fn_mm = modulo(ptx_nat, b"matmul_iq")
        for rows, cols in formas:
            w = pesos(rng, dtype, rows, cols)
            wf = dequant_q6k(w, rows, cols) if dtype in REF_NUMPY else None
            if dtype == 14:
                w = reordenar_q6k(w)
            x = rng.standard_normal(cols).astype(np.float32)
            dw, dx, dx8 = subir(w), subir(x), subir(x8(x))
            dy_ref, dy = subir(np.zeros(rows, np.float32)), subir(np.zeros(rows, np.float32))
            rb = cols // 256 * blk
            ref_args = [(ctypes.c_uint64, dw), (ctypes.c_uint64, dx), (ctypes.c_uint64, dy_ref),
                        (ctypes.c_int, rows), (ctypes.c_int, cols), (ctypes.c_int, dtype), (ctypes.c_long, rb)]
            ref_smem = (cols // 32) * 33 * 4
            if dtype in refs:
                del ref_args[5:]
                ref_smem = 0

            def ref():
                if wf is not None:
                    xh = np.empty(cols, np.float32)
                    ok(cu.cuMemcpyDtoH_v2(xh.ctypes.data_as(ctypes.c_void_p), ref_args[1][1], cols * 4), "bajar x")
                    yh = (wf.astype(np.float64) @ xh.astype(np.float64)).astype(np.float32)
                    ok(cu.cuMemcpyHtoD_v2(dy_ref, yh.tobytes(), rows * 4), "subir y")
                    return
                lanzar(refs.get(dtype, ref_fn), (rows + 7) // 8, ref_smem, ref_args)

            def nat(grid, ntok=1, xs=None, ys=None):
                lanzar(fn, grid, (cols + cols // 32 * 4) * ntok,
                       [(ctypes.c_uint64, dw), (ctypes.c_uint64, xs or dx), (ctypes.c_uint64, ys or dy),
                        (ctypes.c_int, rows), (ctypes.c_int, cols), (ctypes.c_long, rb), (ctypes.c_uint64, tab),
                        (ctypes.c_int, ntok)])

            ref()
            yr = bajar(dy_ref, rows)
            ref_args[1] = (ctypes.c_uint64, dx8)
            ref()
            yr8 = bajar(dy_ref, rows)
            ref_args[1] = (ctypes.c_uint64, dx)
            g0 = rejilla(rows)
            grids = sorted({g0} | {(rows + r - 1) // r for r in (8, 16, 32, 64)})
            yn = None
            for g in grids:  # el resultado no puede depender de la rejilla
                nat(g)
                y = bajar(dy, rows)
                e = rel(y, yr8)
                if yn is None or e > rel(yn, yr8):
                    yn = y
            exacto, ruido = rel(yn, yr8), rel(yn, yr)
            bien = bool(np.isfinite(yn).all()) and exacto < 1e-4 and ruido < 0.01
            # ntok = 0 (el grafo): `x` ya cuantizada en memoria global, un warp por fila. Suma en el mismo orden que
            # con ntok = 1, así que tiene que dar exactamente lo mismo.
            dxq = subir(x8_bytes(x))
            dyq = subir(np.zeros(rows, np.float32))
            lanzar(fn, (rows + 7) // 8, 0,
                   [(ctypes.c_uint64, dw), (ctypes.c_uint64, dxq), (ctypes.c_uint64, dyq), (ctypes.c_int, rows),
                    (ctypes.c_int, cols), (ctypes.c_long, rb), (ctypes.c_uint64, tab), (ctypes.c_int, 0)])
            nat(g0)
            igual_q = bool(np.array_equal(bajar(dyq, rows), bajar(dy, rows)))
            t_q = cronometrar(lambda: lanzar(fn, (rows + 7) // 8, 0,
                                             [(ctypes.c_uint64, dw), (ctypes.c_uint64, dxq), (ctypes.c_uint64, dyq),
                                              (ctypes.c_int, rows), (ctypes.c_int, cols), (ctypes.c_long, rb),
                                              (ctypes.c_uint64, tab), (ctypes.c_int, 0)]), 20)
            cu.cuMemFree_v2(dxq)
            cu.cuMemFree_v2(dyq)
            bien = bien and igual_q
            # Varios vectores por lanzamiento (el matmul del prefill): cada `y` contra la referencia con su
            # propia `x` cuantizada; y el tiempo por vector frente a un matvec.
            nt = max_tok(cols)
            xs = rng.standard_normal(nt * cols).astype(np.float32)
            dxs, dys = subir(xs), subir(np.zeros(nt * rows, np.float32))
            nat(g0, nt, dxs, dys)
            ys = bajar(dys, nt * rows)
            peor_t = 0.0
            for tk in range(nt):
                dxt = subir(x8(xs[tk * cols:(tk + 1) * cols]))
                ref_args[1] = (ctypes.c_uint64, dxt)
                ref()
                yt = bajar(dy_ref, rows)
                peor_t = max(peor_t, rel(ys[tk * rows:(tk + 1) * rows], yt))
                cu.cuMemFree_v2(dxt)
            ref_args[1] = (ctypes.c_uint64, dx)
            bien_t = bool(np.isfinite(ys).all()) and peor_t < 1e-4
            t_nt = cronometrar(lambda: nat(g0, nt, dxs, dys), 20)
            cu.cuMemFree_v2(dxs)
            cu.cuMemFree_v2(dys)
            bien = bien and bien_t
            # MMQ (matmul_iq, el prefill del grafo): `x` ya cuantizada para T tokens seguidos; T no múltiplo de 64
            # para probar el mosaico incompleto. Cada token contra la referencia con su `x` cuantizada.
            T = 100
            xt = rng.standard_normal(T * cols).astype(np.float32)
            dxt8 = subir(np.concatenate([x8_bytes(xt[t * cols:(t + 1) * cols]) for t in range(T)]))
            dyt = subir(np.full(T * rows, np.nan, np.float32))
            args_mm = [(ctypes.c_uint64, dw), (ctypes.c_uint64, dxt8), (ctypes.c_uint64, dyt), (ctypes.c_int, rows),
                       (ctypes.c_int, cols), (ctypes.c_long, rb), (ctypes.c_uint64, tab), (ctypes.c_int, T)]
            grid_mm = ((rows + 63) // 64, (T + MMQ_FT - 1) // MMQ_FT)
            lanzar(fn_mm, grid_mm, MMQ_SMEM, args_mm)
            ym = bajar(dyt, T * rows)
            peor_m = 0.0
            for tk in list(range(0, T, 7)) + [T - 1]:
                dxk = subir(x8(xt[tk * cols:(tk + 1) * cols]))
                ref_args[1] = (ctypes.c_uint64, dxk)
                ref()
                peor_m = max(peor_m, rel(ym[tk * rows:(tk + 1) * rows], bajar(dy_ref, rows)))
                cu.cuMemFree_v2(dxk)
            ref_args[1] = (ctypes.c_uint64, dx)
            bien_m = bool(np.isfinite(ym).all()) and peor_m < 1e-4
            T2 = 256
            dxt2 = subir(np.concatenate([x8_bytes(rng.standard_normal(cols).astype(np.float32)) for _ in range(T2)]))
            dyt2 = subir(np.zeros(T2 * rows, np.float32))
            args_mm2 = list(args_mm)
            args_mm2[1], args_mm2[2], args_mm2[7] = (ctypes.c_uint64, dxt2), (ctypes.c_uint64, dyt2), (ctypes.c_int, T2)
            t_mm = cronometrar(lambda: lanzar(fn_mm, ((rows + 63) // 64, T2 // MMQ_FT), MMQ_SMEM, args_mm2), 10)
            for d in (dxt8, dyt, dxt2, dyt2):
                cu.cuMemFree_v2(d)
            bien = bien and bien_m
            fallos += not bien
            mb = rows * rb / 1e6
            t_ref = cronometrar(ref, 20)
            tiempos = {g: cronometrar(lambda g=g: nat(g), 20) for g in grids}
            print(f"{tnombre:8} {rows:5}x{cols:<5} {'OK ' if bien else 'MAL'} vs x8 {exacto:.1e} ruido {ruido:.4f}  "
                  f"ref {t_ref * 1e3:6.1f} µs ({mb / t_ref:4.0f} GB/s)  nativo {tiempos[g0] * 1e3:6.1f} µs "
                  f"({mb / tiempos[g0]:4.0f} GB/s) ×{t_ref / tiempos[g0]:.1f}  [filas/CTA "
                  + " ".join(f"{(rows + g - 1) // g}:{t * 1e3:.0f}" for g, t in sorted(tiempos.items(), reverse=True))
                  + "]")
            print(f"{'':8} {'':11} x ya cuantizada {'idéntico' if igual_q else 'DISTINTO'}  {t_q * 1e3:6.1f} µs "
                  f"({mb / t_q:4.0f} GB/s)")
            print(f"{'':8} {'':11} ntok={nt} {'OK ' if bien_t else 'MAL'} peor {peor_t:.1e}  "
                  f"{t_nt * 1e3:6.1f} µs = {t_nt * 1e3 / nt:5.1f} µs por vector (matvec {tiempos[g0] * 1e3:.1f})")
            print(f"{'':8} {'':11} MMQ T={T} {'OK ' if bien_m else 'MAL'} peor {peor_m:.1e}  T={T2}: {t_mm * 1e3:7.1f} µs = "
                  f"{t_mm * 1e3 / T2:5.2f} µs por token ({2 * rows * cols * T2 / t_mm / 1e9:5.1f} TOPS)")
            for d in (dw, dx, dx8, dy_ref, dy):
                cu.cuMemFree_v2(d)
    print("OK" if not fallos else f"FALLOS: {fallos}")
    sys.exit(1 if fallos else 0)


if __name__ == "__main__":
    main()
