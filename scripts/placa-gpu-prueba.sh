#!/bin/sh
# Lanza la batería de la GPU (`soso-gpu-prueba`, en Sal) en una placa por SSH y
# junta lo que dijo el kernel mientras corría.
#
#   scripts/placa-gpu-prueba.sh [HOST] [-- ARGS de soso-gpu-prueba]
#
# HOST por defecto `soso` (alias de ~/.ssh/config con la clave de pruebas).
# Ejemplos:
#   scripts/placa-gpu-prueba.sh
#   scripts/placa-gpu-prueba.sh soso -- --rapido --sin-3d
#
# Deja en target/placa/gpu-<fecha>/: salida.txt (la batería), kernel.txt (el log
# del kernel de esa ventana) y resumen.txt. Código de salida: el de la batería
# (número de pruebas fallidas; 100 = sin GPU; 255 = SSH falló).
set -u
host=soso
if [ $# -gt 0 ] && [ "$1" != "--" ]; then
    host=$1
    shift
fi
[ "${1:-}" = "--" ] && shift
args="$*"

cd "$(dirname "$0")/.."
dir="target/placa/gpu-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$dir"
ssh_() {
    ssh -o ConnectTimeout=8 -o BatchMode=yes "$host" "$@"
}

antes=$(ssh_ 'cat /var/log/kernel.log' 2>/dev/null | wc -l)
version=$(ssh_ 'soso-update estado' 2>/dev/null | sed -n 's/^kernel: //p')
echo "placa-gpu-prueba: $host, kernel ${version:-?}, args «$args»"

timeout 1800 ssh -o ConnectTimeout=8 -o BatchMode=yes "$host" "soso-gpu-prueba $args" \
    2>&1 | grep -v '^Connection to .* closed' | tee "$dir/salida.txt"
rc=$(sed -n 's/^sosh: \[soso-gpu-prueba salió con código \([0-9]*\)\]$/\1/p' "$dir/salida.txt" | tail -1)
if ! grep -q '^soso-gpu-prueba: .* pruebas, ' "$dir/salida.txt"; then
    if grep -q 'no hay GPU' "$dir/salida.txt"; then
        rc=100
    else
        rc=255
    fi
fi
rc=${rc:-0}

ssh_ 'cat /var/log/kernel.log' 2>/dev/null | tail -n +"$((antes + 1))" > "$dir/kernel.txt"

{
    echo "host=$host kernel=${version:-?} args=«$args» código=$rc"
    grep -E '^PRUEBA .* (FALLO|SALTA)' "$dir/salida.txt"
    grep -E '^soso-gpu-prueba: .* pruebas' "$dir/salida.txt"
    echo "--- kernel (errores de GPU en la ventana de la prueba)"
    grep -E 'rc: engn|RC_TRIGGERED|no señalizó|desactivado|CUELGA|falló|lanzamientos: media|x en VRAM|NOCAT\[[0-9]+\] texto' \
        "$dir/kernel.txt" | grep -v RAMFC | head -40
} > "$dir/resumen.txt"

echo
cat "$dir/resumen.txt"
echo "placa-gpu-prueba: todo en $dir"
exit "$rc"
