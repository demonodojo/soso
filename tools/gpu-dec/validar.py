#!/usr/bin/env python3
"""Banco de los kernels de decode nativo (lxdde/ports/nouveau/dec_nativo.cu) en la GPU del host, contra la cuenta de la CPU
(crates/soso-llm-core/src/arch.rs y gemm.rs) hecha en numpy. No son bit a bit (las reducciones van en otro orden): se exige un error
relativo pequeño. La atención es la del decode residente de CUDA, ya validada allí; aquí se comprueba que su copia compila y da lo mismo
que una atención de referencia.

Uso: python3 tools/gpu-dec/validar.py
"""
import ctypes, pathlib, sys

import numpy as np

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools/gpu-iq"))
import cubin  # noqa: E402
import validar as V  # noqa: E402

F = np.float32


def lanzar(fn, grid, args, gy=1):
    keep = [t(v.value if isinstance(v, ctypes.c_uint64) else v) for t, v in args]
    ptrs = (ctypes.c_void_p * len(keep))(*[ctypes.cast(ctypes.byref(k), ctypes.c_void_p) for k in keep])
    V.ok(V.cu.cuLaunchKernel(fn, grid, gy, 1, 256, 1, 1, 0, None, ptrs, None), "cuLaunchKernel")


P, I, Fl = ctypes.c_uint64, ctypes.c_int, ctypes.c_float


def cuant(y):
    """`y` cuantizada como `dn_cuant32` (y como `matvec_iq` cuando cuantiza él): int8 y una escala f32 por cada 32."""
    u = y.reshape(-1, 32).astype(F)
    a = np.abs(u).max(axis=1).astype(F)
    ide = np.where(a > 0, F(127.0) / np.where(a > 0, a, F(1)), F(0)).astype(F)
    q = np.rint((u * ide[:, None]).astype(F)).astype(np.int8)
    return np.concatenate([q.view(np.uint8).reshape(-1), (a / F(127.0)).astype(F).view(np.uint8)])


def bajar_bytes(d, n):
    out = np.empty(n, dtype=np.uint8)
    V.ok(V.cu.cuMemcpyDtoH_v2(out.ctypes.data_as(ctypes.c_void_p), d, n), "DtoH")
    return out


def rel(a, b):
    return float(np.abs(a - b).max() / max(np.abs(b).max(), 1e-30))


def main():
    nombre, _ = V.iniciar()
    lib, _ = cubin.nvrtc()
    print(f"GPU del host: {nombre}")
    src = (REPO / "lxdde/ports/nouveau/dec_nativo.cu").read_text()
    ptx = cubin.compilar(lib, "compute_86", src, 0, ptx=True)
    fn = lambda n: V.modulo(ptx, n.encode(), False)  # noqa: E731
    rng = np.random.default_rng(5)
    malos = []

    def comprobar(que, a, b, tol=2e-5):
        e = rel(a, b)
        bien = e <= tol
        print(f"{que}: error relativo {e:.2e} {'OK' if bien else 'MAL'}")
        if not bien:
            malos.append(que)

    def xq(n):
        return V.subir(np.zeros(n + n // 32 * 4, np.uint8))

    def comprobar_q(que, dq, y):
        """La `x` cuantizada que deja el productor tiene que ser, byte a byte, la de su salida f32."""
        got, ref = bajar_bytes(dq, y.size + y.size // 32 * 4), cuant(y)
        bien = np.array_equal(got, ref)
        print(f"{que} cuantizada: {'idéntica' if bien else f'{int((got != ref).sum())} bytes distintos'} {'OK' if bien else 'MAL'}")
        if not bien:
            malos.append(que + " (cuantizada)")

    eps = F(1e-6)
    # rmsnorm (h = 5120, un bloque)
    h = 5120
    x = rng.standard_normal(h).astype(F)
    w = rng.standard_normal(h).astype(F)
    dx, dw, dy = V.subir(x), V.subir(w), V.subir(np.zeros(h, F))
    dq = xq(h)
    lanzar(fn("dn_rmsnorm"), 1, [(P, dx), (P, dw), (P, dy), (I, h), (Fl, eps), (P, dq), (P, 0)])
    ref = x * F(1.0 / np.sqrt(np.mean(x.astype(np.float64) ** 2) + eps)) * w
    comprobar("dn_rmsnorm 5120", V.bajar(dy, h), ref)
    comprobar_q("dn_rmsnorm", dq, V.bajar(dy, h))
    comprobar("dn_rmsnorm deja x intacta sin residuo", V.bajar(dx, h), x, 0)
    # con el residuo: x += r y la norma de la suma
    r = rng.standard_normal(h).astype(F)
    dx2, dr = V.subir(x), V.subir(r)
    lanzar(fn("dn_rmsnorm"), 1, [(P, dx2), (P, dw), (P, dy), (I, h), (Fl, eps), (P, dq), (P, dr)])
    xs = (x + r).astype(F)
    comprobar("dn_rmsnorm con residuo: x += r", V.bajar(dx2, h), xs, 0)
    comprobar("dn_rmsnorm con residuo", V.bajar(dy, h), xs * F(1.0 / np.sqrt(np.mean(xs.astype(np.float64) ** 2) + eps)) * w)
    comprobar_q("dn_rmsnorm con residuo", dq, V.bajar(dy, h))
    # add, swiglu
    b = rng.standard_normal(h).astype(F)
    db = V.subir(b)
    lanzar(fn("dn_add"), (h + 255) // 256, [(P, dx), (P, db), (I, h)])
    comprobar("dn_add", V.bajar(dx, h), x + b, 0)
    up, g = rng.standard_normal(17408).astype(F), rng.standard_normal(17408).astype(F)
    du, dg = V.subir(up), V.subir(g)
    dq = xq(17408)
    lanzar(fn("dn_swiglu"), 17408 // 256, [(P, du), (P, dg), (I, 17408), (P, dq)])
    comprobar("dn_swiglu", V.bajar(du, 17408), (g / (1 + np.exp(-g))) * up)
    comprobar_q("dn_swiglu", dq, V.bajar(du, 17408))
    # conv causal de un paso + SiLU (ker 4, qkv_dim 10240), dos pasos para ver el desplazamiento del estado
    n_k, n_v, d, ker = 16, 48, 128, 4
    qkv = 2 * n_k * d + n_v * d
    cw = (rng.standard_normal((qkv, ker)) * 0.3).astype(F)
    cs = rng.standard_normal((ker - 1, qkv)).astype(F)
    dcs, dcw = V.subir(cs), V.subir(cw)
    dup = V.subir(np.zeros(qkv + 2 * n_v, F))
    hist = cs.copy()
    for paso in range(2):
        xin = rng.standard_normal(qkv).astype(F)
        dxin = V.subir(xin)
        lanzar(fn("dn_gdn_conv"), (qkv + 255) // 256, [(P, dcs), (P, dxin), (P, dcw), (P, dup), (I, qkv), (I, ker)])
        acc = (cw[:, :ker - 1] * hist.T).sum(1) + cw[:, ker - 1] * xin
        ref = acc / (1 + np.exp(-acc))
        hist = np.vstack([hist[1:], xin])
        comprobar(f"dn_gdn_conv paso {paso}", V.bajar(dup, qkv), ref)
        comprobar(f"dn_gdn_conv estado {paso}", V.bajar(dcs, (ker - 1) * qkv).reshape(ker - 1, qkv), hist, 0)
    # prep: normas L2 de q/k (+ escala de q) y decay/beta detrás
    upv = rng.standard_normal(qkv + 2 * n_v).astype(F)
    alpha, braw = rng.standard_normal(n_v).astype(F), rng.standard_normal(n_v).astype(F)
    dt, a = rng.standard_normal(n_v).astype(F), (-np.abs(rng.standard_normal(n_v))).astype(F)
    dup = V.subir(upv)
    lanzar(fn("dn_gdn_prep"), 2 * n_k + 1, [(P, dup), (P, V.subir(alpha)), (P, V.subir(braw)), (P, V.subir(dt)), (P, V.subir(a)),
                                            (I, n_k), (I, n_v), (I, d), (Fl, eps)])
    got = V.bajar(dup, qkv + 2 * n_v)
    ref = upv.copy()
    for hh in range(2 * n_k):
        s = ref[hh * d:(hh + 1) * d]
        s /= np.sqrt((s.astype(np.float64) ** 2).sum() + eps)
        if hh < n_k:
            s /= np.sqrt(d)
    xx = alpha + dt
    sp = np.where(xx > 20, xx, np.log1p(np.exp(xx)))
    ref[qkv:qkv + n_v] = np.exp(sp * a)
    ref[qkv + n_v:] = 1 / (1 + np.exp(-braw))
    comprobar("dn_gdn_prep q/k", got[:2 * n_k * d], ref[:2 * n_k * d])
    comprobar("dn_gdn_prep v intacta", got[2 * n_k * d:qkv], ref[2 * n_k * d:qkv], 0)
    comprobar("dn_gdn_prep decay/beta", got[qkv:], ref[qkv:])
    # salida: rmsnorm por cabeza y puerta silu(z)
    o, z, nw = rng.standard_normal(n_v * d).astype(F), rng.standard_normal(n_v * d).astype(F), rng.standard_normal(d).astype(F)
    do = V.subir(o)
    dq = xq(n_v * d)
    lanzar(fn("dn_gdn_salida"), n_v, [(P, do), (P, V.subir(z)), (P, V.subir(nw)), (I, d), (Fl, eps), (P, dq), (I, n_v * d)])
    oo = o.reshape(n_v, d).astype(np.float64)
    ref = oo / np.sqrt((oo ** 2).mean(1, keepdims=True) + eps) * nw * (z.reshape(n_v, d) / (1 + np.exp(-z.reshape(n_v, d))))
    comprobar("dn_gdn_salida", V.bajar(do, n_v * d).reshape(n_v, d), ref.astype(F))
    comprobar_q("dn_gdn_salida", dq, V.bajar(do, n_v * d))
    # atención: prep + split + combine contra una atención de referencia (Qwen3.6 27B: 24 cabezas, 4 KV, hd 256, rope 64)
    heads, kvh, hd, rope_n, theta = 24, 4, 256, 64, F(1e7)
    group, chunk, max_split = heads // kvh, 1024, 8
    pos = 1500
    kv_dim = kvh * hd
    K = (rng.standard_normal((pos + 1, kv_dim)) * 0.5).astype(np.float16)
    Vv = rng.standard_normal((pos + 1, kv_dim)).astype(np.float16)
    qf = rng.standard_normal(heads * 2 * hd).astype(F)
    kk, vv = rng.standard_normal(kv_dim).astype(F), rng.standard_normal(kv_dim).astype(F)
    qnw, knw = rng.standard_normal(hd).astype(F), rng.standard_normal(hd).astype(F)
    dK, dV = V.subir(K.view(np.uint16)), V.subir(Vv.view(np.uint16))
    dq, dgate, dkst, dvst = (V.subir(np.zeros(n, F)) for n in (heads * hd, heads * hd, kv_dim, kv_dim))
    dyn = V.subir(np.array([pos, pos + 1, 0, 0], np.int32))
    lanzar(fn("dn_attn_prep"), heads + kvh,
           [(P, V.subir(qf)), (P, V.subir(qnw)), (P, V.subir(knw)), (P, V.subir(kk)), (P, V.subir(vv)), (P, dq), (P, dgate), (P, dK), (P, dV),
            (P, dkst), (P, dvst), (P, dyn), (I, heads), (I, kvh), (I, hd), (I, rope_n), (Fl, theta), (Fl, eps)])
    po, pml, att = V.subir(np.zeros(kvh * max_split * 16 * 256, F)), V.subir(np.zeros(kvh * max_split * 16 * 2, F)), V.subir(np.zeros(heads * hd, F))
    ns = (pos + 1 + chunk - 1) // chunk
    lanzar(fn("dn_attn_split"), kvh, [(P, dq), (P, dK), (P, dV), (P, po), (P, pml), (P, dyn), (I, heads), (I, kvh), (I, hd), (I, group),
                                      (I, chunk), (I, max_split)], gy=ns)
    dq_att = xq(heads * hd)
    lanzar(fn("dn_attn_combine"), heads, [(P, po), (P, pml), (P, dgate), (P, att), (P, dyn), (I, kvh), (I, group), (I, hd), (I, chunk),
                                          (I, max_split), (P, dq_att), (I, heads * hd)])

    def norm_rope(v, w):
        v = v.astype(np.float64)
        v = v / np.sqrt((v ** 2).mean() + eps) * w
        out = v.copy()
        for i in range(rope_n // 2):
            ang = pos * float(theta) ** (-2.0 * i / rope_n)
            c, s = np.cos(ang), np.sin(ang)
            out[2 * i], out[2 * i + 1] = v[2 * i] * c - v[2 * i + 1] * s, v[2 * i] * s + v[2 * i + 1] * c
        return out
    Kr = K.astype(np.float64).copy()
    Vr = Vv.astype(np.float64).copy()
    for kh in range(kvh):
        Kr[pos, kh * hd:(kh + 1) * hd] = norm_rope(kk[kh * hd:(kh + 1) * hd], knw).astype(np.float16)
        Vr[pos, kh * hd:(kh + 1) * hd] = vv[kh * hd:(kh + 1) * hd].astype(np.float16)
    ref = np.zeros(heads * hd)
    for hq in range(heads):
        q = norm_rope(qf[hq * 2 * hd:hq * 2 * hd + hd], qnw)
        gt = qf[hq * 2 * hd + hd:(hq + 1) * 2 * hd].astype(np.float64)
        kh = hq // group
        sc = Kr[:, kh * hd:(kh + 1) * hd] @ q / np.sqrt(hd)
        p = np.exp(sc - sc.max())
        p /= p.sum()
        ref[hq * hd:(hq + 1) * hd] = (p @ Vr[:, kh * hd:(kh + 1) * hd]) / (1 + np.exp(-gt))
    comprobar("dn_attn (prep+split+combine) 1501 posiciones", V.bajar(att, heads * hd), ref.astype(F), 3e-3)
    comprobar_q("dn_attn_combine", dq_att, V.bajar(att, heads * hd))
    kgot = V.bajar(dK, (pos + 1) * kv_dim // 2).view(np.uint16).view(np.float16).reshape(pos + 1, kv_dim)
    comprobar("dn_attn_prep fila K nueva", kgot[pos].astype(F), Kr[pos].astype(F), 2e-3)
    print("OK" if not malos else f"FALLOS: {malos}")
    sys.exit(1 if malos else 0)


main()
