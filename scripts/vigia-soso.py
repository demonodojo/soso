#!/usr/bin/env python3
"""Vigía de soso: sondea una máquina por SSH y redacta incidencias.

Detecta cortes de SSH, reinicios (cambio de boot_id o de uptime), cierres
anómalos por `panic`/`EXCEPTION` y patrones críticos en los logs del guest.
Por cada incidencia escribe un Markdown en `target/vigia-<host>/incidencias/`
con contexto y evidencia; con `--issue` la crea en GitHub vía `gh` (deduplicada
por huella).

Uso:
    ./scripts/vigia-soso.py                       # QEMU, sondeo cada 10 s
    ./scripts/vigia-soso.py --host 192.168.1.50 --port 22
    ./scripts/vigia-soso.py --once                # una pasada y salir
    ./scripts/vigia-soso.py --issue               # además abre issues con gh

Requiere que el servidor SSH de soso admita `exec` (ssh soso 'orden').
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path

RAIZ = Path(__file__).resolve().parent.parent

# Patrones que merecen una incidencia: (clave, expresión, gravedad, título, nota)
PATRONES = [
    ("panic", re.compile(r"!!!\s*panic"), "crash",
     "panic del kernel", "El kernel entró en pánico y el sistema se detuvo."),
    ("excepcion", re.compile(r"EXCEPTION:"), "crash",
     "excepción de CPU en el kernel", "Se produjo una excepción sin recuperar."),
    ("heap-hueco", re.compile(r"heap: HUECO ROTO"), "corrupcion",
     "corrupción del heap (hueco roto)", "Los metadatos del heap están corruptos."),
    ("heap-bins", re.compile(r"heap: ESCRITURA EN bins"), "corrupcion",
     "corrupción del heap (escritura en bins)", "Alguien escribió fuera del bloque asignado."),
    ("heap-desborde", re.compile(r"heap: BLOQUE DESBORDADO"), "corrupcion",
     "desbordamiento de bloque del heap", "Un bloque del heap se desbordó."),
    ("crash-usuario", re.compile(r"crash de usuario:"), "crash-usuario",
     "crash de un programa de usuario", "Un programa de usuario murió de forma anómala."),
    ("wifi-caido", re.compile(r"firmware caído"), "driver",
     "caída del firmware WiFi", "El firmware WiFi se cayó."),
    ("oom", re.compile(r"sin memoria (contigua )?para DMA|sin memoria para conservar"), "memoria",
     "sin memoria en una ruta crítica", "El kernel se quedó sin memoria en una ruta crítica."),
]

MARCADOR = re.compile(r"^##(REL|UNAME|PS|LOG|APP|UPD)$")
CABECERA_ARRANQUE = re.compile(r"arranque\s+([0-9a-fA-F]{16})")
ENCENDIDO = re.compile(r"encendido:\s*(?:(\d+)\s*h\s*)?(?:(\d+)\s*min\s*)?(\d+)\s*s")
VERSION = re.compile(r"^version=(\S+)", re.MULTILINE)
BUILD = re.compile(r"^build=(\S+)", re.MULTILINE)


def ahora() -> str:
    return datetime.now().astimezone().strftime("%Y-%m-%d %H:%M:%S%z")


def ssh_base(args: argparse.Namespace) -> list[str]:
    cmd = [
        "ssh",
        "-i", str(args.key),
        "-p", str(args.port),
        "-o", "BatchMode=yes",
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", f"ConnectTimeout={args.timeout}",
        "-o", "LogLevel=ERROR",
        f"{args.user}@{args.host}",
    ]
    return cmd


def orden_sondeo(args: argparse.Namespace) -> str:
    """Una sola sesión SSH: contexto, procesos y cola de los tres logs."""
    return (
        'printf "##REL\\n"; cat /etc/soso-release; '
        'printf "##UNAME\\n"; uname -a; '
        'printf "##PS\\n"; ps; '
        f'printf "##LOG\\n"; tail -n {args.lineas} /var/log/kernel.log; '
        f'printf "##APP\\n"; tail -n {args.lineas} /var/log/aplicaciones.log; '
        f'printf "##UPD\\n"; tail -n {args.lineas} /var/log/actualizaciones.log'
    )


@dataclass
class Muestra:
    rel: str = ""
    uname: str = ""
    ps: str = ""
    logs: dict[str, list[str]] = field(default_factory=dict)
    version: str = ""
    build: str = ""
    boot_id: str = ""
    uptime_s: int | None = None
    red: str = ""
    memoria: str = ""


def parsear(salida: str) -> Muestra:
    secciones: dict[str, list[str]] = {}
    actual = None
    for linea in salida.splitlines():
        m = MARCADOR.match(linea.strip())
        if m:
            actual = m.group(1)
            secciones.setdefault(actual, [])
            continue
        if actual:
            secciones[actual].append(linea)

    rel = "\n".join(secciones.get("REL", []))
    uname = "\n".join(secciones.get("UNAME", []))
    m = VERSION.search(rel)
    mv = Muestra(
        rel=rel.strip(),
        uname=uname.strip(),
        ps="\n".join(secciones.get("PS", [])).strip(),
        logs={
            "kernel.log": secciones.get("LOG", []),
            "aplicaciones.log": secciones.get("APP", []),
            "actualizaciones.log": secciones.get("UPD", []),
        },
        version=m.group(1) if m else "",
        build=(BUILD.search(rel).group(1) if BUILD.search(rel) else ""),
    )
    for linea in uname.splitlines():
        if linea.startswith("red:"):
            mv.red = linea.split(":", 1)[1].strip()
        elif linea.startswith("memoria:"):
            mv.memoria = linea.split(":", 1)[1].strip()
        elif linea.startswith("encendido:"):
            e = ENCENDIDO.search(linea)
            if e:
                h, mi, s = (int(x or 0) for x in e.groups())
                mv.uptime_s = h * 3600 + mi * 60 + s
    for linea in mv.logs["kernel.log"]:
        c = CABECERA_ARRANQUE.search(linea)
        if c:
            mv.boot_id = c.group(1).lower()
    return mv


@dataclass
class Estado:
    boot_id: str = ""
    version: str = ""
    uptime_s: int | None = None
    vistas: list[str] = field(default_factory=list)   # huellas ya vistas (boot actual)
    caida_desde: float | None = None
    arranque_visto: float | None = None
    issues: dict[str, str] = field(default_factory=dict)

    def cargar(self, ruta: Path) -> None:
        if ruta.exists():
            try:
                d = json.loads(ruta.read_text())
            except (OSError, json.JSONDecodeError):
                return
            for k, v in d.items():
                if hasattr(self, k):
                    setattr(self, k, v)

    def guardar(self, ruta: Path) -> None:
        d = dict(self.__dict__)
        if len(d["vistas"]) > 4000:
            d["vistas"] = d["vistas"][-4000:]
        ruta.write_text(json.dumps(d, indent=2, ensure_ascii=False) + "\n")


def huella(*partes: str) -> str:
    return hashlib.sha1("\x00".join(partes).encode()).hexdigest()[:16]


class Vigia:
    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.base = Path(args.out).expanduser()
        self.incidencias = self.base / "incidencias"
        self.incidencias.mkdir(parents=True, exist_ok=True)
        self.estado = Estado()
        self.estado.cargar(self.base / "estado.json")
        self.orden = orden_sondeo(args)
        self.sesion = ssh_base(args)

    # ---------- sondeo ----------

    def sondear(self) -> tuple[Muestra | None, str]:
        """Devuelve (muestra, error). Muestra None si la máquina no responde."""
        try:
            p = subprocess.run(
                self.sesion + [self.orden],
                capture_output=True,
                text=True,
                timeout=self.args.timeout + 10,
            )
        except subprocess.TimeoutExpired:
            return None, "sin respuesta (timeout de la sesión SSH)"
        except OSError as e:
            return None, f"no pude lanzar ssh: {e}"
        salida = p.stdout or ""
        if "##UNAME" not in salida:
            detalle = (p.stderr or "").strip().splitlines()
            motivo = detalle[-1] if detalle else f"código {p.returncode}"
            return None, f"ssh falló: {motivo}"
        return parsear(salida), ""

    # ---------- detección ----------

    def comprobar_caida(self, ok: bool, error: str) -> list[dict]:
        """Marca inicio/fin de caída. Devuelve incidencias de corte o vuelta."""
        out = []
        if not ok:
            if self.estado.caida_desde is None:
                self.estado.caida_desde = time.time()
                self.log(f"SIN RESPUESTA: {error}")
            return out
        if self.estado.caida_desde is not None:
            dur = time.time() - self.estado.caida_desde
            self.estado.caida_desde = None
            self.log(f"vuelve a responder tras {dur:.0f} s")
            out.append({
                "tipo": "corte",
                "gravedad": "corte",
                "llave": self.estado.boot_id or "sin-boot",
                "titulo": "soso deja de responder por SSH",
                "resumen": f"La máquina no respondió durante {dur:.0f} s.",
                "detalle": [f"Duración del corte: {dur:.0f} s ({dur / 60:.1f} min)."],
            })
        return out

    def comprobar_arranque(self, mv: Muestra) -> list[dict]:
        out = []
        previo = self.estado.boot_id
        # uptime que baja también delata un reinicio (p. ej. sin cabecera de log).
        bajo_uptime = (
            self.estado.uptime_s is not None
            and mv.uptime_s is not None
            and mv.uptime_s + 5 < self.estado.uptime_s
        )
        if previo and (mv.boot_id != previo or bajo_uptime):
            dur = None
            if self.estado.arranque_visto:
                dur = time.time() - self.estado.arranque_visto
            self.log(f"REINICIO: boot {previo} -> {mv.boot_id or '?'}")
            out.append({
                "tipo": "reinicio",
                "gravedad": "reinicio",
                "llave": f"{previo}-{mv.boot_id}",
                "titulo": "soso se reinicia solo",
                "resumen": "Cambió el boot_id del guest: la máquina volvió a arrancar.",
                "detalle": [
                    f"boot_id anterior: {previo}",
                    f"boot_id actual:   {mv.boot_id or 'desconocido'}",
                    f"Uptime actual:    {mv.uptime_s} s" if mv.uptime_s is not None else "",
                ],
                "anterior": previo,
            })
            self.estado.vistas = []  # los logs son por arranque
        self.estado.boot_id = mv.boot_id or self.estado.boot_id
        self.estado.uptime_s = mv.uptime_s
        self.estado.arranque_visto = time.time()
        return out

    def comprobar_patrones(self, mv: Muestra) -> list[dict]:
        out = []
        vistas = set(self.estado.vistas)
        nuevas = set()
        for flujo, lineas in mv.logs.items():
            for linea in lineas:
                h = huella(flujo, linea)
                if h in vistas:
                    continue
                nuevas.add(h)
                for clave, rx, gravedad, titulo, nota in PATRONES:
                    if not rx.search(linea):
                        continue
                    out.append({
                        "tipo": clave,
                        "gravedad": gravedad,
                        "llave": h,
                        "titulo": f"soso: {titulo}",
                        "resumen": linea.strip()[:300],
                        "detalle": [f"Flujo: {flujo}", f"Patrón: {clave}", f"{nota}"],
                        "linea": linea,
                        "flujo": flujo,
                    })
        self.estado.vistas.extend(sorted(nuevas))
        return out

    # ---------- informes ----------

    def contexto(self, mv: Muestra) -> str:
        enc = f"{mv.uptime_s} s" if mv.uptime_s is not None else "desconocido"
        return (
            f"- Host: `{self.args.host}:{self.args.port}`\n"
            f"- Versión: `{mv.version or '?'}` build `{mv.build or '?'}`\n"
            f"- boot_id: `{mv.boot_id or 'desconocido'}`\n"
            f"- Encendido: {enc}\n"
            f"- Red: {mv.red or '?'}\n"
            f"- Memoria: {mv.memoria or '?'}\n"
            f"- Fecha del sondeo: {ahora()}\n"
        )

    def informe(self, inc: dict, mv: Muestra, contiguas: list[str]) -> str:
        detalle = "\n".join(f"- {d}" for d in inc["detalle"] if d)
        evidencia = "\n".join(f"    {l}" for l in contiguas) or "    (sin evidencia)"
        return (
            f"# {inc['titulo']}\n\n"
            f"Detectado por `scripts/vigia-soso.py` el {ahora()}.\n\n"
            f"## Resumen\n\n{inc['resumen']}\n\n"
            f"## Contexto\n\n{self.contexto(mv)}"
            f"\n## Detalle\n\n{detalle}\n\n"
            f"## Evidencia\n\n```\n{evidencia}\n```\n\n"
            f"## Diagnóstico sugerido\n\n"
            f"- Revisar el log completo del guest: `ssh -i <clave> -p {self.args.port} "
            f"{self.args.user}@{self.args.host} 'cat /var/log/kernel.log'`.\n"
            f"- Reproducir en QEMU con `cargo xtask run` y consola serie si es un crash.\n"
            f"- Comprobar si el fallo coincide con un cambio reciente (`git log --oneline -20`).\n\n"
            f"## Checklist\n\n"
            f"- [ ] Confirmar la traza en el log del guest\n"
            f"- [ ] Localizar el origen (kernel / driver / userland)\n"
            f"- [ ] Añadir o ajustar la prueba de regresión\n"
            f"- [ ] Cerrar la incidencia tras verificar el arreglo\n"
        )

    def evidencias(self, mv: Muestra, inc: dict) -> list[str]:
        if "linea" in inc:
            lineas = mv.logs.get(inc["flujo"], [])
            try:
                i = lineas.index(inc["linea"])
            except ValueError:
                return [inc["linea"]]
            ini, fin = max(0, i - 4), min(len(lineas), i + 5)
            return lineas[ini:fin]
        # reinicio/corte: últimas líneas antes de la caída
        return (mv.logs.get("kernel.log") or [])[-15:]

    def registrar(self, inc: dict, mv: Muestra) -> Path:
        marca = datetime.now().strftime("%Y%m%d-%H%M%S")
        fichero = self.incidencias / f"{marca}-{inc['tipo']}-{inc['llave'][:8]}.md"
        texto = self.informe(inc, mv, self.evidencias(mv, inc))
        fichero.write_text(texto, encoding="utf-8")
        self.log(f"INCIDENCIA [{inc['gravedad']}] {inc['titulo']} -> {fichero}")
        if self.args.issue:
            self.abrir_issue(inc, texto)
        return fichero

    def repo_por_defecto(self) -> str:
        try:
            url = subprocess.run(
                ["git", "-C", str(RAIZ), "remote", "get-url", "origin"],
                capture_output=True, text=True, timeout=10,
            ).stdout.strip()
        except (OSError, subprocess.SubprocessError):
            return ""
        m = re.search(r"github\.com[:/]([^/]+/[^/.\s]+)", url)
        return m.group(1) if m else ""

    def abrir_issue(self, inc: dict, cuerpo: str) -> None:
        repo = self.args.repo or self.repo_por_defecto()
        if not repo:
            self.log("--issue: no conozco el repositorio; pasa --repo <owner/nombre>")
            return
        idh = huella(inc["tipo"], inc["llave"])
        if idh in self.estado.issues:
            self.log(f"issue ya abierta ({self.estado.issues[idh]}); no la duplico")
            return
        cmd = [
            "gh", "issue", "create", "--repo", repo,
            "--title", inc["titulo"],
            "--body", cuerpo,
        ]
        if self.args.label:
            for et in self.args.label:
                cmd += ["--label", et]
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
        except (OSError, subprocess.SubprocessError) as e:
            self.log(f"--issue: no pude lanzar gh: {e}")
            return
        if p.returncode != 0:
            self.log(f"--issue: gh falló: {(p.stderr or p.stdout).strip()[:200]}")
            return
        url = (p.stdout or "").strip().splitlines()[-1] if p.stdout else ""
        self.estado.issues[idh] = url
        self.log(f"issue creada: {url}")

    # ---------- bucle ----------

    def log(self, msg: str) -> None:
        print(f"[{ahora()}] {msg}", flush=True)

    def ciclo(self) -> bool:
        mv, error = self.sondear()
        nuevas: list[dict] = []

        if mv is None:
            nuevas += self.comprobar_caida(False, error)
            self.estado.guardar(self.base / "estado.json")
            return False

        nuevas += self.comprobar_caida(True, "")
        nuevas += self.comprobar_arranque(mv)
        nuevas += self.comprobar_patrones(mv)

        if mv.version and mv.version != self.estado.version:
            if self.estado.version:
                self.log(f"versión {self.estado.version} -> {mv.version}")
            self.estado.version = mv.version

        for inc in nuevas:
            try:
                self.registrar(inc, mv)
            except OSError as e:
                self.log(f"no pude escribir la incidencia: {e}")

        self.estado.guardar(self.base / "estado.json")
        self.log(
            f"ok · v{mv.version or '?'} · boot {mv.boot_id or '?'} · "
            f"uptime {mv.uptime_s if mv.uptime_s is not None else '?'} s · "
            f"{sum(len(v) for v in mv.logs.values())} líneas"
        )
        return True

    def ejecutar(self) -> int:
        self.log(
            f"vigilando {self.args.user}@{self.args.host}:{self.args.port} "
            f"cada {self.args.intervalo} s · salida en {self.base}"
        )
        if self.args.once:
            return 0 if self.ciclo() else 1
        try:
            while True:
                self.ciclo()
                time.sleep(self.args.intervalo)
        except KeyboardInterrupt:
            self.log("fin del seguimiento")
            return 0


def main(argv: list[str]) -> int:
    p = argparse.ArgumentParser(
        description="Vigila soso por SSH y redacta incidencias listas para issue.",
    )
    p.add_argument("--host", default="localhost", help="host o IP (def. localhost)")
    p.add_argument("--port", type=int, default=2222, help="puerto SSH (def. 2222, QEMU)")
    p.add_argument("--user", default="soso", help="usuario SSH (def. soso)")
    p.add_argument("--key", default=str(RAIZ / "target" / "soso_test_key"),
                   help="clave privada SSH")
    p.add_argument("--intervalo", type=int, default=10, help="segundos entre sondeos (def. 10)")
    p.add_argument("--timeout", type=int, default=10, help="timeout de conexión (def. 10)")
    p.add_argument("--lineas", type=int, default=200, help="cola de cada log (def. 200)")
    p.add_argument("--out", default="", help="directorio de trabajo (def. target/vigia-<host>)")
    p.add_argument("--once", action="store_true", help="un solo sondeo y salir")
    p.add_argument("--issue", action="store_true", help="crear issues con gh")
    p.add_argument("--repo", default="", help="owner/nombre para las issues (def. origin)")
    p.add_argument("--label", action="append", default=[], help="etiqueta para la issue")
    args = p.parse_args(argv)

    if not args.out:
        args.out = f"target/vigia-{args.host}"
    if not Path(args.key).exists():
        print(f"aviso: no existe la clave {args.key}", file=sys.stderr)
    return Vigia(args).ejecutar()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
