#!/usr/bin/env python3
"""Banco de `gdn_paso` (lxdde/ports/nouveau/gdn_paso.cu) en la GPU del host.

Compara bit a bit contra la misma cuenta de `gdn_step` (crates/soso-llm-core/src/arch.rs) hecha en numpy
con float32 y el mismo orden (cada producto y suma redondeados por separado): estado nuevo y salida
tienen que ser idénticos, no parecidos. Varios pasos seguidos, para que un fallo en la escritura del
estado aparezca en el paso siguiente. Mide también el tiempo con la forma de Qwen3.6 27B.

Uso: python3 tools/gpu-gdn/validar.py      (GPU NVIDIA en el host, libcuda y libnvrtc de pip)
"""
import ctypes, pathlib, sys

import numpy as np

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools/gpu-iq"))
import cubin  # noqa: E402
import validar as V  # noqa: E402  (iniciar, modulo, subir, bajar, cronometrar)


def lanzar(fn, grid, hilos, args):
    keep = [t(v.value if isinstance(v, ctypes.c_uint64) else v) for t, v in args]
    ptrs = (ctypes.c_void_p * len(keep))(*[ctypes.cast(ctypes.byref(k), ctypes.c_void_p) for k in keep])
    V.ok(V.cu.cuLaunchKernel(fn, grid, 1, 1, hilos, 1, 1, 0, None, ptrs, None), "cuLaunchKernel")


def referencia(S, q, k, v, g, beta):
    """gdn_step de una cabeza, en float32 con el orden de la CPU. S: d×d (fila i), se actualiza."""
    d = q.shape[0]
    f = np.float32
    delta = np.zeros(d, f)
    for i in range(d):
        delta = (delta + (S[i] * k[i]).astype(f)).astype(f)
    delta = ((v - (f(g) * delta).astype(f)).astype(f) * f(beta)).astype(f)
    out = np.zeros(d, f)
    for i in range(d):
        ns = ((f(g) * S[i]).astype(f) + (k[i] * delta).astype(f)).astype(f)
        S[i] = ns
        out = (out + (ns * q[i]).astype(f)).astype(f)
    return out


def main():
    nombre, _ = V.iniciar()
    lib, _ = cubin.nvrtc()
    print(f"GPU del host: {nombre}")
    src = (REPO / "lxdde/ports/nouveau/gdn_paso.cu").read_text()
    fn = V.modulo(cubin.compilar(lib, "compute_86", src, 0, ptx=True), b"gdn_paso", False)
    rng = np.random.default_rng(3)
    fallos = 0
    for n_k, n_v, d, pasos in ((2, 4, 32, 3), (16, 48, 128, 3)):
        S = (rng.standard_normal((n_v, d, d)) * 0.05).astype(np.float32)
        dS = V.subir(S)
        Sh = S.copy()
        for paso in range(pasos):
            q = rng.standard_normal((n_k, d)).astype(np.float32) * np.float32(0.1)
            k = rng.standard_normal((n_k, d)).astype(np.float32) * np.float32(0.1)
            v = rng.standard_normal((n_v, d)).astype(np.float32)
            g = rng.uniform(0.8, 1.0, n_v).astype(np.float32)
            beta = rng.uniform(0.1, 0.9, n_v).astype(np.float32)
            ent = np.concatenate([q.ravel(), k.ravel(), v.ravel(), g, beta]).astype(np.float32)
            dE, dO = V.subir(ent), V.subir(np.zeros(n_v * d, np.float32))
            lanzar(fn, -(-n_v // (256 // d)), 256, [(ctypes.c_uint64, dS), (ctypes.c_uint64, dE), (ctypes.c_uint64, dO),
                                (ctypes.c_int, n_k), (ctypes.c_int, n_v), (ctypes.c_int, d)])
            out = V.bajar(dO, n_v * d).reshape(n_v, d)
            ref = np.stack([referencia(Sh[vh], q[vh % n_k], k[vh % n_k], v[vh], g[vh], beta[vh])
                            for vh in range(n_v)])
            Sg = V.bajar(dS, n_v * d * d).reshape(n_v, d, d)
            igual_o = np.array_equal(out.view(np.uint32), ref.view(np.uint32))
            igual_s = np.array_equal(Sg.view(np.uint32), Sh.view(np.uint32))
            bien = igual_o and igual_s
            fallos += not bien
            print(f"n_k={n_k} n_v={n_v} d={d} paso {paso}: salida {'idéntica' if igual_o else 'DISTINTA'}, "
                  f"estado {'idéntico' if igual_s else 'DISTINTO'}"
                  + ("" if igual_o else f" (máx |dif| {np.abs(out - ref).max():.3e})"))
            V.cu.cuMemFree_v2(dE)
            V.cu.cuMemFree_v2(dO)
        if d == 128:
            ent = rng.standard_normal(2 * n_k * d + n_v * d + 2 * n_v).astype(np.float32)
            dE, dO = V.subir(ent), V.subir(np.zeros(n_v * d, np.float32))
            args = [(ctypes.c_uint64, dS), (ctypes.c_uint64, dE), (ctypes.c_uint64, dO),
                    (ctypes.c_int, n_k), (ctypes.c_int, n_v), (ctypes.c_int, d)]
            t = V.cronometrar(lambda: lanzar(fn, -(-n_v // (256 // d)), 256, args), 50)
            mb = n_v * d * d * 4 * 2 / 1e6
            print(f"tiempo {t * 1e3:.1f} µs por paso ({mb / t:.0f} GB/s de estado leído y escrito)")
        V.cu.cuMemFree_v2(dS)
    print("OK" if not fallos else f"FALLOS: {fallos}")
    sys.exit(1 if fallos else 0)


main()
