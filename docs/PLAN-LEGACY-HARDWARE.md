# Compatibilidad Legacy: Dell XPS L501X

Estado: abierto; no apto aún para hardware real. Base: db203cb95af210a17abb4eb42e2015d9a1f51609.
Dell XPS L501X, PhoenixBIOS A04, i7-740QM Nehalem, 4C/8T, SATA 500 GB.
El intento anterior con el live normal terminó en PXE-E61; la sonda BIOS
posterior sí llegó al kernel, como se registra abajo.

## Diagnóstico físico del 26 de diciembre de 2026

En el Dell, la imagen independiente `probe-bios.img` construida desde
`7574886b04eb0983ea86a83b3d89242ad75248e7` arrancó por BIOS desde USB y
mostró `LEGACY_HW_PROBE_COMPLETE`. SHA-256 de la imagen:
`45397eee7539c5539d5e0b60db5969911f8815daa48d17065f2a8c3867247ce2`.
Antes de grabarla, `cargo xtask test-legacy-hardware
target/legacy-hw-dell-20261226` terminó con cinco casos QEMU correctos.
La evidencia física es la fotografía de pantalla facilitada por el usuario.

La sonda mostró SSE4.2, ausencia de RDRAND y AVX, framebuffer 800×600,
dos controladoras EHCI Intel (8086:3b3c y 8086:3b34), SATA/AHCI Intel
(8086:3b2f), GPU NVIDIA (10de:0df2) y xHCI NEC (1033:0194). La sonda
terminó sin montar ni escribir discos. Esto sustituye el diagnóstico previo
de ausencia de entrada al kernel para esta imagen concreta: no acredita el
live completo, el acceso al USB, una fuente de entropía física ni la shell.

En el mismo host y revisión, `cargo xtask test-legacy-boot
target/legacy-boot-dell-20261226` terminó con código 0: 12 arranques
positivos (Nehalem con 1/2/4 CPU, SandyBridge, Haswell y max, BIOS y
UEFI) y rechazo sin fuente de entropía en Nehalem/UEFI. Los registros y
artefactos están en `target/legacy-boot-dell-20261226/`. Es un fixture
aislado con virtio-blk y virtio-rng de QEMU, no una imagen para el Dell.
Siguiente paso: disponer de una fuente de entropía física acreditada y
una ruta de almacenamiento USB compatible, y después integrar y probar
el perfil legacy y el medio BIOS; no habilitar el perfil virtual en placa.

Para determinar si el firmware anuncia una posible fuente TPM, la sonda
ahora muestra la presencia de las tablas ACPI `TCPA` y `TPM2`, sin acceder
al TPM. `cargo xtask test-legacy-hardware target/legacy-hw-tpm-20261226`
pasó 5/5 en QEMU y mostró el marcador en cada caso. La nueva imagen BIOS
SHA-256 `f2d3e84641f41c751a13f22c92f592de0447ae79e64b186077428bbdc38e1a23`
se probó en el Dell: la fotografía muestra `TCPA=0 TPM2=0` y el marcador
`LEGACY_HW_PROBE_COMPLETE`. La presencia de una tabla no acredita
el dispositivo ni su entropía; la ausencia de ambas no descarta un TPM
anunciado por otros medios. El resultado orientará el siguiente diagnóstico.

La búsqueda de identificadores en AML añade las pistas `PNP0C31` (cadena o
EISAID) y `MSFT0101` en DSDT/SSDT; son coincidencias de bytes, no evaluación
de dispositivos ACPI. `cargo xtask test-legacy-hardware
target/legacy-hw-tpm-aml-20261226` pasó 5/5; imagen BIOS SHA-256
`cc19d2c9b9ca105e9d040d84d658cb451edc8dd99cd43d5e87f4ead517ec5caa`.
En la prueba física en el Dell, la fotografía muestra `PNP0C31=0` y
`MSFT0101=0`, además de `LEGACY_HW_PROBE_COMPLETE`. Esto no descarta otros
identificadores ni dispositivos ocultos. Una ficha comercial del L501X indica ausencia de
TPM, sin acreditar todas las configuraciones:
https://www.videotesty.pl/produkt/8158/.

Alternativa a investigar: integrar la implementación existente de CPU Jitter
RNG con sus pruebas de arranque y salud, sin dar por supuesto que este Dell
proporciona entropía suficiente. La documentación exige rechazar su uso si
fallan las pruebas: https://manpages.ubuntu.com/manpages/tenacious/man3/jent_entropy_init.3.html.
Se incorpora una sonda independiente de la versión upstream fijada en
`vendor/jitterentropy/SOSO.md`, sin usar su salida como entropía del kernel.
`cargo xtask build-legacy-jitter-probe target/legacy-jitter-20261226-c`
construyó la imagen BIOS (SHA-256
`37ab1dd8d561abadd24e704b614573921234ec068d36c2e82068f145c816bbcf`).
En QEMU TCG, máquina pc, Nehalem, 1 CPU y BIOS: salida 33, inicio 0,
lectura de 48 bytes y `LEGACY_JITTER_PROBE_PASS`; los bytes se borran y no
se muestran. El registro está en `target/legacy-jitter-20261226-c/qemu-serial.log`.
Faltan pruebas de fallo, validación física y una integración que mantenga los
tests de salud y rechazo seguro; todavía no hay una fuente habilitada.

La fotografía de la prueba física en el Dell con esa imagen muestra
`LEGACY_JITTER_STARTUP=0`, `LEGACY_JITTER_READ=48` y
`LEGACY_JITTER_PROBE_PASS`. Es una ejecución satisfactoria de la sonda,
no una certificación de la entropía ni de la integración del kernel. Quedan
pendientes la ejecución continuada y repetida en placa, la política de
resembrado y la integración segura con consumidores físicos.

Integración experimental solo QEMU: `legacy-jitter-qemu-boot` rechaza placa
física, usa Jitter para sembrar el DRBG ya existente, borra la semilla y
conserva el límite de peticiones; si falla la adquisición no inicia init.
`TMPDIR=/tmp cargo xtask test-legacy-jitter-boot
target/legacy-jitter-integration-20261226-b` terminó con 7/7: seis arranques
Nehalem BIOS/UEFI con 1/2/4 CPU hasta la shell y un rechazo con fallo
inyectado antes de init. `cargo test -p xtask entropy_seed::tests` y
`cargo test -p xtask entropy_drbg::tests` pasaron. Logs y comandos completos
están en el directorio de prueba. La prueba virtual no valida entropía física;
esa revisión del fixture aún no resembraba ni mantenía el colector y sus
pruebas de salud. No habilitarlo en el live físico hasta resolver el ciclo de
vida completo y probarlo.

Avance posterior: el fixture conserva el mismo colector durante dos lecturas
en el arranque y usa la segunda para resembrar el DRBG antes de publicarlo.
Un fallo en cualquiera de las dos lecturas impide publicar el estado. El
resembrado rechaza semillas triviales, conserva el límite anterior ante fallo
y borra el buffer temporal. Las pruebas host incluyen vector de referencia y
fallos de fuente; la matriz QEMU comprueba por separado fallos inyectados de
semilla inicial y resembrado. Esto aún no mantiene el colector después del arranque: falta un ejecutor fuera de IRQ que realice comprobaciones de salud y resembrado periódico sin bloquear el scheduler ni servir estado vencido.

Ejecutor de ciclo de vida añadido solo al fixture QEMU: el colector Jitter se
conserva vivo; cada petición pasa por una ventana de peticiones y una edad
máxima (`kernel/src/entropy_lifecycle.rs`). Al vencer, el estado se rechaza
hasta que el ejecutor corre en el camino inactivo del scheduler BSP, fuera de
IRQ y sin candados durante la medición, y aplica una nueva semilla solo si la
autoprueba de acondicionamiento y la lectura de salud pasan. Un fallo deja el
DRBG borrado y el estado en fallo permanente. Pruebas host
(`cargo test -p xtask entropy_lifecycle::tests` y `legacy_boot::tests`) y
`TMPDIR=/tmp cargo xtask test-legacy-jitter-boot target/legacy-jitter-lifecycle-20261227b`
terminaron 10/10, incluyendo caducidad sin servir estado viejo y un fallo
inyectado de resembrado periódico que queda rechazado. Sigue siendo solo
QEMU: no habilita entropía física ni el live en el Dell.

Sonda EHCI aislada: primer paso de la ruta USB del Dell (allí el stick usa
EHCI Intel 8086:3b3c/3b34, no xHCI). `kernel/src/drivers/ehci.rs` implementa
un controlador síncrono mínimo para almacenamiento masivo BOT: solo 32 bits
de DMA, sin IRQ, sin HID ni controladoras compañeras. No se integra todavía
en `usb_storage`/`live_disk` ni monta discos. La feature `legacy-ehci-probe`
se compila aislada (`drv-usb` y `drv-virtio-blk`) y termina antes de init de
usuarios y de pedir entropía. `TMPDIR=/tmp cargo xtask test-legacy-ehci
target/legacy-ehci-20261227f` arrancó Nehalem BIOS en q35 con `usb-ehci` y un
`usb-storage` sintético: imprimió controladora 8086:24cd, puerto 1 a alta
velocidad, disco de 32768 sectores, `LEGACY_EHCI_READ_OK` (cabecera GPT en
LBA 1 y marca en LBA 2) y `LEGACY_EHCI_COMPLETE` con salida 33. El gate exige
cada marcador y rechaza `FAIL`/`TRY_FAIL`. Pruebas host
(`cargo test -p xtask legacy_ehci::tests`) pasan. El job `legacy-ehci` del
workflow legacy conserva solo registros.

Integración EHCI en `usb_storage`: cuando no aparece almacenamiento xHCI,
`usb_storage::init()` (y `rescan()`) abre el primer disco EHCI de 512 B.
`read_sector`, `read_sectors`, `write_sector`, `write_sectors`, `flush`,
`active`, `sector_count`, `supports_durable_flush` e `inventory_lines` usan
ese disco como alternativa; `live_disk` los consume sin cambios. El backend
admite varias controladoras y puertos, comprueba DMA por debajo de 4 GiB y
usa timeouts; el flush es SYNCHRONIZE CACHE(10) y se desactiva si el
dispositivo lo rechaza. `usb: EHCI 00:03.0 8086:24cd puerto=1 — 32768
sectores (16 MiB) sync=1` en `TMPDIR=/tmp cargo xtask
test-legacy-ehci-storage target/legacy-ehci-storage-20261227a` (Nehalem BIOS
q35, `usb-ehci` + `usb-storage`) pasó por `usb_storage`: leyó GPT en LBA 1,
marcador en LBA 2, escribió LBA 3, releyó y verificó, y terminó con
`LEGACY_EHCI_STORAGE_READ_OK`, `WRITE_OK`, `COMPLETE` y salida 33. Pruebas
host `cargo test -p xtask legacy_ehci::tests` pasan 2/2. El job `legacy-ehci`
ejecuta ambas sondas. Falta hotplug, fallos, validar placa física (incluido
DMA bajo 4 GiB) y solo entonces habilitar el live.

Montaje del rootfs live por EHCI en fixture QEMU: la feature
`legacy-ehci-qemu-boot` combina el fixture jitter QEMU con `drv-live-disk`
y solo arranca bajo hipervisor. `xtask/src/legacy_ehci.rs::run_boot`
construye userspace legacy, un rootfs SosoFS de 128 MiB con `mkfs-soso` y un
disco GPT validado (p2 root, p3 models vacía, GPT primaria y de respaldo con
CRC) conectado como `usb-storage` en `usb-ehci`; el kernel arranca por
BIOS/IDE. El gate exige `usb: EHCI ...`, `LEGACY_EHCI_BOOT_BACKEND_USB`
(backend `Usb` y `ehci::present()` tras `live_disk::init()`), `fs: sosofs
live`, `LEGACY_QEMU_INIT=`, `LEGACY_USER_FPU_SIGNALS_ENTROPY_OK`, `sosh —`
y `LEGACY_USER_SOSH_READY`, sin rechazos ni fallo de init. `TMPDIR=/tmp
cargo xtask test-legacy-ehci-boot target/legacy-ehci-boot-20261227a` pasó
(`PASS legacy-ehci-boot Nehalem-bios-q35`, salida 0): `usb: EHCI 00:02.0
8086:24cd puerto=1 — 266273 sectores (130 MiB) sync=1`, `fs: sosofs live
(generación 1, 32768 bloques)`, 73 comprobaciones `init: OK` (XMM, señales,
jitter) y `sosh`. La partición p3 vacía solo produce `fs: live sosomfs falló
(SinSuperbloque)`, sin impedir el root. `cargo test --locked -p xtask
legacy_ehci::tests` pasa 3/3 y el job `legacy-ehci` ejecuta los tres casos.
Endurecimiento EHCI (opción 2, QEMU): `open_controller` ahora prueba la
enumeración en cada puerto root y salta el puerto que falla en vez de abortar
el controlador; el volcado de depuración `LEGACY_EHCI_QTD_ERR` queda tras
`cfg(debug_assertions)` para no ensuciar las corridas de release. Nuevos
fixtures: `test-legacy-ehci-boot-rejected` (sin disco EHCI: backend rechazado,
`LEGACY_EHCI_BOOT_BACKEND_REJECTED`, salida 35, sin shell) y
`test-legacy-ehci-boot-2ctrl` (disco solo en el segundo controlador EHCI:
`usb: EHCI ... omitido (no high-speed port)` en el primero y montaje del root
por el segundo hasta `sosh`). Ambos pasaron en QEMU q35 Nehalem BIOS
(`PASS ... Nehalem-bios-q35`). `cargo test --locked -p xtask legacy_ehci::tests`
pasa 4/4. Sigue siendo solo QEMU: no valida el Dell físico, hotplug en
marcha, timeouts, DMA bajo 4 GiB en placa ni permite habilitar el live físico.


## Bloqueos comprobados

- xtask/src/package_live.rs copia la imagen UEFI y reconstruye la ESP GPT;
  no incorpora el cargador BIOS.
- xtask/src/main.rs genera una imagen BIOS separada; documenta el límite
  del ELF BIOS (~31 MiB). No se puede asumir que arranque el kernel actual.
- kernel/src/arch/sse.rs exige XSAVE/AVX; kernel/src/arch/fpu.rs y
  kernel/src/task/mod.rs usan XSAVE/XRSTOR en Rust y los timers BSP/AP.
- kernel/x86_64-soso.json y kernel/Cargo.toml requieren RDRAND; syscall.rs
  también lo llama para getrandom y boot ID. Nehalem no tiene RDRAND.
- user/x86_64-soso-user.json compila globalmente con AVX2/FMA/F16C.

## Seguimiento

- [x] Selector QEMU CPU para run y shards de integración y tests unitarios.
- [x] Diagnóstico CPUID explícito del perfil actual, guardando leaf 7.
- [x] Prototipo de imagen híbrida separado para QEMU (`prepare-legacy-hybrid`),
  con validación estricta de GPT y MBR, identidad de kernel, p5/p6 adicionales.
- [ ] P0: imagen híbrida BIOS/UEFI con GPT, índices 1–4, alineación y ESP
  intactos. Resolver límite del ELF BIOS. Comprobar GPT primaria/secundaria,
  actualizaciones parciales e instalación sin pérdida de datos.
- [x] Target Rust legacy SSE4.2 separado y build aislado de init, sosh,
  coreutils, inferencia y demo GPU. Alternativa XMM a las pruebas YMM
  de init sin eliminar las modernas. Pruebas de contrato del target.
- [ ] P0: validar compilación/ejecución y completar perfil base sin
  AVX/FMA/F16C/RDRAND, incluyendo Sal, C, paquetes, TLS y dependencias;
  auditar el código de máquina y decidir despacho SIMD por CPUID/XCR0
  o distribución explícita de perfiles. Mantener perfil moderno optimizado.
- [x] Backend FXSAVE/FXRSTOR, estado inicial x87/MXCSR y validación del
  formato en el marco de señales, selección común BSP/AP, ramas en los
  dos timers. Pruebas puras de formato añadidas.
- [ ] P0: validar el backend real en QEMU, luego habilitarlo en un perfil
  completo sin AVX/RDRAND y probar preempción, IRQ, faults, planificación,
  SMP, fork/clone y señales. El perfil moderno sigue siendo obligatorio
  fuera de la sonda aislada; no mezclar formatos entre CPUs/procesos.
- [x] Centralización del backend de entropía (CPUID antes de RDRAND,
  getrandom custom, ASLR, boot ID, /dev/random y /dev/urandom).
  Backend virtual experimental virtio-rng + HMAC_DRBG con pruebas host.
- [x] Kernel experimental QEMU con FX y fuente virtual, rootfs aislado,
  prueba de ring 3, señales, preempción, SMP y rechazo sin entropía.
- [ ] P0: ejecutar y estabilizar esa matriz; auditar consumidores
  restantes y TLS; fuente acreditada para hardware físico sin RDRAND.
  No usar reloj como sustituto.
- [ ] P1: framebuffer BIOS/VESA y consola de diagnóstico.
- [x] Acceso PCI clásico CF8/CFC cuando hardware no tiene MCFG; guardas
  CPUID en SMEP/SMAP y frecuencia; inventario distingue IDE/AHCI y USB
  UHCI/OHCI/EHCI/xHCI.
- [ ] P1: validar acceso PCI en hardware y backend USB EHCI/UHCI/OHCI
  si procede, xHCI antiguo, DMA, timeouts, raíz live, lectura/escritura.
  Avance: sonda EHCI BOT aislada, backend integrado en `usb_storage`
  (lectura/escritura, flush, 32 bits de DMA) y montaje del rootfs live por
  EHCI hasta `sosh` pasan en QEMU q35; además el rechazo sin disco y la
  caída al segundo controlador pasan en QEMU. Falta validar en placa,
  hotplug en marcha y fallos de timeout.
- [ ] P2: SATA/AHCI, lectura primero, escritura en discos desechables,
  instalación SATA y recuperación. No tocar el disco interno del Dell.
- [x] Reproductor de arranque de la misma imagen híbrida en SeaBIOS/OVMF,
  con virtio o USB xHCI, overlay temporal, logs nuevos y gate hasta sosh.
- [ ] Matriz CI SeaBIOS y OVMF, Nehalem, SandyBridge, Haswell y max con
  la misma imagen híbrida: llegar a sosh; SIMD, SMP 1/2/4, señales,
  USB, SATA desechable y regresión UEFI/ROG.
- [ ] Prueba física Dell con USB y registro en HW matrix.
- [ ] Certificación del USB híbrido. No activar OTA de producción.

## Reproducción inicial

```sh
cargo test -p xtask qemu_cpu_tests
SOSO_QEMU_ACCEL=tcg SOSO_FIRMWARE=bios SOSO_QEMU_CPU=Nehalem cargo xtask run
SOSO_QEMU_ACCEL=tcg SOSO_FIRMWARE=uefi SOSO_QEMU_CPU=Nehalem cargo xtask test -- --guest sys --only init
```

Los dos últimos comandos son reproductores del fallo actual, no se esperan
verdes. El selector no cambia los tests especializados con comandos QEMU
propios. No ocultar fallos añadiendo features artificialmente. Conservar
max por defecto y no relajar las pruebas existentes.

## Prototipo híbrido aislado (no flasheable)

`bootloader` 0.11.15: [src/mbr.rs](https://github.com/rust-osdev/bootloader/blob/v0.11.15/src/mbr.rs), [stage 1](https://github.com/rust-osdev/bootloader/blob/v0.11.15/bios/boot_sector/src/main.rs), [stage 2](https://github.com/rust-osdev/bootloader/blob/v0.11.15/bios/stage-2/src/main.rs). Stage 1 consume la entrada MBR 0; stage 2 busca tipo 0x20 y usa la siguiente entrada FAT. El MBR protector ordinario es incompatible con esa lectura. La ESP live tiene un kernel rellenado a 64 MiB; por eso el prototipo mantiene una FAT BIOS independiente, sin padding adicional.

```sh
cargo test -p xtask legacy_hybrid::tests
# Requiere ambas imágenes de la misma compilación (package-usb-live), mtools.
cargo xtask prepare-legacy-hybrid target/soso-bios.img \\
  target/usb-live/soso-live.img target/usb-live/legacy-qemu.img --qemu-only
```

La copia regular nueva conserva p1-p4 byte a byte, amplía el fichero, añade p5 stage 2 y p6 FAT BIOS después del espacio original, mueve la GPT de respaldo y construye un MBR híbrido con alias para p5/p6 y protector de p1-p4. Rechaza imágenes con GPT discrepante, geometría fuera de 32 bits, kernel distinto y destino existente. No reutiliza el USB original ni escribe dispositivos. No se debe conectar simultáneamente la imagen fuente (GUIDs existentes preservados). La ubicación alta de la FAT BIOS es experimental y podría no ser aceptada por PhoenixBIOS; el diseño final debería reservar espacio bajo LBA desde el empaquetado. El instalador, resize, OTA y actualizaciones parciales **no están preparados para este formato**. No usarlo para hardware. La compatibilidad del cargador y del kernel con SeaBIOS/OVMF aún se debe probar; el límite de tamaño del ELF BIOS no se ha resuelto.

### Prueba de arranque del prototipo (todavía sin resultados)

```sh
# Primero max, para aislar el cargador; después el perfil Nehalem.
for fw in bios uefi; do
  for bus in virtio usb; do
    SOSO_QEMU_CPU=max cargo xtask test-legacy-hybrid \\
      target/usb-live/legacy-qemu.img "target/legacy-max-$fw-$bus" "$fw" "$bus" || exit 1
  done
done
```

La prueba exige GPT primaria y secundaria válidas y alias MBR coincidentes,
usa TCG, sin red ni discos extra, con snapshot temporal del único disco y
una copia privada de OVMF_VARS. Cada directorio de evidencia debe ser nuevo.
Se conservan los argumentos, serie y stderr, incluso en fallo. El éxito
requiere marcador de kernel, montaje GPT live y banner de sosh; ni el mero
arranque del cargador ni una pantalla negra cuentan. Después se repetirá con
Nehalem, SandyBridge y Haswell cuando se eliminen las dependencias de CPU.
No se han ejecutado estas pruebas todavía.

### Backend FPU (implementación inicial, no validada)

`fpu_layout.rs` define el mismo almacenamiento de 1024 bytes para ambos
formatos, con área legacy de 512 bytes, FCW 0x037f y MXCSR 0x1f80. El formato
FX exige una extensión vacía; XSAVE conserva la validación previa. Se
selecciona un formato global antes de interrupciones y se comprueba que
los AP coincidan; el temporizador BSP y el de cada AP eligen la instrucción
sin pasar por Rust antes de salvar XMM. Las rutas Rust de IRQ/fault,
planificación y fork/clone pasan por el backend común. El perfil normal
sigue exigiendo AVX2/FMA/F16C/RDRAND; no se ha habilitado un arranque general
Nehalem. El nuevo feature de prueba `legacy-fpu-probe` fuerza FX y sale
antes de iniciar disco, SMP, red y userspace; no es una imagen distribuible.
Comprueba FCW, MXCSR, XMM0 y XMM15 en una secuencia indivisible de asm.

```sh
cargo test -p xtask fpu_layout::tests
```

Ejecutor aislado añadido:

```sh
cargo test -p xtask legacy_fpu_probe::tests
cargo xtask test-legacy-fpu target/legacy-fpu-probe-01
```

Construye una sola vez en un target-dir privado, sin reemplazar el kernel
ni las imágenes normales. Ejecuta Nehalem y max bajo SeaBIOS y OVMF, con
una CPU, sin red ni discos extra, y requiere marcador exacto y salida
isa-debug-exit 33. Conserva logs separados y prueba los cuatro escenarios
aunque falle uno. Requiere QEMU/OVMF; no reutiliza directorios de resultados.

Falta ejecutar estas pruebas. No se considera comprobada la preservación
por preempción/SMP ni el estado YMM. El uso de CPU max aquí fuerza FX:
las suites normales siguen cubriendo XSAVE y deben volver a pasar.

### Userspace Nehalem: build aislado (no rootfs completo)

El target `user/x86_64-soso-user-legacy.json` mantiene ABI y SSE4.2,
pero elimina AVX/AVX2/FMA/F16C, RDRAND, RDSEED, BMI y AVX512F. El target
moderno permanece sin cambios. Los kernels de inferencia que seleccionan
AVX2/FMA por `cfg(target_feature)` usan sus alternativas escalares en el
perfil legacy; no se ha demostrado paridad ni despacho dinámico dentro
de un único ELF. `init` conserva la prueba YMM en el perfil moderno y
usa una prueba XMM equivalente, también en señales, en el legacy.

```sh
cargo test -p xtask legacy_user::tests
cargo xtask build-legacy-user target/legacy-user-01
```

Compila un conjunto explícito de paquetes Rust (init, sosh, coreutils,
soso-llm, soso-voz, demo GPU), con target-dir propio, --locked, logs y
manifiesto SHA-256 de los ELF. No copia nada a rootfs/bin ni ejecuta
sal::install, pkg_pack o release. Los binarios de instalación/resize
presentes en coreutils **no están autorizados para uso real**. La selección
no certifica instrucciones de asm manual ni bibliotecas externas.

Pendiente: compilar y revisar fallos, auditar todos los caminos SIMD,
SAL (compilador nativo, SDK, runtime y aplicaciones), C/ring, TLS, std,
paquetes precompilados y resto del workspace; posteriormente empaquetado
con manifiesto de arquitectura, impedir mezclas de perfiles y prueba
integrada con kernel FXSAVE y entropía segura. Ninguna prueba ejecutada
para este bloque.

#### Revisión de SIMD y dependencias externas

Las comparaciones SSE de init cargan los patrones mediante MOVUPS antes de
PCMPEQD registro-registro, sin exigir alineación de 16 bytes al array Rust.
Se añade una prueba host del dispatch público F32/Q8_0/Q4_K sin AVX2/FMA:

```sh
RUSTFLAGS='-C target-cpu=x86-64 -C target-feature=-avx,-avx2,-fma,-f16c' \\
  cargo test -p soso-llm-core --features std legacy_dispatch_uses_scalar_matvec
```

La auditoría localiza dos límites adicionales: scripts/sal-sdk.sh copia
explícitamente libsal_runtime.a del target moderno, y scripts/sal-native.sh
construye con x86_64-unknown-soso y su sysroot. No reutilizar esos artefactos
sin un perfil legacy verificable. soso-http activa crypto-ring por defecto
(asm/C pregenerado y dependencia ring); la alternativa crypto-rust existe,
pero todavía hay que revisar las dependencias y garantizar que no se
introduce otra fuente RDRAND ni se degrada TLS. No se modifica esa política
hasta disponer de un kernel con entropía acreditada. No se han ejecutado
las pruebas Rust ni la matriz QEMU en esta sesión.

### Entropía: frontera común y primera fuente virtual

Se elimina +rdrand del target del kernel y se usa getrandom custom. La
ruta normal mantiene RDRAND con comprobación CPUID y reintentos acotados.
ASLR, boot ID, getrandom, dispositivos aleatorios y semilla de red pasan
por la misma frontera; se retira el fallback de red basado en uptime y
se rechaza iniciar SSH si falla la generación de host key.

`legacy-qemu-entropy` permite sembrar HMAC_DRBG(SHA-256) únicamente con
48 bytes del dispositivo virtio-rng de un hipervisor confiable. Usa
la secuencia instantiate/update/generate de SP800-90A; límite local
2^20 peticiones, sin reseeding todavía. No guarda ni registra la semilla.
Se limita a pruebas virtuales, no es una solución para el Dell físico.
El driver 0.13.0 usa una cola síncrona sin timeout: el runner QEMU debe
poner límite de tiempo y no se permiten peticiones DMA desde IRQ.
La sonda FPU sigue aislada; aún no se ha relajado el gate del kernel
normal. No se certifica el backend criptográfico hasta pruebas/revisión.

```sh
cargo test -p xtask entropy_drbg::tests
```

Pendiente: conectar el perfil completo a un runner con virtio-rng,
pruebas de ausencia/fallo de fuente y regresión SSH/TLS. Para hardware
real, investigar TPM o una fuente de entropía validada; no acreditar
jitter/reloj sin validación ni introducir una semilla fija en la imagen.

### Arranque integrado legacy (fixture QEMU)

`cargo xtask test-legacy-boot target/legacy-boot-01` construye un kernel
privado sin default features, con legacy-qemu-boot y virtio-blk, compila
userspace legacy y fabrica un rootfs SosoFS de 128 MiB con una lista
cerrada de binarios. No instala nada en el rootfs habitual. La prueba
requiere CPUs en línea exactas, entropía, rootfs montado, init ring 3,
pruebas XMM/señales y marca de sosh. Incluye Nehalem 1/2/4 SMP,
SandyBridge/Haswell/max 2 SMP, ambos firmwares, y ausencia de RNG en
Nehalem (exit 35 antes de init). Usa snapshot y sin red/discos del host.
El kernel experimental no arranca en hardware ni intenta OTA. Estas
son dos imágenes de cargador separadas, no certifican aún el híbrido.
La prueba no arranca TLS ni servicios y no certifica el resto de paquetes.
No se han ejecutado estos casos.

### PCI de generación Legacy

En hardware físico sin MCFG, no se mapea una dirección ficticia de q35:
se usa PCI configuration mechanism 1 (CF8/CFC), con una transacción
serializada entre CPUs e IRQ deshabilitada localmente. Las escrituras de
16 bits ya no reescriben los bits W1C adyacentes. Los transports virtio
que requieren ECAM se omiten cuando no existe. No se modifica la ruta
ECAM normal. El inventario distingue IDE/RAID/SATA-AHCI/NVMe y los cuatro
programming interfaces USB. Es detección, no driver EHCI/AHCI. La
enumeración usa el rango PCI completo en fallback y requiere validar el
comportamiento real del Dell. No se han ejecutado estas pruebas.

### CI de estabilización

Se añade `.github/workflows/legacy-hardware.yml` con tres jobs independientes:
contratos host y dispatch escalar, sonda FX (4 casos), arranque integrado
(12 casos positivos y un rechazo por ausencia de entropía). El CI estándar
sigue intacto. Los jobs conservan logs y no publican imágenes ni semillas.
Los resultados sólo se consideran válidos para el SHA efectivamente ejecutado.
No equivale a certificar el USB híbrido, EHCI, AHCI, SAL nativo ni el Dell.

### Diagnóstico físico sin montar discos

`legacy-hardware-probe` permite probar BIOS, SSE/FX y el framebuffer
recibido del bootloader sin usuarios, red, entropía, SMP, IOMMU, drivers de
disco ni dimensionamiento de BARs. El inventario PCI usa lecturas CF8/CFC
y muestra GPU, almacenamiento y USB con BDF/VID/DID/clase. No se graba un
inventario en disco: en el Dell sin serie se fotografía la pantalla. Se
detiene con HLT; en QEMU sale por isa-debug-exit. No instala nada.

```sh
cargo xtask test-legacy-hardware target/legacy-hw-probe-01
```

La prueba construye imágenes BIOS/UEFI independientes y exige framebuffer,
controlador IDE/AHCI, GPU, xHCI y marcador final con exit 33 en q35 y
Nehalem/pc BIOS. Es una primera prueba VESA/PCI, no un driver de disco o
USB. No flashear hasta que las pruebas del diagnóstico pasen. El modo
normal no cambia de perfil. El diagnóstico aún no se ha ejecutado.

### Primera ejecución CI y corrección de features

CI [51821044240](https://github.com/demonodojo/soso/actions/runs/51821044240),
SHA 670bd925dfc33c422e235c83f1b202f307240a26: legacy-host y legacy-fpu
correctos; legacy-boot falló compilando el kernel reducido (7 errores,
ninguna VM ejecutada). El userspace Rust legacy y el fixture se construyeron.
Se corrigen guards de HDA, GPU, resize GPT y bootreq; la conversión VFS a
streaming no depende del driver live y recupera su disponibilidad común.
Linux AT_RANDOM pasa por la misma frontera de entropía, sin RDRAND directo.
Los ejecutores imprimen el final de stderr ante fallo de compilación y se
incorpora un job independiente del diagnóstico de hardware. Las imágenes
independientes se conservan solamente si sus cinco escenarios pasan.

### SDK SAL legacy aislado

`cargo xtask sal-build-legacy-sdk NAME` usa las fuentes de la versión
fijada en config/sal-version (o SOSO_SAL_SOURCE explícito), compila el
runtime Rust para el target legacy y los objetos C con -march=nehalem
y exclusión explícita de AVX/FMA/RDRAND/AES. El resultado se guarda en
target/sal-legacy/NAME/sdk, nunca en target/sal/sdk; se rechazan nombres
con rutas, destinos existentes y padres symlink. Verifica objetos ELF
relocables x86-64 y SHA-256, e incluye el target y perfil en el manifiesto.
El job legacy-sal-sdk prueba la compilación real y el rechazo de reutilizar
el destino. No distribuye el SDK ni instala binarios; el compilador nativo,
LLVM, sysroot, aplicaciones SAL y auditoría de instrucciones siguen
pendientes. La cabecera ELF no certifica el conjunto de instrucciones.

### Segunda ejecución y corrección de las sondas reducidas

CI 51821845621 en b4720830: legacy-fpu y legacy-hardware-probe fallan
al compilar con todos los backends de almacenamiento eliminados; los
matches sobre referencias a RootDev/ModelsDev sin variantes no son
exhaustivos (E0004). Ambas features declaran drv-virtio-blk, igual que
legacy-qemu-boot, para que los tipos y el VFS sigan siendo compilables.
Esto no inicia ningún controlador: las sondas terminan antes de init de
PCI/disco (FPU) o después del inventario de solo lectura (hardware).
El log de fallo imprime todos los diagnósticos de error aunque haya muchas
advertencias; stderr completo queda como artefacto. Falta validar en CI.

### Fixture del cargador híbrido

`cargo xtask test-legacy-hybrid-probe target/legacy-ci-hw target/legacy-ci-hybrid`
usa las imágenes independientes del diagnóstico (mismo ELF) para fabricar
una GPT sintética con ESP real y p2-p4 de datos ficticios. Ejecuta el mismo
preparador híbrido de producción experimental, valida GPT/MBR, comprueba
SHA-256 de p1-p4 antes/después y arranca el mismo fichero con Nehalem bajo
SeaBIOS y OVMF, cada uno por virtio y USB xHCI. El original se conecta con
snapshot y se compara su hash al final. El diagnóstico no monta discos.
La prueba se añade después de subir las imágenes independientes válidas;
si falla el híbrido, no se pierden esas imágenes. No acredita todavía el
rootfs live, USB EHCI ni el límite del ELF normal. No publicar el híbrido
como instalador; pendiente de ejecutar.

### Evidencia y siguiente validación

CI 51821845621 en b4720830: legacy-host vuelve a pasar; los dos fallos
reducidos de FPU y diagnóstico están corregidos en de2748be. El arranque
integrado seguía en ejecución en la revisión de esta rama. Se solicita
una nueva ejecución sobre los cambios del SDK, las sondas y el híbrido.
No se considera válido trasladar un resultado verde de un SHA anterior
al HEAD actual. No habilitar OTA, instalar ni fusionar por estos resultados.

### Validación del 25 de diciembre y regresiones generales

SHA 5e582a48e24a1ebb50c4b5a7053647f0245162bb, CI 51822655596: los cinco jobs legacy (host, FPU, boot, diagnóstico/híbrido y SDK SAL) terminaron correctamente. La matriz integrada no equivale a certificar un USB live físico; siguen pendientes EHCI, AHCI, entropía física, SAL nativo y la prueba en el Dell. CI 51822655603: qemu-shards falló exclusivamente en T39: receta de 40 pasos, cero aplicables, 40 anclas rotas, pero la aserción esperaba 36. Corregida la expectativa exacta sin relajar la comprobación. CI 51822655589: instalación clásica y A2 llegan a V12_OTA_A2_PAIR_CONFIRMED, pero falta la evidencia del compositor en v12-prueba; A1 falla antes con V12_OTA_A2_ARM_REJECTED: Read (errno 5), convfin EIO y escrituras logfs fallidas. No se declaran resueltos estos fallos ni se habilita OTA. Artefactos 17868298170, 17871666575 y 17868672595 para reproducir.

La inspección de boot-conversion-v12-prueba.log confirma V12_A1_DESKTOP_REJECTED -2, mientras la shell y V12_OTA_A2_PAIR_CONFIRMED sí aparecen. El workflow sólo construía SAL en A1 aunque los tres escenarios de instalación invocan check_gpu_grants, que exige compositor y frame. Se prepara el escritorio en las tres variantes y se exige WM no vacío antes de la conversión; se conservan todos los marcadores y comprobaciones de capacidades. El fallo A1 ARM_REJECTED: Read, con escritorio presente, es independiente y sigue sin resolver. No se afirma que la modificación haya pasado CI.
