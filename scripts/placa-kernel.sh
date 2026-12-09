#!/bin/bash
# Prueba un kernel en una placa instalada sin publicar release.
#
#   scripts/placa-kernel.sh [HOST] [--base MANIFEST] [--sin-compilar] [--reiniciar]
#
# 1. `cargo xtask placa-kernel`: kernel con el perfil de la release y el
#    manifiesto de la versión instalada con otra línea `kernel`.
# 2. Sube los dos ficheros a /tmp/kprueba de la placa por SSH (`cat >`, que
#    también vale con placas anteriores a la 0.3.90, sin scp) y comprueba los tamaños.
# 3. `soso-update comprobar --local`: si algún fichero del rootfs no coincide con
#    el manifiesto base, para sin tocar nada — haría falta el rootfs.pack.
# 4. `soso-update aplicar --local /tmp/kprueba --forzar`: la transacción de
#    siempre; si el kernel no llega a sosh, el arranque siguiente vuelve atrás.
# 5. Con --reiniciar, `reboot` y espera a que vuelva el SSH.
#
# La base por defecto es target/release-soso/v<VERSION>/manifest.txt: tiene que
# ser la release que la placa tiene instalada (`soso-update estado`).
set -u
host=soso
base_args=()
compilar=1
reiniciar=0
if [ $# -gt 0 ] && [ "${1#--}" = "$1" ]; then
    host=$1
    shift
fi
while [ $# -gt 0 ]; do
    case "$1" in
        --base) base_args=(--base "$2"); shift 2 ;;
        --sin-compilar) compilar=0; shift ;;
        --reiniciar) reiniciar=1; shift ;;
        *) echo "opción desconocida: $1" >&2; exit 2 ;;
    esac
done

raiz=$(cd "$(dirname "$0")/.." && pwd)
dir="$raiz/target/placa-kernel"
ssh_o=(-o ConnectTimeout=8 -o BatchMode=yes)
remoto=/tmp/kprueba

en_placa() {
    timeout "${2:-120}" ssh "${ssh_o[@]}" "$host" "$1" 2>&1 | grep -v "^Connection to .* closed"
}

if [ "$compilar" = 1 ]; then
    (cd "$raiz" && cargo xtask placa-kernel "${base_args[@]}") || exit 1
fi
for f in manifest.txt kernel-x86_64; do
    [ -f "$dir/$f" ] || { echo "falta $dir/$f" >&2; exit 1; }
done

instalada=$(en_placa 'soso-update estado' 30 | sed -n 's/^rootfs: \([0-9.]*\).*/\1/p')
base_ver=$(sed -n 's/^version=//p' "$dir/manifest.txt")
echo "placa: rootfs $instalada; base del manifiesto: $base_ver"
if [ -n "$instalada" ] && [ "$instalada" != "$base_ver" ]; then
    echo "la placa tiene $instalada y el manifiesto es de $base_ver: usa --base con el de $instalada" >&2
    exit 1
fi

en_placa "mkdir $remoto" 20 >/dev/null
for f in manifest.txt kernel-x86_64; do
    tam=$(stat -c %s "$dir/$f")
    timeout 300 ssh "${ssh_o[@]}" "$host" "cat > $remoto/$f" < "$dir/$f" 2>/dev/null
    visto=$(en_placa "ls $remoto" 20 | awk -v f="$f" '$NF == f { print $(NF-1) }')
    if [ "$visto" != "$tam" ]; then
        echo "subida de $f incompleta: $visto de $tam B" >&2
        exit 1
    fi
    echo "subido $f ($tam B)"
done

echo "comprobando el rootfs de la placa contra el manifiesto (lee todo el disco)…"
salida=$(en_placa "soso-update comprobar --local $remoto" 900)
echo "$salida" | tail -8
if echo "$salida" | grep -qE "del sistema que (ha|han) cambiado"; then
    echo "hay ficheros del rootfs distintos de la base: hace falta el rootfs.pack; no aplico" >&2
    exit 1
fi

salida=$(en_placa "soso-update aplicar --local $remoto --forzar" 900)
echo "$salida" | tail -12
echo "$salida" | grep -q "listo — reinicia" || { echo "aplicar no armó el kernel" >&2; exit 1; }

if [ "$reiniciar" = 1 ]; then
    en_placa reboot 10 >/dev/null
    echo "reiniciando; espero al SSH…"
    sleep 20
    for _ in $(seq 1 60); do
        if en_placa 'soso-update estado' 15 | grep -q "^kernel:"; then
            en_placa 'soso-update estado' 15 | head -4
            exit 0
        fi
        sleep 5
    done
    echo "la placa no volvió en 5 min" >&2
    exit 1
fi
echo "listo: reinicia la placa para arrancar el kernel de prueba"
