# Compatibilidad Legacy: Dell XPS L501X

Estado: abierto; no apto aún para hardware real. Base: db203cb95af210a17abb4eb42e2015d9a1f51609.
Dell XPS L501X, PhoenixBIOS A04, i7-740QM Nehalem, 4C/8T, SATA 500 GB.
El USB termina en PXE-E61: no hay evidencia de entrada al kernel.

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
- [ ] P0: perfil base de CPU sin AVX/FMA/F16C/RDRAND, incluyendo Sal, C y
  dependencias; fallback escalar/SSE2, despacho SIMD según CPUID/XCR0.
  Mantener perfil moderno optimizado.
- [ ] P0: FXSAVE/FXRSTOR de 512 bytes, x87 control word 0x037f y MXCSR
  0x1f80, timers BSP/AP, IRQ, faults, planificación, SMP, fork/clone y
  marcos de señal (task/senal.rs). No mezclar formatos entre CPUs/procesos.
- [ ] P0: entropía segura independiente de RDRAND; revisar SSH, TLS,
  getrandom, ASLR, boot ID y /dev/random. Fallar cerrado mientras no haya
  entropía acreditada; nunca sustituirla por reloj o PRNG sin semilla.
- [ ] P1: framebuffer BIOS/VESA y consola de diagnóstico.
- [ ] P1: inventario PCI y backend USB EHCI/UHCI/OHCI si procede,
  xHCI antiguo, DMA, timeouts, raíz live, lectura/escritura.
- [ ] P2: SATA/AHCI, lectura primero, escritura en discos desechables,
  instalación SATA y recuperación. No tocar el disco interno del Dell.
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
