#!/usr/bin/env python3
"""Kernel nativo `matvec_iq` (i-quants y Q5_K) para el driver GSP: fuente, SASS y tablas.

1. Lee lxdde/ports/nouveau/matvec_iq_nativo.cu (MMVQ: x en int8 y dp4a). Su decodificación es propia; la
   del camino CUDA (matvec_iq.cu, en f32) es la referencia contra la que lo compara tools/gpu-iq/validar.py.
2. Lo compila con NVRTC a un cubin por tipo para sm_86 y rechaza el cubin si trae datos globales,
   bancos de constantes aparte del 0 y el 2, o reubicaciones: el driver sube el `.text` y el banco 2,
   y cualquier otra cosa saldría como lecturas de direcciones que no existen.
3. Emite `sass_iq_<tag>.c` con scripts/l6-g4f-emit-sass.py, `sass_iq.h` con los juegos que haya,
   e `iq_tab_nativo.c` con las tablas en el orden de IQN_OFF_* (las sube gsp_bringup.c a VRAM).

Uso: python3 tools/gpu-iq/cubin.py      (NVRTC_LIB=/ruta/libnvrtc.so.12 para fijar la biblioteca)
"""
import ctypes, glob, os, pathlib, re, struct, subprocess, sys

REPO = pathlib.Path(__file__).resolve().parents[2]
NOUV = REPO / "lxdde/ports/nouveau"
# Sólo Ampere: el QMD v05 de Blackwell (gsp_compute_fill_qmd_grid) aún no programa memoria compartida, y
# este kernel la necesita para `x`.
ARCHS = [("sm_86", "iq_sm86", "GSP_FAM_AMPERE", (12, 0))]

# Orden y tamaño de las tablas en el búfer: tiene que cuadrar con IQN_OFF_* de matvec_iq_nativo.cu.
TABLAS = [("IQ2XS_GRID", "u64", 512), ("IQ2S_GRID", "u64", 1024), ("IQ3XXS_GRID", "u32", 256),
          ("IQ3S_GRID", "u32", 512), ("KSIGNS_IQ2XS", "u8", 128), ("KMASK_IQ2XS", "u8", 8),
          ("KVALUES_IQ4NL", "i8", 16)]
TAM = {"u8": 1, "i8": 1, "u32": 4, "u64": 8}
# Un cubin por tipo (identificador de GGML): ver el comentario de `matvec_iq` en matvec_iq_nativo.cu.
# 12 = Q4_K y 8 = el Q8_0 de soso (escala f32): ver matvec_iq_nativo.cu.
DTYPES = [18, 21, 22, 17, 23, 13, 12, 8, 14]


def nvrtc():
    if os.environ.get("NVRTC_LIB"):
        c = os.environ["NVRTC_LIB"]
        return ctypes.CDLL(c), version(ctypes.CDLL(c))
    pats = [os.path.expanduser("~/.local/share/mise/installs/python/*/lib/python*/site-packages/nvidia/cuda_nvrtc/lib/libnvrtc.so.12"),
            "/home/*/Trabajo/*/*/.venv/lib/python*/site-packages/nvidia/cuda_nvrtc/lib/libnvrtc.so.12",
            "/usr/lib/x86_64-linux-gnu/libnvrtc.so.12", "/usr/local/cuda*/lib64/libnvrtc.so.12"]
    mejor = None
    for p in pats:
        for c in sorted(glob.glob(p)):
            v = version(ctypes.CDLL(c))
            if mejor is None or v > mejor[1]:
                mejor = (c, v)
    if mejor is None:
        sys.exit("no encuentro libnvrtc.so.12 (define NVRTC_LIB)")
    return ctypes.CDLL(mejor[0]), mejor[1]


def version(lib):
    a, b = ctypes.c_int(), ctypes.c_int()
    lib.nvrtcVersion(ctypes.byref(a), ctypes.byref(b))
    return (a.value, b.value)


def fuente():
    return (NOUV / "matvec_iq_nativo.cu").read_text()


def compilar(lib, arch, texto, dtype, extra=(), ptx=False):
    """cubin (o PTX, para la GPU del host) del kernel para un tipo."""
    prog = ctypes.c_void_p()
    assert lib.nvrtcCreateProgram(ctypes.byref(prog), texto.encode(), b"matvec_iq_nativo.cu", 0, None, None) == 0
    opts = [f"--gpu-architecture={arch}".encode(), b"-default-device", b"--std=c++14", f"-DIQN_DTYPE={dtype}".encode()]
    opts += [e.encode() for e in extra]
    arr = (ctypes.c_char_p * len(opts))(*opts)
    r = lib.nvrtcCompileProgram(prog, len(opts), arr)
    n = ctypes.c_size_t()
    lib.nvrtcGetProgramLogSize(prog, ctypes.byref(n))
    log = ctypes.create_string_buffer(n.value)
    lib.nvrtcGetProgramLog(prog, log)
    if log.value.strip():
        sys.stderr.write(log.value.decode())
    if r != 0:
        sys.exit(f"nvrtcCompileProgram {arch} falló ({r})")
    if ptx:
        lib.nvrtcGetPTXSize(prog, ctypes.byref(n))
        buf = ctypes.create_string_buffer(n.value)
        assert lib.nvrtcGetPTX(prog, buf) == 0
        return buf.raw
    lib.nvrtcGetCUBINSize(prog, ctypes.byref(n))
    buf = ctypes.create_string_buffer(n.value)
    assert lib.nvrtcGetCUBIN(prog, buf) == 0
    return buf.raw


def secciones(data):
    shoff, = struct.unpack_from("<Q", data, 0x28)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 0x3A)
    shstr, = struct.unpack_from("<Q", data, shoff + shstrndx * shentsize + 0x18)
    out = []
    for i in range(shnum):
        o = shoff + i * shentsize
        nameoff, tipo = struct.unpack_from("<II", data, o)
        size, = struct.unpack_from("<Q", data, o + 0x20)
        out.append((data[shstr + nameoff:data.find(b"\0", shstr + nameoff)].decode(), tipo, size))
    return out


def comprobar(arch, data):
    malas = []
    for nombre, tipo, size in secciones(data):
        # .rel.debug_frame sólo reubica la información de depuración, que no se carga.
        if (tipo in (4, 9) or nombre.startswith(".rel")) and nombre != ".rel.debug_frame":
            malas.append(nombre)
        # El banco 2 (constantes de 64 bits) sí se carga: lo emite l6-g4f-emit-sass.py y lo enlaza el QMD.
        elif nombre.startswith(".nv.global") or (nombre.startswith(".nv.constant")
                                                 and not nombre.startswith((".nv.constant0", ".nv.constant2"))):
            if size:
                malas.append(nombre)
    if malas:
        sys.exit(f"{arch}: el cubin trae secciones que el driver no carga: {malas}")


def cubin(lib, arch, texto, dtype):
    return compilar(lib, arch, texto, dtype)


def tablas_blob():
    src = (REPO / "crates/sosomodel/src/iq_tablas.rs").read_text()
    blob = bytearray()
    for nombre, ty, n in TABLAS:
        m = re.search(rf"pub static {nombre}: \[(\w+); (\d+)\] = \[(.*?)\];", src, re.S)
        assert m and m.group(1) == ty and int(m.group(2)) == n, nombre
        vals = [int(v.strip().replace("_", ""), 0) for v in m.group(3).replace("\n", " ").split(",") if v.strip()]
        assert len(vals) == n, nombre
        for v in vals:
            blob += (v & ((1 << (8 * TAM[ty])) - 1)).to_bytes(TAM[ty], "little")
    assert len(blob) == 15512, len(blob)
    return bytes(blob)


def tablas_c():
    blob = tablas_blob()
    filas = [" ".join(f"0x{b:02x}," for b in blob[i:i + 16]) for i in range(0, len(blob), 16)]
    (NOUV / "iq_tab_nativo.c").write_text(
        "/* Generado por tools/gpu-iq/cubin.py desde crates/sosomodel/src/iq_tablas.rs — NO EDITAR.\n"
        " * Tablas de los i-quants en el orden de IQN_OFF_* de matvec_iq_nativo.cu. */\n"
        "#include \"sass_iq.h\"\n\n"
        f"const unsigned char gsp_iq_tab[GSP_IQ_TAB_BYTES] = {{\n    " + "\n    ".join(filas) + "\n};\n")


def main():
    lib, ver = nvrtc()
    texto = fuente()
    (REPO / "target/iq-sass").mkdir(parents=True, exist_ok=True)
    (REPO / "target/iq-sass/matvec_iq_nativo.full.cu").write_text(texto)
    hechos = []
    for arch, tag, fam, minimo in ARCHS:
        if ver < minimo:
            print(f"NVRTC {ver[0]}.{ver[1]} no compila {arch}: sin juego {tag}")
            continue
        out = REPO / "target/iq-sass" / arch
        out.mkdir(parents=True, exist_ok=True)
        # Dos kernels por tipo, cada uno en su cubin (el emisor lee el único `.text`): el matvec (MMVQ) y el matmul
        # por mosaicos del prefill (MMQ). El otro se compila como función `__device__` sin usar, que desaparece.
        for dt in DTYPES:
            for k, otro in (("matvec_iq", "matmul_iq"), ("matmul_iq", "matvec_iq")):
                solo = texto.replace(f'extern "C" __global__ void {otro}(', f'static __device__ void {otro}(')
                data = cubin(lib, arch, solo, dt)
                comprobar(f"{arch}/{k}{dt}", data)
                (out / f"{k}{dt}.cubin").write_bytes(data)
        subprocess.run([sys.executable, str(REPO / "scripts/l6-g4f-emit-sass.py"), str(out), arch, tag, fam,
                        str(NOUV / f"sass_{tag}.c")] + [f"matvec_iq{dt}:matvec_iq{dt}" for dt in DTYPES]
                       + [f"matmul_iq{dt}:matmul_iq{dt}" for dt in DTYPES], check=True)
        hechos.append(tag)
    with open(NOUV / "sass_iq.h", "w") as f:
        f.write("/* Generado por tools/gpu-iq/cubin.py — NO EDITAR.\n"
                " * SASS del kernel nativo `matvec_iq` (i-quants y Q5_K), aparte de sass_sets.h para no tocar\n"
                " * los blobs ya validados de los demás kernels. */\n"
                "#ifndef SASS_IQ_H\n#define SASS_IQ_H\n\n#include \"gsp_sass.h\"\n\n"
                "#define GSP_IQ_TAB_BYTES 15512u\nextern const unsigned char gsp_iq_tab[GSP_IQ_TAB_BYTES];\n\n")
        for t in hechos:
            f.write(f"extern const struct gsp_sass_set gsp_sass_set_{t};\n")
        f.write("\n#define GSP_SASS_IQ_SETS { " + "".join(f"&gsp_sass_set_{t}, " for t in hechos) + "}\n")
        f.write(f"#define GSP_SASS_IQ_COUNT {len(hechos)}u\n\n#endif\n")
    tablas_c()
    print(f"OK: juegos {hechos}, tablas iq_tab_nativo.c")


if __name__ == "__main__":
    main()
