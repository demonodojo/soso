#!/usr/bin/env python3
"""Pruebas host del escritorio (linux, sin syscalls).

Funcionan dentro de soso y desde un repositorio aparte: `SOSO` apunta al
checkout de soso (por defecto el directorio padre de `escritorio/` si es soso, o
`../soso`). De soso se toma el compilador de Sal de `config/sal-version`, el
SDK (`cargo xtask sal-build`) y las fuentes de `rootfs/lib/fonts`, que las
pruebas leen con rutas relativas a esa raíz.
"""
import os
import pathlib
import subprocess
import sys

ESCRITORIO = pathlib.Path(__file__).resolve().parents[1]


def raiz_soso() -> pathlib.Path:
    if "SOSO" in os.environ:
        return pathlib.Path(os.environ["SOSO"]).resolve()
    padre = ESCRITORIO.parent
    if (padre / "config" / "sal-version").is_file():
        return padre
    return (padre.parent / "soso").resolve()


REPO = raiz_soso()


def sal_bin():
    """(compilador, directorio de trabajo) o (None, None).

    Por defecto, la versión publicada de `config/sal-version` que deja
    `cargo xtask sal-build` en `target/sal/v<X.Y.Z>/`: el compilador busca su
    runtime de C en `<directorio actual>/runtime`, así que se compila desde
    `raiz/`, con las fuentes de la etiqueta. Con `SOSO_SAL_SOURCE` (modo
    desarrollo de Sal) se usa ese checkout.
    """
    import json

    if "SOSO_SAL_SOURCE" in os.environ:
        manifest = pathlib.Path(os.environ["SOSO_SAL_SOURCE"]) / "Cargo.toml"
        meta = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(manifest)],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=True,
        )
        target = json.loads(meta.stdout)["target_directory"]
        return pathlib.Path(target) / "release" / "sal", REPO
    version = None
    for linea in (REPO / "config/sal-version").read_text().splitlines():
        if linea.strip().startswith("sal="):
            version = linea.strip()[4:].strip()
    if not version:
        return None, None
    dir_v = REPO / "target" / "sal" / f"v{version}"
    if not ((dir_v / "listo").is_file() or (dir_v / "listo-cross").is_file()):
        return None, None
    return dir_v / "sal", dir_v / "raiz"


SDK = REPO / "target" / "sal" / "sdk"
OUT = ESCRITORIO / "target" / "host"
SKIP = {"bytes_type.sal", "str_type.sal"}


def comprobar_spawn_sin_fds_literales() -> int:
    """Un 0 en stdin/stdout/stderr de spawn_io_* le quita al WM su propio fd."""
    mal = 0
    for f in sorted((ESCRITORIO / "src").glob("*.sal")):
        for n, linea in enumerate(f.read_text().splitlines(), 1):
            if "spawn_io" in linea and "0, 0, 0, fd_kernel_log()" in linea and "fn spawn_io" not in linea:
                print(f"FALLO {f.name}:{n}: spawn con stdio 0,0,0 (usa fd_tty_heredado())", file=sys.stderr)
                mal = 1
    return mal


def main() -> int:
    if comprobar_spawn_sin_fds_literales():
        return 1
    SAL, CWD = sal_bin()
    if SAL is None or not SAL.is_file() or not SDK.is_dir():
        # Sin toolchain no hay nada que compilar: se omite, no se finge un pase.
        print(
            "escritorio host: OMITIDO (falta el toolchain de Sal; "
            "ejecuta cargo xtask sal-build)",
            file=sys.stderr,
        )
        return 1 if os.environ.get("SOSO_REQUIRE_SAL") == "1" else 0
    OUT.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["SAL_SDK"] = str(SDK)
    for src in sorted((ESCRITORIO / "tests").glob("*.sal")):
        if src.name in SKIP:
            continue
        out = OUT / src.stem
        r = subprocess.run(
            [str(SAL), "build", "--release", str(src.resolve()), "-o", str(out.resolve())],
            cwd=CWD,
            env=env,
            capture_output=True,
            text=True,
        )
        if r.returncode != 0:
            print(r.stderr or r.stdout, file=sys.stderr)
            return 1
        run = subprocess.run([str(out)], cwd=REPO, capture_output=True)
        if run.returncode != 0:
            print(f"FALLO {src.name}: código {run.returncode}", file=sys.stderr)
            return 1
        print(f"OK {src.name}")
    print("escritorio host: OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
