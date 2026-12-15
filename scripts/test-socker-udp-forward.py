#!/usr/bin/env python3
"""Prueba --publicar-udp desde el host a una VM soso sobre slirp."""
from contextlib import closing
from pathlib import Path
import shutil
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target"


def puerto_libre(tipo):
    with closing(socket.socket(socket.AF_INET, tipo)) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


ssh_port = puerto_libre(socket.SOCK_STREAM)
udp_host_port = puerto_libre(socket.SOCK_DGRAM)
ssh_proc = None
net = (
    f"user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22,"
    f"hostfwd=udp:127.0.0.1:{udp_host_port}-:18603"
)
serial = TARGET / "socker-c9-udp-serie.log"
serial.unlink(missing_ok=True)
vars_file = TARGET / "socker-c9-udp-OVMF_VARS.fd"
shutil.copyfile("/usr/share/OVMF/OVMF_VARS_4M.fd", vars_file)
qemu = subprocess.Popen([
    "qemu-system-x86_64", "-machine", "q35", "-accel", "kvm", "-cpu", "max",
    "-m", "2048", "-smp", "1", "-display", "none", "-monitor", "none",
    "-serial", f"file:{serial}", "-no-reboot", "-snapshot",
    "-drive", "if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd",
    "-drive", f"if=pflash,format=raw,file={vars_file}",
    "-drive", f"format=raw,file={TARGET / 'soso-uefi.img'}",
    "-drive", f"file={TARGET / 'soso-data.img'},format=raw,if=none,id=data0",
    "-device", "virtio-blk-pci,drive=data0",
    "-netdev", net, "-device", "virtio-net-pci,netdev=net0",
], cwd=ROOT)


def ssh(command):
    return subprocess.run([
        "ssh", "-T", "-i", str(TARGET / "soso_test_key"), "-p", str(ssh_port),
        "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=5", "soso@127.0.0.1", command,
    ], check=True, capture_output=True, timeout=30, text=True).stdout.strip()


try:
    for _ in range(120):
        if qemu.poll() is not None:
            raise RuntimeError(f"QEMU salió con {qemu.returncode}")
        if serial.exists() and "sosh —" in serial.read_text(errors="replace"):
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("sosh no arrancó")

    for _ in range(40):
        try:
            ssh("echo C9_SSH_LISTO")
            break
        except subprocess.CalledProcessError:
            time.sleep(0.5)
    else:
        raise RuntimeError("SSH no quedó listo")

    ssh_proc = subprocess.Popen([
        "ssh", "-T", "-i", str(TARGET / "soso_test_key"), "-p", str(ssh_port),
        "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=5", "soso@127.0.0.1",
        "socker run --name udpentrada --red propia --publicar-udp 18603:18504 soso-minimal socker-prueba udp-escucha-propia 30",
    ], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    time.sleep(2)
    if ssh_proc.poll() is not None:
        salida = ssh_proc.communicate()[0].decode(errors="replace")
        raise RuntimeError(f"el servidor UDP acabó al arrancar: {salida!r}")

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as cliente:
        cliente.settimeout(5)
        enviado = b"C9 desde el host"
        cliente.sendto(enviado, ("127.0.0.1", udp_host_port))
        recibido, _ = cliente.recvfrom(128)
        if recibido != enviado:
            raise RuntimeError(f"eco UDP distinto: {recibido!r}")

    ssh_proc.terminate()
    salida = ssh_proc.communicate(timeout=5)[0].decode(errors="replace")
    ssh_proc = None
    if "UDPPUBLICADO_LISTO" not in salida:
        raise RuntimeError(f"el servidor UDP del contenedor no confirmó el bind: {salida!r}")
    print("UDP publicado desde fuera de QEMU OK")
finally:
    if ssh_proc is not None:
        ssh_proc.terminate()
        ssh_proc.wait(timeout=5)
    qemu.terminate()
    qemu.wait(timeout=10)
