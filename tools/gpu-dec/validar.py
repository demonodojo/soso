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
    # ---- prefill por bloques: T tokens por lanzamiento ----
    T = 5
    off = lambda d, b: ctypes.c_uint64(d.value + b)  # noqa: E731
    # rmsnorm con residuo, un token por blockIdx.y: igual bit a bit que T lanzamientos de un token
    xs_ = rng.standard_normal(T * h).astype(F)
    rs_ = rng.standard_normal(T * h).astype(F)
    dxb, drb, dyb, dqb = V.subir(xs_), V.subir(rs_), V.subir(np.zeros(T * h, F)), xq(T * h)
    lanzar(fn("dn_rmsnorm"), 1, [(P, dxb), (P, dw), (P, dyb), (I, h), (Fl, eps), (P, dqb), (P, drb)], gy=T)
    dx1, dy1, dq1 = V.subir(xs_), V.subir(np.zeros(T * h, F)), xq(T * h)
    qb = h + h // 8
    for t in range(T):
        lanzar(fn("dn_rmsnorm"), 1, [(P, off(dx1, t * h * 4)), (P, dw), (P, off(dy1, t * h * 4)), (I, h), (Fl, eps),
                                     (P, off(dq1, t * qb)), (P, off(drb, t * h * 4))])
    comprobar("bloque dn_rmsnorm = token a token", V.bajar(dyb, T * h), V.bajar(dy1, T * h), 0)
    comprobar("bloque dn_rmsnorm residuo", V.bajar(dxb, T * h), V.bajar(dx1, T * h), 0)
    bien = np.array_equal(bajar_bytes(dqb, T * qb), bajar_bytes(dq1, T * qb))
    print(f"bloque dn_rmsnorm cuantizada por token {'OK' if bien else 'MAL'}")
    malos += [] if bien else ["bloque rmsnorm q"]
    # swiglu por bloques
    ffn = 17408
    upb, gb = rng.standard_normal(T * ffn).astype(F), rng.standard_normal(T * ffn).astype(F)
    dub, dgb, dqs = V.subir(upb), V.subir(gb), xq(T * ffn)
    lanzar(fn("dn_swiglu"), ffn // 256, [(P, dub), (P, dgb), (I, ffn), (P, dqs)], gy=T)
    yb = V.bajar(dub, T * ffn)
    comprobar("bloque dn_swiglu", yb, (gb / (1 + np.exp(-gb))) * upb)
    got = bajar_bytes(dqs, T * (ffn + ffn // 8))
    bien = all(np.array_equal(got[t * (ffn + ffn // 8):(t + 1) * (ffn + ffn // 8)], cuant(yb[t * ffn:(t + 1) * ffn])) for t in range(T))
    print(f"bloque dn_swiglu cuantizada por token {'OK' if bien else 'MAL'}")
    malos += [] if bien else ["bloque swiglu q"]
    # conv por bloques contra T pasos de dn_gdn_conv
    dynb = V.subir(np.array([100, 100 + T, T, 0], np.int32))
    up_paso = qkv + 2 * n_v
    xin = rng.standard_normal(T * qkv).astype(F)
    cs0 = rng.standard_normal((ker - 1, qkv)).astype(F)
    dcsb, dcs1 = V.subir(cs0), V.subir(cs0)
    dupb, dup1 = V.subir(np.zeros(T * up_paso, F)), V.subir(np.zeros(T * up_paso, F))
    dxinb = V.subir(xin)
    lanzar(fn("dn_gdn_conv_b"), (qkv + 255) // 256, [(P, dcsb), (P, dxinb), (P, dcw), (P, dupb), (I, qkv), (I, ker), (P, dynb), (I, up_paso)])
    for t in range(T):
        lanzar(fn("dn_gdn_conv"), (qkv + 255) // 256, [(P, dcs1), (P, off(dxinb, t * qkv * 4)), (P, dcw), (P, off(dup1, t * up_paso * 4)),
                                                       (I, qkv), (I, ker)])
    a_, b_ = V.bajar(dupb, T * up_paso).reshape(T, up_paso)[:, :qkv], V.bajar(dup1, T * up_paso).reshape(T, up_paso)[:, :qkv]
    comprobar("bloque dn_gdn_conv_b = token a token", a_, b_, 1e-6)
    comprobar("bloque dn_gdn_conv_b estado", V.bajar(dcsb, (ker - 1) * qkv), V.bajar(dcs1, (ker - 1) * qkv), 0)
    # prep por bloques = token a token
    upb = rng.standard_normal(T * up_paso).astype(F)
    alb, brb = rng.standard_normal(T * n_v).astype(F), rng.standard_normal(T * n_v).astype(F)
    dupb, dup1, dalb, dbrb, ddt, da = V.subir(upb), V.subir(upb), V.subir(alb), V.subir(brb), V.subir(dt), V.subir(a)
    lanzar(fn("dn_gdn_prep"), 2 * n_k + 1, [(P, dupb), (P, dalb), (P, dbrb), (P, ddt), (P, da), (I, n_k), (I, n_v), (I, d), (Fl, eps)], gy=T)
    for t in range(T):
        lanzar(fn("dn_gdn_prep"), 2 * n_k + 1, [(P, off(dup1, t * up_paso * 4)), (P, off(dalb, t * n_v * 4)), (P, off(dbrb, t * n_v * 4)),
                                                (P, ddt), (P, da), (I, n_k), (I, n_v), (I, d), (Fl, eps)])
    comprobar("bloque dn_gdn_prep = token a token", V.bajar(dupb, T * up_paso), V.bajar(dup1, T * up_paso), 0)
    # recurrencia por bloques contra T pasos de gdn_paso (gdn_paso.cu): bit a bit
    paso_fn = V.modulo(cubin.compilar(lib, "compute_86", (REPO / "lxdde/ports/nouveau/gdn_paso.cu").read_text(), 0, ptx=True), b"gdn_paso", False)
    ent = V.bajar(dupb, T * up_paso)  # q/k normalizadas, decay/beta: una entrada realista
    est0 = (rng.standard_normal(n_v * d * d) * 0.1).astype(F)
    deb, de1, dentb = V.subir(est0), V.subir(est0), V.subir(ent)
    dsb, ds1 = V.subir(np.zeros(T * n_v * d, F)), V.subir(np.zeros(T * n_v * d, F))
    lanzar(fn("dn_gdn_paso_b"), n_v, [(P, deb), (P, dentb), (P, dsb), (I, n_k), (I, n_v), (P, dynb), (I, up_paso)])
    for t in range(T):
        lanzar(paso_fn, n_v // 2, [(P, de1), (P, off(dentb, t * up_paso * 4)), (P, off(ds1, t * n_v * d * 4)), (I, n_k), (I, n_v), (I, d)])
    comprobar("bloque dn_gdn_paso_b = gdn_paso token a token", V.bajar(dsb, T * n_v * d), V.bajar(ds1, T * n_v * d), 0)
    comprobar("bloque dn_gdn_paso_b estado", V.bajar(deb, n_v * d * d), V.bajar(de1, n_v * d * d), 0)
    # salida por bloques = token a token
    ob, zb = rng.standard_normal(T * n_v * d).astype(F), rng.standard_normal(T * n_v * d).astype(F)
    dob, do1, dzb = V.subir(ob), V.subir(ob), V.subir(zb)
    nvd = n_v * d
    dqob, dqo1 = xq(T * nvd), xq(T * nvd)
    dnw = V.subir(nw)
    lanzar(fn("dn_gdn_salida"), n_v, [(P, dob), (P, dzb), (P, dnw), (I, d), (Fl, eps), (P, dqob), (I, nvd)], gy=T)
    for t in range(T):
        lanzar(fn("dn_gdn_salida"), n_v, [(P, off(do1, t * nvd * 4)), (P, off(dzb, t * nvd * 4)), (P, dnw), (I, d), (Fl, eps),
                                          (P, off(dqo1, t * (nvd + nvd // 8))), (I, nvd)])
    comprobar("bloque dn_gdn_salida = token a token", V.bajar(dob, T * nvd), V.bajar(do1, T * nvd), 0)
    bien = np.array_equal(bajar_bytes(dqob, T * (nvd + nvd // 8)), bajar_bytes(dqo1, T * (nvd + nvd // 8)))
    print(f"bloque dn_gdn_salida cuantizada {'OK' if bien else 'MAL'}")
    malos += [] if bien else ["bloque gdn_salida q"]
    # atención causal del bloque: T2 tokens nuevos tras pos0 posiciones de caché (uno incompleto de 16 filas)
    T2, pos0 = 7, 300
    Kc = np.zeros((pos0 + T2 + 5, kv_dim), np.float16)
    Vc = np.zeros((pos0 + T2 + 5, kv_dim), np.float16)
    Kc[:pos0] = (rng.standard_normal((pos0, kv_dim)) * 0.5).astype(np.float16)
    Vc[:pos0] = rng.standard_normal((pos0, kv_dim)).astype(np.float16)
    qfb = rng.standard_normal(T2 * heads * 2 * hd).astype(F)
    kkb, vvb = rng.standard_normal(T2 * kv_dim).astype(F), rng.standard_normal(T2 * kv_dim).astype(F)
    dKb, dVb = V.subir(Kc.view(np.uint16)), V.subir(Vc.view(np.uint16))
    dqq, dgg, datt = (V.subir(np.zeros(T2 * heads * hd, F)) for _ in range(3))
    dynp = V.subir(np.array([pos0, pos0 + T2, T2, 0], np.int32))
    Tg = 8  # rejilla para 8 tokens: el último bloque sobra y tiene que no hacer nada
    lanzar(fn("dn_attn_prep_b"), heads + kvh,
           [(P, V.subir(qfb)), (P, V.subir(qnw)), (P, V.subir(knw)), (P, V.subir(kkb)), (P, V.subir(vvb)), (P, dqq), (P, dgg), (P, dKb), (P, dVb),
            (P, dynp), (I, heads), (I, kvh), (I, hd), (I, rope_n), (Fl, theta), (Fl, eps)], gy=Tg)
    dq8 = xq(T2 * heads * hd)
    lanzar(fn("dn_attn_pf"), kvh, [(P, dqq), (P, dKb), (P, dVb), (P, dgg), (P, datt), (P, dynp), (I, heads), (I, kvh), (I, hd), (I, group),
                                   (P, dq8), (I, heads * hd)], gy=(group * Tg + 15) // 16)

    def norm_rope_p(v, w, p_):
        v = v.astype(np.float64)
        v = v / np.sqrt((v ** 2).mean() + eps) * w
        out = v.copy()
        for i in range(rope_n // 2):
            ang = p_ * float(theta) ** (-2.0 * i / rope_n)
            c, s_ = np.cos(ang), np.sin(ang)
            out[2 * i], out[2 * i + 1] = v[2 * i] * c - v[2 * i + 1] * s_, v[2 * i] * s_ + v[2 * i + 1] * c
        return out
    Kr = Kc.astype(np.float64)
    Vr = Vc.astype(np.float64)
    for t in range(T2):
        for kh in range(kvh):
            Kr[pos0 + t, kh * hd:(kh + 1) * hd] = norm_rope_p(kkb[t * kv_dim + kh * hd:t * kv_dim + (kh + 1) * hd], knw, pos0 + t).astype(np.float16)
            Vr[pos0 + t, kh * hd:(kh + 1) * hd] = vvb[t * kv_dim + kh * hd:t * kv_dim + (kh + 1) * hd].astype(np.float16)
    ref = np.zeros(T2 * heads * hd)
    for t in range(T2):
        for hq in range(heads):
            base = t * heads * 2 * hd + hq * 2 * hd
            q = norm_rope_p(qfb[base:base + hd], qnw, pos0 + t)
            gt = qfb[base + hd:base + 2 * hd].astype(np.float64)
            kh = hq // group
            sc = Kr[:pos0 + t + 1, kh * hd:(kh + 1) * hd] @ q / np.sqrt(hd)
            pp = np.exp(sc - sc.max())
            pp /= pp.sum()
            ref[(t * heads + hq) * hd:(t * heads + hq + 1) * hd] = (pp @ Vr[:pos0 + t + 1, kh * hd:(kh + 1) * hd]) / (1 + np.exp(-gt))
    attb = V.bajar(datt, T2 * heads * hd)
    comprobar(f"bloque dn_attn_prep_b + dn_attn_pf ({T2} tokens tras {pos0})", attb, ref.astype(F), 3e-3)
    got = bajar_bytes(dq8, T2 * (heads * hd + heads * hd // 8))
    nq = heads * hd + heads * hd // 8
    bien = all(np.array_equal(got[t * nq:(t + 1) * nq], cuant(attb[t * heads * hd:(t + 1) * heads * hd])) for t in range(T2))
    print(f"bloque dn_attn_pf cuantizada {'OK' if bien else 'MAL'}")
    malos += [] if bien else ["bloque attn_pf q"]
    kgot = bajar_bytes(dKb, Kc.size * 2).view(np.float16).reshape(Kc.shape)
    comprobar("bloque dn_attn_prep_b filas K nuevas", kgot[pos0:pos0 + T2].astype(F), Kr[pos0:pos0 + T2].astype(F), 2e-3)
    comprobar("bloque dn_attn_prep_b no escribe de más", kgot[pos0 + T2:].astype(F), np.zeros_like(kgot[pos0 + T2:], F), 0)
    # última fila
    src_ = rng.standard_normal(T2 * h).astype(F)
    dult = V.subir(np.zeros(h, F))
    lanzar(fn("dn_ultima"), h // 256, [(P, dult), (P, V.subir(src_)), (P, dynp), (I, h)])
    comprobar("dn_ultima", V.bajar(dult, h), src_[(T2 - 1) * h:], 0)
    # f32 por bloques (ssm_alpha/ssm_beta)
    wf = rng.standard_normal((48, h)).astype(F)
    xb = rng.standard_normal((T2, h)).astype(F)
    dyf = V.subir(np.zeros(T2 * 48, F))
    lanzar(fn("dn_mv_b"), 48, [(P, V.subir(wf)), (P, V.subir(xb)), (P, dyf), (I, 48), (I, h)], gy=T2)
    comprobar("dn_mv_b", V.bajar(dyf, T2 * 48).reshape(T2, 48), (xb.astype(np.float64) @ wf.T.astype(np.float64)).astype(F), 1e-5)
    print("OK" if not malos else f"FALLOS: {malos}")
    sys.exit(1 if malos else 0)


main()
