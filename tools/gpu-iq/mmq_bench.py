#!/usr/bin/env python3
"""Cronometra sólo `matmul_iq` (el MMQ del prefill) en la GPU del host, sin validar: para iterar rápido sobre el kernel.

    python3 tools/gpu-iq/mmq_bench.py [dtype ...] [--t 64] [--modelo] [--ab OTRO.cu]

Por defecto los tipos que pesan en qwen27-iq3 (IQ3_XXS, Q8_0, Q4_K, IQ3_S, IQ4_XS) con T = 128, que es lo que
lanza el grafo de prefill de la placa. `IQN_EXTRA="-DALGO=1"` pasa definiciones al compilar, como en validar.py.
La corrección la juzga validar.py; esto sólo mide.

`--ab OTRO.cu` compara con otra versión del kernel (p. ej. `git show HEAD:lxdde/ports/nouveau/matvec_iq_nativo.cu`),
con su propio MMQ_SMEM (`--ab-smem N`, por defecto el mismo): las dos se miden alternando en el mismo proceso, que
entre tandas los relojes del portátil bailan más que las diferencias que se buscan.
"""
import ctypes
import os
import sys

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cubin  # noqa: E402
import validar as v  # noqa: E402

# Tokens por CTA del kernel (MMQ_FT; IQN_EXTRA="-DMMQ_FT=128" lo cambia) y su memoria compartida.
FT = int(next((e.split("=")[1] for e in os.environ.get("IQN_EXTRA", "").split() if e.startswith("-DMMQ_FT=")), 128))
SMEM = 64 * (4 * 32 + 16) + 64 * 4 * 16 + FT * (4 * 32 + 16) + FT * (4 * 8 + 8) + 2048
FORMAS = [(17408, 5120), (5120, 17408), (10240, 5120), (5120, 6144)]
GGUF = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../target/hf-cache/unsloth/Qwen3.6-27B-GGUF/"
                    "Qwen3.6-27B-UD-IQ3_XXS.gguf")
# GGML → dtype del kernel (el de `IQN_DTYPE`): Q6_K va como Q8_0 salvo con GGUF2SOM_Q6K=1.
GGML_KERNEL = {18: 18, 21: 21, 22: 22, 17: 17, 23: 23, 12: 12, 13: 13, 14: 8, 8: 8}


def tensores_gguf(q6k):
    """(dtype del kernel, filas, columnas) → cuántas veces, de las matrices de las capas de qwen27 (lo que multiplica el
    prefill: sin token_embd ni output, que van aparte)."""
    import collections
    import struct
    f = open(GGUF, "rb")
    rd = f.read
    u32 = lambda: struct.unpack("<I", rd(4))[0]  # noqa: E731
    u64 = lambda: struct.unpack("<Q", rd(8))[0]  # noqa: E731
    cad = lambda: rd(u64()).decode()  # noqa: E731
    sz = {0: 1, 1: 1, 2: 2, 3: 2, 4: 4, 5: 4, 6: 4, 7: 1, 10: 8, 11: 8, 12: 8}

    def val(t):
        if t == 8:
            cad()
        elif t == 9:
            et, n = u32(), u64()
            for _ in range(n):
                val(et)
        else:
            rd(sz[t])
    assert rd(4) == b"GGUF"
    u32()
    nt, nkv = u64(), u64()
    for _ in range(nkv):
        cad()
        val(u32())
    c = collections.Counter()
    for _ in range(nt):
        n = cad()
        dims = [u64() for _ in range(u32())]
        t = u32()
        u64()
        if not n.startswith("blk.") or len(dims) != 2:
            continue
        k = 14 if (t == 14 and q6k) else GGML_KERNEL.get(t)
        if k is None:
            print(f"  sin kernel: {n} tipo {t}")
            continue
        c[(k, dims[1], dims[0])] += 1
    return c


def medir(fn, dtype, rows, cols, T, tab, rng, fn_b=None, smem_b=None):
    w = v.pesos(rng, dtype, rows, cols)
    if dtype == 14:
        w = v.reordenar_q6k(w)
    dw = v.subir(w)
    rb = cols // 256 * v.TIPOS[dtype][1]
    dx = v.subir(np.concatenate([v.x8_bytes(rng.standard_normal(cols).astype(np.float32)) for _ in range(T)]))
    dy = v.subir(np.zeros(T * rows, np.float32))
    a = [(ctypes.c_uint64, dw), (ctypes.c_uint64, dx), (ctypes.c_uint64, dy), (ctypes.c_int, rows),
         (ctypes.c_int, cols), (ctypes.c_long, rb), (ctypes.c_uint64, tab), (ctypes.c_int, T)]
    grid = ((rows + 63) // 64, (T + FT - 1) // FT)
    # El mínimo de varias tandas: los relojes del portátil bailan un ±8 % entre tandas.
    ta, tb = [], []
    for _ in range(7):
        ta.append(v.cronometrar(lambda: v.lanzar(fn, grid, SMEM, a), 10))
        if fn_b is not None:
            tb.append(v.cronometrar(lambda: v.lanzar(fn_b, grid, smem_b, a), 10))
    for d in (dw, dx, dy):
        v.cu.cuMemFree_v2(d)
    return (min(ta), min(tb)) if fn_b is not None else min(ta)


def main():
    args = [a for a in sys.argv[1:]]
    T = 128
    if "--t" in args:
        i = args.index("--t")
        T = int(args[i + 1])
        del args[i:i + 2]
    modelo = "--modelo" in args
    if modelo:
        args.remove("--modelo")
    src_b, smem_b = None, v.MMQ_SMEM
    if "--ab" in args:
        i = args.index("--ab")
        src_b = open(args[i + 1]).read()
        del args[i:i + 2]
    if "--ab-smem" in args:
        i = args.index("--ab-smem")
        smem_b = int(args[i + 1])
        del args[i:i + 2]
    dtypes = [int(a) for a in args] or [18, 8, 12, 21, 23]
    nombre, _ = v.iniciar()
    lib, _ = cubin.nvrtc()
    tab = v.subir(np.frombuffer(cubin.tablas_blob(), dtype=np.uint8))
    src = cubin.fuente()
    extra = ("-DIQN_HOST",) + tuple(os.environ.get("IQN_EXTRA", "").split())
    rng = np.random.default_rng(7)
    print(f"{nombre}, T={T}, extra={' '.join(extra[1:]) or '-'}")
    total = 0.0
    if src_b is not None:
        tot_a = tot_b = 0.0
        filas = sorted(tensores_gguf(False).items()) if modelo else [((d, r, c), 1) for d in dtypes for r, c in FORMAS]
        mods = {}
        for (dtype, rows, cols), n in filas:
            if dtype not in mods:
                mods[dtype] = tuple(v.modulo(cubin.compilar(lib, "compute_86", t, dtype, extra=extra, ptx=True),
                                             b"matmul_iq") for t in (src, src_b))
            ta, tb = medir(mods[dtype][0], dtype, rows, cols, T, tab, rng, mods[dtype][1], smem_b)
            tot_a += ta * n
            tot_b += tb * n
            print(f"  {v.TIPOS[dtype][0]:8} {rows:6}x{cols:<6} ×{n:3}  nuevo {ta * 1e3:6.1f} µs  otro {tb * 1e3:6.1f} µs"
                  f"  {100 * (ta / tb - 1):+5.1f} %")
        print(f"total: nuevo {tot_a * 1e3:.0f} µs, otro {tot_b * 1e3:.0f} µs ({100 * (tot_a / tot_b - 1):+.1f} %)")
        return
    if modelo:
        mods = {}
        for (dtype, rows, cols), n in sorted(tensores_gguf(os.environ.get("GGUF2SOM_Q6K") == "1").items()):
            if dtype not in mods:
                mods[dtype] = v.modulo(cubin.compilar(lib, "compute_86", src, dtype, extra=extra, ptx=True), b"matmul_iq")
            t = medir(mods[dtype], dtype, rows, cols, T, tab, rng)
            total += t * n
            print(f"  {v.TIPOS[dtype][0]:8} {rows:6}x{cols:<6} ×{n:3}  {t * 1e3:6.1f} µs  "
                  f"{2 * rows * cols * T / t / 1e9:5.1f} TOPS  → {t * n * 1e3:7.1f} µs")
        print(f"bloque de {T} tokens: {total * 1e3:.0f} µs de matmul ({T / total * 1e3:.0f} tok/s si sólo fuera esto)")
        return
    for dtype in dtypes:
        tnombre, blk, _ = v.TIPOS[dtype]
        fn = v.modulo(cubin.compilar(lib, "compute_86", src, dtype, extra=extra, ptx=True), b"matmul_iq")
        linea = []
        for rows, cols in FORMAS:
            t = medir(fn, dtype, rows, cols, T, tab, rng)
            total += t
            linea.append(f"{rows}x{cols} {t * 1e3:6.1f} µs {2 * rows * cols * T / t / 1e9:5.1f} TOPS")
        print(f"{tnombre:8} " + " | ".join(linea))
    print(f"total {total * 1e3:.1f} µs")


if __name__ == "__main__":
    main()
