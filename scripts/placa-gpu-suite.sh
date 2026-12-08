#!/bin/bash
# Suite de la GPU en una placa con NVIDIA, por SSH: lo que hay que pasar tras cada
# release que toque el driver, el offload de soso-llm o `ask`.
#
#   scripts/placa-gpu-suite.sh [HOST] [opciones]
#
#   --rapido           batería sin las matrices grandes
#   --sin-3d           batería sin el clear 3D
#   --sin-ask          no lanza `ask` (la fase más larga)
#   --solo FASE        sólo una fase: bateria | driver | ps | ask
#   --pregunta "…"     texto para `ask` (por defecto, una cuenta corta)
#   --plazo-ask S      tope total de `ask` en segundos (900)
#   --quieto S         sin líneas nuevas en aplicaciones.log ni salida durante S
#                      segundos = cuelgue (240; el prefill escribe cada pocos tokens)
#   --min-toks X       falla si `ask` genera a menos de X tok/s (sin mínimo)
#
# Fases:
#   bateria  `soso-gpu-prueba` (scripts/placa-gpu-prueba.sh): todo exacto; si la
#            placa anuncia `quant_caps` & 1, las pruebas IQ3_XXS/IQ3_S no pueden
#            salir SALTA; y en Ampere el bit tiene que estar.
#   driver   el log del kernel de este arranque: pool VRAM=sí, `matvec_iq … disponible`
#            y tablas en VRAM (Ampere), cada `diag … OK`, y ni un CUELGA/RC.
#   ps       `ps` deja en el log una línea `ps: cpu=` por core (diagnóstico de
#            cuelgues de 0.3.79): sin ella, la fase `ask` no podría explicar uno.
#   ask      una pregunta de verdad con vigilante. Mide prefill, tok/s y capas en
#            GPU (plan de carga, `capa N/M … on_gpu=`). Si se para, saca `ps` dos
#            veces y las líneas `ps: cpu=` antes de cortar.
#
# Deja todo en target/placa/suite-<fecha>/ (resumen.txt al final). Código de
# salida: número de fases con FALLO (255 = sin SSH).
set -u
host=soso
args_bateria=""
sin_ask=0
solo=""
pregunta="Responde sólo con el número, sin explicar: ¿cuánto es 17 más 25?"
plazo_ask=900
quieto=240
min_toks=""
if [ $# -gt 0 ] && [ "${1#--}" = "$1" ]; then
    host=$1
    shift
fi
while [ $# -gt 0 ]; do
    case "$1" in
        --rapido|--sin-3d) args_bateria="$args_bateria $1" ;;
        --sin-ask) sin_ask=1 ;;
        --solo) solo=$2; shift ;;
        --pregunta) pregunta=$2; shift ;;
        --plazo-ask) plazo_ask=$2; shift ;;
        --quieto) quieto=$2; shift ;;
        --min-toks) min_toks=$2; shift ;;
        *) echo "placa-gpu-suite: opción desconocida «$1»" >&2; exit 2 ;;
    esac
    shift
done

cd "$(dirname "$0")/.."
dir="target/placa/suite-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$dir"
resumen="$dir/resumen.txt"
: > "$resumen"
fallos=0

ssh_() {
    ssh -o ConnectTimeout=8 -o BatchMode=yes "$host" "$@" 2>&1 | grep -v '^Connection to .* closed'
}
nota() {
    echo "$*" | tee -a "$resumen"
}
# fase NOMBRE OK|FALLO|SALTA "detalle"
fase() {
    nota "FASE $1 $2 — $3"
    [ "$2" = FALLO ] && fallos=$((fallos + 1))
    return 0
}
toca() {
    [ -z "$solo" ] || [ "$solo" = "$1" ]
}
# Nunca `cat` de un log entero: por SSH una salida de cientos de KiB llega cortada (en
# múltiplos de 4096, distinta en cada lectura; 0.3.79) y faltan justo las líneas del
# final. Se cuenta con `wc -l` y se trae sólo lo que casa con `rg -n`.
lineas_log() {
    ssh_ "wc -l /var/log/$1" | awk '/\/var\/log/ {print $1; exit}'
}
# log_rg FICHERO PATRÓN [DESDE]: líneas de /var/log/FICHERO que casan con PATRÓN (regex
# de rg, sin comillas dobles) y cuyo número es mayor que DESDE. Si el log ha rotado
# (tiene menos líneas que DESDE), todo lo que case.
log_rg() {
    local desde=${3:-0} total
    total=$(lineas_log "$1")
    [ "${total:-0}" -lt "$desde" ] && desde=0
    ssh_ "rg -n \"$2\" /var/log/$1" \
        | awk -v d="$desde" -F: '/^[0-9]+:/ && $1 + 0 > d {sub(/^[0-9]+:/, ""); print}'
}
# Número de la línea donde empieza este arranque en kernel.log (0 si ya rotó).
inicio_arranque() {
    ssh_ 'rg -n "logfs: /var/log activo" /var/log/kernel.log' | awk -F: '/^[0-9]+:/ {n = $1} END {print n + 0}'
}

if ! ssh_ 'echo vivo' | grep -q vivo; then
    echo "placa-gpu-suite: $host no contesta por SSH" >&2
    exit 255
fi
version=$(ssh_ 'soso-update estado' | sed -n 's/^kernel: //p')
nota "placa-gpu-suite: $host, kernel ${version:-?}, $(date '+%F %T')"

# Log del kernel de ESTE arranque: desde la última `logfs: /var/log activo` (las líneas
# del compute, `matvec_iq` incluida, salen ANTES de `gpu: NVIDIA detectada`).
inicio=$(inicio_arranque)
log_rg kernel.log 'gpu: NVIDIA detectada' "$((inicio - 1))" > "$dir/kernel-gpu.txt"
# `chipset Some(N)`: NV_PMC_BOOT_0 entero; la arquitectura es (N & 0x1ff00000) >> 20, como nouveau (GA10x = 0x170..0x17f,
# GB20x = 0x1b0..). 0xb74000a1 → 0x174, la RTX 3080 Laptop de la ROG.
chipset=$(tail -1 "$dir/kernel-gpu.txt" | sed -n 's/.*chipset Some(\([0-9]*\)).*/\1/p')
ampere=0
arch="?"
if [ -n "$chipset" ]; then
    arch=$(printf 0x%x $(((chipset & 0x1ff00000) >> 20)))
    if [ $(((chipset & 0x1ff00000) >> 20)) -ge $((0x170)) ] && [ $(((chipset & 0x1ff00000) >> 20)) -le $((0x17f)) ]; then
        ampere=1
    fi
fi
nota "chipset ${arch} (ampere=$ampere)"

# ------------------------------------------------------------------ bateria
quant_caps=""
if toca bateria; then
    # shellcheck disable=SC2086
    scripts/placa-gpu-prueba.sh "$host" -- $args_bateria > "$dir/bateria.txt" 2>&1
    rc=$?
    quant_caps=$(sed -n 's/^MEDIDA info .* quant_caps=\([0-9]*\).*/\1/p' "$dir/bateria.txt" | tail -1)
    total=$(grep -E '^soso-gpu-prueba: .* pruebas' "$dir/bateria.txt" | tail -1)
    iq_ok=$(grep -cE '^PRUEBA matvec-iq3(xxs|s)-.* OK' "$dir/bateria.txt")
    iq_salta=$(grep -cE '^PRUEBA matvec-iq3(xxs|s)-.* SALTA' "$dir/bateria.txt")
    # Baterías anteriores a 0.3.80 no imprimen `quant_caps`: se deduce de las pruebas IQ
    # (sólo corren con el bit puesto; sin él salen SALTA).
    if [ -z "$quant_caps" ] && [ $((iq_ok + iq_salta)) -gt 0 ]; then
        if [ "$iq_salta" -eq 0 ]; then quant_caps=1; else quant_caps=0; fi
        nota "  (quant_caps deducido de las pruebas IQ: $quant_caps)"
    fi
    grep -E '^MEDIDA matvec-' "$dir/bateria.txt" \
        | sed -E 's/^MEDIDA (matvec-[^ ]*) en=([a-z]*) lanzamiento_us media=([0-9]*) min=([0-9]*).*/  \1 en=\2 media=\3us min=\4us/' \
        >> "$resumen"
    if [ "$rc" -eq 100 ]; then
        fase bateria FALLO "la placa dice que no hay GPU"
    elif [ "$rc" -ne 0 ]; then
        fase bateria FALLO "código $rc; ${total:-sin línea final} (ver $dir/bateria.txt)"
        grep -E '^PRUEBA .* FALLO' "$dir/bateria.txt" | sed 's/^/  /' | tee -a "$resumen"
    elif [ "${quant_caps:-0}" -ne 0 ] && [ "$iq_salta" -ne 0 ]; then
        fase bateria FALLO "quant_caps=$quant_caps pero $iq_salta pruebas IQ salieron SALTA"
    elif [ "$ampere" -eq 1 ] && [ "${quant_caps:-0}" -eq 0 ]; then
        fase bateria FALLO "Ampere sin GPU_QUANT_IQ (quant_caps=${quant_caps:-?}): matvec_iq no cargó o faltan las tablas"
    else
        fase bateria OK "$total; quant_caps=${quant_caps:-?}, IQ exactas=$iq_ok"
    fi
fi

# ------------------------------------------------------------------ driver
if toca driver; then
    inicio=$(inicio_arranque)
    log_rg kernel.log 'gpu: NVIDIA detectada|nouveau-lx: compute|nouveau-lx: diag|RC_TRIGGERED|rc: engn|no señalizó|offload GPU desactivado' \
        "$((inicio - 1))" > "$dir/kernel-arranque.txt"
    k="$dir/kernel-arranque.txt"
    problemas=""
    if ! grep -q 'gpu: NVIDIA detectada' "$k"; then
        problemas="$problemas; no hay línea «gpu: NVIDIA detectada» en este arranque (¿kernel.log rotado?)"
    elif ! grep -q 'pool VRAM=sí' "$k"; then
        problemas="$problemas; pool VRAM=no"
    fi
    if [ "$ampere" -eq 1 ]; then
        grep -q 'matvec_iq (i-quants, Q5_K) disponible' "$k" \
            || problemas="$problemas; matvec_iq no disponible"
        grep -q 'tablas de i-quants en VRAM sí' "$k" \
            || problemas="$problemas; tablas de i-quants no subidas (se suben con el primer cómputo: corre antes la batería)"
    fi
    diag_ok=$(grep -c 'nouveau-lx: diag .*: OK' "$k")
    diag_mal=$(grep -E 'nouveau-lx: diag .*CUELGA' "$k")
    rc_mal=$(grep -E 'RC_TRIGGERED|rc: engn|no señalizó|offload GPU desactivado' "$k" | grep -v RAMFC | head -5)
    [ -n "$diag_mal" ] && problemas="$problemas; diag con CUELGA"
    [ -n "$rc_mal" ] && problemas="$problemas; errores de canal/RC"
    grep -E 'gpu: NVIDIA detectada|matvec_iq|tablas de i-quants|nouveau-lx: diag ' "$k" | sed 's/^/  /' >> "$resumen"
    [ -n "$diag_mal$rc_mal" ] && printf '%s\n%s\n' "$diag_mal" "$rc_mal" | sed 's/^/  ! /' >> "$resumen"
    if [ -n "$problemas" ]; then
        fase driver FALLO "${problemas#; }"
    else
        fase driver OK "pool VRAM=sí, $diag_ok diag OK, sin CUELGA ni RC"
    fi
fi

# ------------------------------------------------------------------ ps
if toca ps; then
    antes=$(lineas_log kernel.log)
    ssh_ 'ps' > "$dir/ps.txt"
    sleep 3  # logfs vuelca cada 2 s
    log_rg kernel.log 'ps: ' "$antes" > "$dir/ps-kernel.txt"
    cores=$(grep -c 'ps: cpu=' "$dir/ps-kernel.txt")
    if [ "$cores" -eq 0 ]; then
        fase ps FALLO "ninguna línea «ps: cpu=» en kernel.log (¿kernel anterior a 0.3.79?)"
    else
        fase ps OK "$cores cores con muestra de rip"
    fi
fi

# ------------------------------------------------------------------ ask
if toca ask && [ "$sin_ask" -eq 0 ]; then
    apps0=$(lineas_log aplicaciones.log)
    kern0=$(lineas_log kernel.log)
    salida="$dir/ask-salida.txt"
    : > "$salida"
    # sosh pasa el texto de detrás de `ask ` literal al modelo: sin comillas.
    t0=$(date +%s)
    ssh -o ConnectTimeout=8 -o BatchMode=yes -o ServerAliveInterval=30 "$host" "ask $pregunta" \
        > "$salida" 2>&1 &
    pid=$!
    ult_apps=$apps0
    ult_bytes=0
    ult_cambio=$t0
    colgado=0
    while kill -0 "$pid" 2>/dev/null; do
        sleep 15
        ahora=$(date +%s)
        n_apps=$(lineas_log aplicaciones.log)
        n_bytes=$(wc -c < "$salida")
        if [ "$n_apps" != "$ult_apps" ] || [ "$n_bytes" != "$ult_bytes" ]; then
            ult_apps=$n_apps
            ult_bytes=$n_bytes
            ult_cambio=$ahora
        fi
        if [ $((ahora - ult_cambio)) -ge "$quieto" ]; then
            colgado=1
            nota "ask: $quieto s sin progreso — saco ps y corto"
            k1=$(lineas_log kernel.log)
            ssh_ 'ps' > "$dir/ask-cuelgue-ps1.txt"
            sleep 10
            ssh_ 'ps' > "$dir/ask-cuelgue-ps2.txt"
            sleep 3
            log_rg kernel.log 'ps: |nouveau-lx|gpu:' "$k1" > "$dir/ask-cuelgue-kernel.txt"
            break
        fi
        if [ $((ahora - t0)) -ge "$plazo_ask" ]; then
            nota "ask: plazo de $plazo_ask s agotado con progreso — corto"
            break
        fi
    done
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    t1=$(date +%s)
    sleep 3
    log_rg aplicaciones.log 'soso-llm: (plan|  |capa|backend|dispositivo|generado|subida eager|offload)|askd: (prefill token|conexión|cargando|inferencia|primera capa|generando|VRAM)|ask: ' \
        "$apps0" > "$dir/ask-aplicaciones.txt"
    log_rg kernel.log 'nouveau-lx|gpu:|ps: ' "$kern0" > "$dir/ask-kernel.txt"
    a="$dir/ask-aplicaciones.txt"

    grep -E 'plan de carga|VRAM — modelo|ejecución — CPU|subida eager|generando —|dispositivo «|generado \(|inferencia falló|offload GPU desactivado|GPU (sin sitio|no calcula)' "$a" \
        | sed 's/^/  /' >> "$resumen"
    capas_gpu=$(sed -n 's/.*ejecución — CPU \([0-9]*\) \/ GPU \([0-9]*\) .*/\2/p' "$a" | tail -1)
    capas_cpu=$(sed -n 's/.*ejecución — CPU \([0-9]*\) \/ GPU .*/\1/p' "$a" | tail -1)
    on1=$(grep -c 'soso-llm: capa .* on_gpu=1' "$a")
    on0=$(grep -c 'soso-llm: capa .* on_gpu=0' "$a")
    # `prefill token i/total (+ms)` sale cada pocos tokens y el tiempo es acumulado: vale la última.
    prefill_n=$(sed -n 's/.*askd: prefill token \([0-9]*\)\/[0-9]* .*/\1/p' "$a" | tail -1)
    prefill_ms=$(sed -n 's/.*askd: prefill token [0-9]*\/[0-9]* (+\([0-9]*\) ms).*/\1/p' "$a" | tail -1)
    toks=$(sed -n 's/.*generado (\([0-9]*\) tokens, \([0-9]*\) ms, \([0-9.]*\) tok\/s).*/\3/p' "$a" | tail -1)
    ntok=$(sed -n 's/.*generado (\([0-9]*\) tokens.*/\1/p' "$a" | tail -1)
    iq_diag=$(grep -E 'nouveau-lx: diag matvec_iq' "$dir/ask-kernel.txt" | sed 's/^/  /')
    [ -n "$iq_diag" ] && echo "$iq_diag" >> "$resumen"
    respuesta=$(tr -d '.' < "$salida" | tr '\n' ' ' | cut -c1-300)
    nota "  respuesta: ${respuesta:-<vacía>}"
    medida="$((t1 - t0)) s; capas CPU/GPU=${capas_cpu:-?}/${capas_gpu:-?}; capa on_gpu=1 ×$on1, =0 ×$on0; prefill ${prefill_n:-0} tokens en ${prefill_ms:-0} ms; generado ${ntok:-?} tokens a ${toks:-?} tok/s"

    # Aviso, no fallo: un modelo que no cabe en VRAM deja capas en CPU con razón.
    if [ "${capas_cpu:-0}" -ne 0 ]; then
        nota "  aviso: ${capas_cpu} capas en CPU (mira «VRAM — modelo … MiB» arriba)"
    fi
    if [ "$colgado" -eq 1 ]; then
        nota "  ps durante el cuelgue (kernel.log):"
        grep -E 'ps: (cpu|pid)=' "$dir/ask-cuelgue-kernel.txt" | sed 's/^/    /' | tee -a "$resumen"
        fase ask FALLO "cuelgue: $medida (ver $dir/ask-cuelgue-*)"
    elif grep -q 'inferencia falló' "$a"; then
        fase ask FALLO "inferencia falló: $medida"
    elif [ -z "$toks" ]; then
        fase ask FALLO "sin línea «generado (…)» (¿cortado por plazo?): $medida"
    elif [ "${capas_gpu:-0}" -eq 0 ]; then
        fase ask FALLO "ninguna capa en GPU: $medida"
    elif [ -n "$min_toks" ] && awk -v a="$toks" -v b="$min_toks" 'BEGIN {exit !(a < b)}'; then
        fase ask FALLO "$toks tok/s < mínimo $min_toks: $medida"
    else
        fase ask OK "$medida"
    fi
fi

nota "placa-gpu-suite: $fallos fase(s) con FALLO — todo en $dir"
exit "$fallos"
