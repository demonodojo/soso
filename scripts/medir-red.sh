#!/usr/bin/env bash
# Mide la red de una máquina con soso desde este PC, por SSH.
#
#   scripts/medir-red.sh IP_DE_SOSO [opciones]
#   scripts/medir-red.sh --qemu            # contra `cargo xtask run`
#
# Levanta aquí un servidor HTTP con un fichero de prueba y un sumidero TCP, y
# en soso abre dos sesiones SSH: una con `redmon` (una línea por segundo con
# lo que pasa por la tarjeta: KB/s, tramas, pérdidas, hueco de sondeo y, en
# WiFi, los descartes del driver) y otra que baja el fichero con `bajar` y
# sube datos con `bajar --subir`. Deja todo en un informe.
#
# Opciones:
#   -u USUARIO   usuario SSH (soso)
#   -p PUERTO    puerto SSH (22)
#   -i CLAVE     clave privada SSH (la de tu ssh-agent si no se da)
#   -h IP_PC     IP de este PC vista desde soso (se deduce de la ruta)
#   -m MB        tamaño del fichero y de la subida (32)
#   -v VECES     repeticiones de cada medida (2)
#   -t SEGUNDOS  cuánto dura redmon (120; súbelo si la red es muy lenta)
#   -o FICHERO   informe (target/medir-red/informe-FECHA.txt)
#
# Si soso no llega a los puertos 8765/8766 de este PC, abre el cortafuegos
# (p. ej. `sudo ufw allow 8765:8766/tcp`).
set -euo pipefail

RAIZ=$(cd "$(dirname "$0")/.." && pwd)
USUARIO=soso
PUERTO=22
CLAVE=""
IP_PC=""
MB=32
VECES=2
SEGUNDOS=120
INFORME=""
DESTINO=""
BIND=""
if [[ "${1:-}" == "--qemu" ]]; then
    shift
    DESTINO=localhost
    PUERTO=2222
    CLAVE="$RAIZ/target/soso_test_key"
    IP_PC=10.0.2.2
    BIND=127.0.0.1
elif [[ $# -gt 0 && "${1:0:1}" != "-" ]]; then
    DESTINO=$1
    shift
fi
while getopts "u:p:i:h:m:v:t:o:" o; do
    case $o in
        u) USUARIO=$OPTARG ;;
        p) PUERTO=$OPTARG ;;
        i) CLAVE=$OPTARG ;;
        h) IP_PC=$OPTARG ;;
        m) MB=$OPTARG ;;
        v) VECES=$OPTARG ;;
        t) SEGUNDOS=$OPTARG ;;
        o) INFORME=$OPTARG ;;
        *) sed -n '2,25p' "$0"; exit 2 ;;
    esac
done
if [[ -z "$DESTINO" ]]; then
    sed -n '2,25p' "$0"
    exit 2
fi
if [[ -z "$IP_PC" ]]; then
    IP_PC=$(ip route get "$DESTINO" 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -1)
    [[ -n "$IP_PC" ]] || { echo "medir-red: no sé la IP de este PC hacia $DESTINO; usa -h" >&2; exit 1; }
fi
BIND=${BIND:-$IP_PC}

DIR="$RAIZ/target/medir-red"
mkdir -p "$DIR/www"
MARCA=$(date +%Y%m%d-%H%M%S)
INFORME=${INFORME:-"$DIR/informe-$MARCA.txt"}
REDMON_TXT="$DIR/redmon-$MARCA.txt"
FICHERO="$DIR/www/prueba-${MB}m.bin"
[[ -f "$FICHERO" ]] || head -c "$((MB * 1024 * 1024))" /dev/urandom > "$FICHERO"

SSH=(ssh -T -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR
     -o ConnectTimeout=10 -p "$PUERTO")
[[ -n "$CLAVE" ]] && SSH+=(-i "$CLAVE")
SSH+=("$USUARIO@$DESTINO")

PIDS=()
limpiar() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap limpiar EXIT

python3 -m http.server 8765 --bind "$BIND" --directory "$DIR/www" >"$DIR/http.log" 2>&1 &
PIDS+=($!)
# Sumidero TCP: lee hasta el fin de flujo y cierra.
python3 -I - "$BIND" >"$DIR/sumidero.log" 2>&1 <<'PY' &
import socket, sys, threading
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((sys.argv[1], 8766)); s.listen(4)
def tragar(c):
    n = 0
    while True:
        b = c.recv(1 << 16)
        if not b: break
        n += len(b)
    print("recibidos", n, flush=True); c.close()
while True:
    c, _ = s.accept(); threading.Thread(target=tragar, args=(c,), daemon=True).start()
PY
PIDS+=($!)
sleep 1

{
    echo "== medir-red $(date -Iseconds)"
    echo "soso: $USUARIO@$DESTINO:$PUERTO   PC visto desde soso: $IP_PC   fichero: $MB MiB   veces: $VECES"
} | tee "$INFORME"

echo "== redmon ($SEGUNDOS s) en marcha; midiendo…" >&2
printf 'redmon -n %s\nexit\n' "$SEGUNDOS" | "${SSH[@]}" >"$REDMON_TXT" 2>&1 &
REDMON=$!
sleep 3
printf '%s\n' "uname" "ip" \
    "bajar http://$IP_PC:8765/$(basename "$FICHERO") --veces $VECES" \
    "bajar --subir $IP_PC:8766 --mb $MB --veces $VECES" \
    "exit" | "${SSH[@]}" 2>&1 | grep -v '^\$ \|^bienvenido\|^un OS\|^desde live\|^sosh —\|^Connection to' | tee -a "$INFORME" || true
# (ssh sale con 255 cuando soso cierra la sesión: no es un fallo.)
echo "== medidas hechas; esperando a que redmon acabe ($SEGUNDOS s desde el principio)…" >&2
wait "$REDMON" || true
{
    echo
    echo "== redmon (una línea por segundo)"
    grep -v '^\$ \|^bienvenido\|^un OS\|^desde live\|^sosh —\|^Connection to' "$REDMON_TXT" || true
} | tee -a "$INFORME"
echo "informe: $INFORME" >&2
