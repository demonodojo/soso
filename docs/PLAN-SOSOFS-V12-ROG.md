# Plan: la ROG con la raíz en SosoFS v12

Estado: V0 cerrada (2026-12-15). Punto de partida: `origin/main` en 0.4.2.
Seguimiento: #222, #229, #230, #232, #233, #235 y #239 fusionados.
#246 continúa la estabilización y la fase A de la raíz nativa V12.
Sin certificar las fases ni habilitar v12 por defecto.

**Advertencia de geometría:** la numeración histórica p3/p5 de este plan no
coincide con el layout estándar actual del instalador (`GPT_ROOT = 1`,
`GPT_MODELS = 2`, índices de tabla base cero: particiones 2 y 3).
No se ha inspeccionado el disco físico de la ROG. Identificar la partición
por GPT, tamaño y superbloques SosoFS en el dispositivo real antes de
cualquier migración; no copiar literalmente números del plan.

## A2 — OTA nativa (2026-12-20)

Base: merge de #246, `0a7b5fffa2bf4e2665ee2aad0a5ce65a9f1244cb`.
En main, check, Socker OCI y los 11 jobs de SosoFS migration finalizaron
con éxito; el job A1 registró V12_A1_DIRECT_BOOT_AND_REBOOT_OK y el test
FAT32 específico pasó. Esto cierra la aceptación A1 en QEMU, no la
validación física. Los workflows exclusivos de PR no se repitieron
en el merge. La OTA de producción sigue deshabilitada.

### Seguimiento A2 (nuevo PR dedicado)

- [ ] A2.1: inventario transaccional versionado con metadatos de
  creación, reemplazo y borrado; validar rutas, identidad, permisos,
  enlaces, contenido, límites y reanudación tras cada publicación.
- [ ] A2.2: preparación y coordinación de la pareja kernel/rootfs,
  evidencia de ambas versiones, suelo, exclusividad y transporte
  durable. No usar la excepción de atomicidad QEMU en hardware.
- [ ] A2.3: permiso de arranque de prueba de un solo uso, salud ligada
  al intento durable, confirmación y reversión reales, sin arrancar
  parejas incoherentes ni repetir publicaciones ambiguas.
- [ ] A2.4: integrar soso-update (planificar, aplicar, estado,
  confirmar, revertir, recuperar); mantener rechazo temprano en A1
  y compatibilidad v11. No conceder acceso raw general.
- [ ] A2.5: pruebas host, cortes en cada frontera durable, QEMU con
  dos releases y kernels distintos, arranque normal y rollback,
  rechazo de downgrade, ENOSPC, fallos de lectura/escritura y
  regresiones completas v11/A1.
- [ ] A2.6: validar en NVMe desechable y acreditar release frontera,
  copia/restore completo y migración de la ROG; publicar sólo
  después de revisar evidencia. B queda fuera del alcance.

Avance A2.1: el inventario nativo versionado y la vía explícita del
aplicador admiten las dos imágenes completas de cada archivo (contenido,
uid, gid, modo, mtime o ausencia). Se comprueba el inventario persistido
contra el autenticado, se valida el progreso y se exige una publicación
CoW atómica de contenido y metadatos. El backend debe rechazar enlaces,
padres ausentes, ACL no representables y estado previo discordante.
Se añaden pruebas en memoria de altas, bajas, cambios sólo de metadatos
y reanudación tras cada publicación durable de raíz o diario. La vía
legacy continúa limitada a reemplazos; ningún backend real ha optado
por la nueva interfaz. Pendiente implementar y probar el backend
SosoFS, acreditar el origen de metadatos y ampliar el historial y
las comprobaciones terminales. Sin compilación ni ejecución todavía.

Avance A2.1 (backend offline): se añade la sustitución conjunta de
contenido, permisos y mtime en una generación CoW y las operaciones
compare-and-publish de imágenes de archivos en OfflineV12. La ausencia
sólo es válida bajo un padre literal existente y protegido. Se rechazan
enlaces, tipos especiales, estados previos divergentes y modos especiales
no representados. El adaptador de prueba aplica la política de rutas
administradas de soso-update-core. La API queda restringida a std y
OfflineV12; no se añade ninguna ruta de escritura al kernel A1.
Pruebas: cortes simulados en cada escritura y flush de altas, bajas,
sustituciones y cambios de metadatos, reapertura del volumen y fsck;
integración del aplicador con el backend offline real, aplicación y
reversión. Pruebas añadidas, aún no ejecutadas. Pendientes: adaptar el
historial y el inventario terminal, autenticar los metadatos de la
release, validar el backend temprano del invitado y sus capacidades.

Avance A2.1 (historial y cierre): el historial con metadatos exige
inventarios autenticados por el llamante para todos los puntos retenidos,
sin aceptar registros ausentes, duplicados ni discrepantes. La inspección
de pruebas de arranque conserva el rechazo de operaciones pendientes
ajenas. La certificación de la pareja incluye uid/gid, modo y mtime de
los archivos activos además de contenido y ausencia esperada, tanto al
confirmar como al revertir. La vía de contenido legacy rechaza sidecars
nativos presentes. Se limita el inventario a los modos ordinarios y
UID/GID representables en SosoFS. Pruebas añadidas de corrupción,
discrepancias con CRC válido, ausencia y mismos bytes con metadata
distinta. Pendiente ligar de forma durable el tipo de inventario y su
digest a la admisión de arranque (no inferirlo por presencia del sidecar),
definir migración/retirada de puntos legacy, autenticar el inventario
desde el manifiesto de release e integrar los nuevos contratos con
el backend del invitado. Ninguna prueba nueva ejecutada.

Avance A2.1/A2.2 (identidad persistente): se define un inventario de
metadatos de la release con el hash del manifiesto exacto, las rutas
administradas y los permisos del fichero de identidad generado. La
admisión exige ambos hashes obtenidos de una fuente de confianza
independiente y contrasta las entradas nuevas del diario con el
manifiesto. Se introduce una envoltura de decisión formato 4, limitada
a ranuras nativas de 4 KiB, con suelo de versión y los SHA-256 de los
inventarios de release y transacción. Los lectores anteriores conservan
el formato máximo 3 y rechazan una decisión formato 4. El selector
experimental de una sola operación rechaza digests contradictorios y
un registro legacy posterior. Se vincula la decisión Armado con los
inventarios admitidos; no se concede autoridad de escritura ni se
cambia la ruta de arranque. Pruebas añadidas de roundtrip, identidad,
retroceso y metadatos discordantes. Faltan productor de artefactos,
origen autenticado de hashes, plan completo contra inventario anterior,
publicación durable formato 4, transición entre operaciones distintas
y conexión al shim/kernel. Sin compilación ni ejecución todavía.

Avance A2.3 (armado y acreditación de invitado):
- El registro formato 4 queda vinculado a los hashes de los inventarios
  de release y transacción; el primer armado conserva el predecesor v3.
- Se añade un selector ABI de solo lectura para la imagen EFI nativa de
  16 KiB. El escritor de producción sigue bloqueado.
- El kernel dispone de una ruta de invitado para certificar el staging,
  el respaldo, el inventario, el digest del artefacto y la raíz activa
  antes de publicar Armado. El syscall de armado exige root, exclusión
  de rutas administradas y el lease de invitado; después arma la exclusión
  hasta reiniciar.
- El arranque de invitado consume una única receipt de prueba vinculada
  al registro y a los dos inventarios. Sólo el primer arranque de prueba
  recibe un permiso volátil para iniciar PID 1; si no se acredita, el
  siguiente arranque revierte.
- La acreditación de PID 1 revalida kernel, mailbox, metadatos y raíz,
  avanza el diario de forma durable y publica Confirmado manteniendo
  exclusión sobre root y ESP. El syscall de confirmación sólo se admite
  desde PID 1 en el invitado de prueba.
- El generador de releases produce metadata.release.rec; el cliente
  obtiene su digest del API de assets de GitHub y valida el sidecar en
  comprobar sin habilitar escrituras. La ruta aplicar detecta el layout
  nativo y se detiene antes de usar el escritor legacy.

Avance A2.4 (planificador y preflight nativo):
- `txn/native_plan.rs` separa la comparación determinista de inventarios
  de la construcción del diario. La comparación clasifica altas, bajas,
  contenido, metadatos-only y cambios mixtos sin requerir aún una decisión
  de kernel; el constructor genera diario y metadata.native.rec y verifica
  el roundtrip de ambos.
- `soso-update` enumera `/bin`, `/lib` y `/etc` bajo la exclusión
  estricta de escritores. Para cada fichero administrado usa stat_v12,
  enlaza la ruta con el descriptor abierto mediante fstat, vuelve a medir
  después de leer y rechaza symlinks, tipos especiales, hard links,
  nombres duplicados, rutas que cambian y enumeraciones incompletas.
- El objetivo se construye a partir del manifiesto y metadata.release.rec,
  incluyendo la identidad generada etc/soso-release. El preflight compara
  contenido y metadatos y muestra las clases de cambio sin tocar rootfs,
  ESP ni kernel.
- Se añade una consulta ABI de sólo lectura para la identidad del kernel
  medida por el bootloader. Sólo responde en kernels del invitado A2
  desechable; los kernels normales devuelven ENOTSUP. El preflight exige
  que la medición coincida con etc/soso-release y construye el plan completo
  con ambos kernels. No concede escritura ni habilita OTA de producción.
- Se añaden tests de comparación pura para las cinco clases de cambio.
- El preflight comprueba el espacio libre antes de crear staging; no hay tope
  por imagen ni por operación (ver «Ficheros grandes»).

### Estado verificado de A2 en el HEAD `7ed9a21999b3b601402bca0d59d1859151836e46` (2026-12-20, 218 commits)

Los párrafos de avance anteriores son una bitácora de estados intermedios. Este bloque
sustituye sus listas de pendientes: no deben interpretarse como descripción del HEAD
actual. La implementación ha avanzado después de aquella nota de sólo lectura.

**Implementado en el código, todavía sin aceptación de pruebas:**

- **Plan e inventarios:** `native_plan` compara inventarios completos y genera el diario
  y `metadata.native.rec`; el backend CoW del invitado aplica imágenes de archivos
  con contenido y uid/gid/modo/mtime, incluidas altas, bajas y cambios sólo de metadatos.
- **Staging de rootfs:** `soso-update` crea respaldos, prepara `etapa`, descarga sólo
  los artefactos cuyo contenido cambia y copia los bytes activos cuando sólo cambian
  metadatos. Relee y verifica tamaño/hash, sincroniza ficheros y directorios y conserva
  los cuatro sidecars (manifiesto, metadata de release, digest y metadata de transacción).
- **Publicación del historial:** escribe los diarios alternos, el punto y las evidencias
  dentro de un directorio temporal; después publica el directorio por rename, sincroniza
  los directorios padre y vuelve a leer el diario y el punto antes de pedir el armado.
- **Staging de kernel:** el kernel nuevo se escribe en `SOSONXT.BIN`; `SOSONXT.MET`
  enlaza manifiesto, versiones y hashes del kernel nuevo y anterior. Las escrituras de
  slots de staging hacen flush y la metadata se relee. `SOSOKRN.BIN` queda reservado
  al respaldo del kernel anterior, no al kernel nuevo.
- **Coordinación:** el shim contiene el coordinador de fases Staged/BackupReady/Applying/
  Installed y recuperación/reversión. El kernel verifica la pareja, el kernel medido,
  el respaldo y la raíz; el aplicador A2 trabaja antes de admitir init. El permiso de
  prueba, receipt de un solo uso, confirmación PID 1 y publicación terminal están
  implementados en rutas explícitas del invitado desechable.

**Restricciones de entonces (levantadas en QEMU por R3, 2026-12-23):** el
escritor del shim y las escrituras A2 del kernel sólo existían en compilaciones
de prueba. Ahora van en `live-usb` con la feature `v12-ota`, antes llamada
`v12-native-ota-writer-dev`. La ROG sigue sin tocarse.

**Estado de aceptación pendiente antes de estabilizar:**

1. Ya está implementado el fixture QEMU que ejecuta el `soso-update` real contra
   una release local completa, valida el plan exacto `+1 -0 contenido 1 metadatos 0/1`,
   publica `Armado`, instala un kernel B distinto y aplica el rootfs B. También
   exige el segundo arranque de prueba y la confirmación desde PID 1.
2. El mismo fixture tiene un segundo disco desechable con un kernel B cuyo gate de
   salud está deliberadamente rechazado. Comprueba que se consume el receipt, se
   publica la reversión, el shim restaura A, el kernel restaura el rootfs A y un
   arranque posterior de A alcanza la shell. Verifica identidad de release, hashes,
   metadatos, diario terminal y pareja ESP.
3. Se añaden cortes de proceso del updater justo antes del rename y después del
   rename/lectura de vuelta, antes del armado EFI. El siguiente `aplicar` debe
   eliminar el temporal no comprometido y el historial completo no armado,
   respectivamente, antes de publicar una operación nueva. La recuperación del
   segundo caso verifica también los bytes reales del kernel staged, no sólo su
   metadata.
4. La confirmación PID 1 se intenta también en la ruta de shell candidata, pero el
   syscall es silencioso/no-op salvo que el kernel haya admitido un trial A2 válido.
   La feature `v12-test-ota-fail-health` sólo existe para el invitado desechable.
5. El release pack no representa ficheros vacíos; el plan nativo conserva los ficheros
   activos de tamaño cero que no aparecen en el pack, evitando convertirlos en bajas.
   Se añade una regresión unitaria para esta regla.
6. (Implementado el 2026-12-23, ver «Actualizaciones sucesivas».)
   La rotación multi-release sigue expresamente bloqueada. El alcance actual valida
   A→B, confirmación y rollback B→A. Actualizar de nuevo tras una operación terminal
   requiere diseñar y probar la política de retención/rotación; no borrar el punto
   anterior sin contrato.
7. **Nada de lo anterior está aceptado todavía:** los commits de desarrollo llevan
   `[skip ci]`; no hay compilación ni ejecución QEMU sobre este HEAD. Los nuevos
   ensayos y las pruebas host sólo cuentan como superados cuando CI termine en el
   SHA exacto de estabilización.

**Siguiente paso reproducible:** terminar la revisión estática de los nuevos helpers,
compilar updater/xtask/kernel en sus variantes normales y de test, y después crear
un único commit de estabilización sin `[skip ci]`. Ejecutar sobre ese SHA los tests
host de `soso-update-core`, `cargo check` de `soso-update` (normal y test),
kernel (guest-write y fail-health), `xtask`, la suite
`cargo xtask test-install-v12-a2` completa y las regresiones v11/A1. Corregir cada
fallo en commits incrementales y repetir CI sobre el nuevo SHA. No habilitar OTA de
producción, no fusionar el PR y no tocar la ROG.


**Avance posterior (PR #248):**

- Se implementa recuperación de ambos estados no comprometidos. Antes del
  rename, sólo retira temporales con nombre `id-pid` válido si el historial está
  vacío y la decisión EFI es Idle. Después del rename pero antes del armado, sólo
  descarta un único directorio cuyo diario esté completo en estado Armado, con todas
  las entradas respaldadas, manifiesto/hash, metadata de release y transacción,
  punto, respaldos e imágenes de etapa verificados, pareja ESP en fase `Staged` coincidente con el diario, y decisión EFI aún Idle. La
  recuperación requiere la exclusión A2. Cualquier decisión activa/ambigua, diario
  terminal, directorio adicional, enlace, hard link, tipo especial, discrepancia o
  fallo de lectura/flush conserva la evidencia y falla en cerrado. Se sincronizan
  los directorios tras retirar el árbol.
- Se reemplaza la fixture de sólo transporte por una aceptación integral en
  `cargo xtask test-install-v12-a2`: prepara dos discos nuevos desde el candidato,
  instala el shim A, genera kernel B con hash distinto y crea una release local
  coherente con el inventario real del rootfs (incluido el binario de prueba ya
  instalado). Ejecuta `soso-update comprobar` y `soso-update aplicar` dentro del
  invitado por SSH; transfiere manifiesto, metadata.release.rec, kernel y pack.
- Antes del armado ejecuta dos cortes controlados: `--test-cut-before-rename` y
  `--test-cut-after-rename`. La tercera ejecución normal sólo puede armar si la
  recuperación ha limpiado ambos estados no comprometidos. Las opciones de corte
  sólo se compilan en `soso-update` con `v12-test-ota-guest-write`; xtask activa
  esa feature sólo en `test-install-v12-a2`.
- El ciclo de éxito verifica staging/EFI `Armado`, kernel B y rootfs B, el permiso
  de trial, confirmación PID 1, diario `Confirmado`, kernel A retenido y metadata
  de release/marker. El ciclo de fallo usa `v12-test-ota-fail-health`, exige que
  el receipt ya consumido provoque `Revertir`, que shim/kernel restauren A y el
  rootfs original, y que un arranque posterior de A alcance la shell con diario
  `Revertido`.
- La recuperación post-rename lee el kernel staged con longitud alineada a
  sectores de 512 bytes y compara el hash sólo sobre los bytes efectivos. La suite
  guarda y vuelve a comprobar GPT primaria/secundaria, geometría ESP/root y hashes
  de las particiones vecinas (3–8) después del armado, de la aplicación CoW y del
  estado terminal. También exige un nuevo arranque B después de confirmar y un
  nuevo arranque A después del rollback.
- Se conserva el ensayo previo de pareja A/B y restauración ante historial inválido;
  se añade además comprobación de los bytes del kernel staged antes de descartar
  un historial no armado, y una prueba de preservación de ficheros vacíos omitidos
  por el formato del pack.
- El workflow de migración compila updater normal y con los cortes de test, kernel
  guest-write y fail-health, y ejecuta la regresión unitaria de inventario vacío.

**Límite explícito actual:** todo este código y sus pruebas están todavía sin
ejecutar sobre el HEAD indicado. Los mensajes/asserters de QEMU describen lo que
la suite exige, no resultados observados. El siguiente commit de estabilización
habilitará CI para el SHA exacto; sólo un CI completo en verde permitirá considerar
A2 aceptada. OTA de producción, fusión del PR y cambios en la ROG siguen prohibidos.

La primera ejecución de CI de estabilización (SHA
`bb4dfc9a6ef95acc25d8043646d2987f58758e7c`) se detuvo en compilación host,
antes de ejecutar tests: `bootrec.rs` contenía una llave sobrante y un fragmento
duplicado/incompleto del selector `BoundBootRecord::pick`. Se retiró ese bloque
huérfano en `6593771f60f27e5117948cdf44255c550baf7035`; el siguiente SHA debe
repetir la compilación y todas las suites. No se considera superada ninguna prueba
de ese primer intento.

La segunda ejecución (SHA `926d56d082a9fdde6061f65eba3bcaab113ce614`)
alcanzó `native_publish.rs` y encontró incompleto el atributo `derive` de
`BoundSession`; se corrigió en `7a33e3f13b0f43d1ca5d5a7d517bc91c178e06fa`.
Tampoco se considera superada ninguna prueba de esa ejecución. La recuperación
de historial no armado añadida después aún necesita compilación y pruebas en el
SHA final del PR.

Una compilación Linux real-userland posterior (SHA `6242f281144172bf0cda7bdab02a4a0dfa39a916`)
detectó un segundo accesor `prospective_record` duplicado en `native_publish.rs`;
se retiró en `cb958a689e75a9329bdb8d964e1238884640b90b`. La compilación QEMU
del test de instalación (SHA `0cef4158763430c802b9da1fdd16c69ba9822e0f`)
detectó que el marcador del fixture A2 se usaba fuera de su ámbito; se limitó
el ensayo al modo `guest_write` y se recreó el marcador en
`efb0224c90322f9cb317b3bb56a8b6e01842964d`. Esa ejecución no llegó a lanzar
QEMU A2. Se necesita una nueva ejecución sobre el HEAD actual.

Un commit de desarrollo sin `[skip ci]` disparó accidentalmente checks
generales sobre el SHA `b42672cac0941f1e74e13edcc8168409a2b54ae1`: el job
`Linux real userland` terminó en `success`, pero ese SHA precede a los últimos
cambios del fixture, a los cortes de recuperación y a la lectura alineada del
kernel staged; no es una validación de A2. Los checks generales restantes de ese
SHA no se consideran resultado de estabilización.

La compilación Linux real-userland del SHA `c9822cc9c1aa1da0e7b7ea0d43273949642ae2ec`
encontró que `kernel/src/drivers/txnaplica.rs` era una copia incompleta del
aplicador de core: referenciaba módulos `super::` inexistentes y no definía
`recuperar` ni `confirmar`. Se sustituyó por adaptadores finos al coordinador
de `live_disk`: recuperación temprana A2 y confirmación PID 1, ambas limitadas
a las features de invitado desechable; los kernels normales conservan el bloqueo
de OTA.

> **Corrección (2026-12-22).** Esa sustitución, junto con `0f26264a7`, dejó
> también sin recuperador a las raíces **v11**, que son las instaladas: el shim
> cambiaba el kernel y nadie aplicaba el rootfs. Salió publicado en la 0.5.0 y
> dejó la ROG con kernel 0.5.0 y sistema 0.4.2. El camino clásico vuelve en
> `kernel/src/drivers/txnclasica.rs`; el bloqueo de OTA sólo afecta a v12.

Se añadió al host CI una compilación del kernel con
`v12-test-ota-guest-write`. Estas correcciones aún requieren ejecución CI.

### A2 — primer ciclo real: bloqueo de diseño (2026-12-22, PR #251)

`test-install-v12-a2` nunca había ejecutado el ciclo real A→B: los ensayos
pasaban y el propio arnés fallaba antes. PR #251 corrige cinco fallos del
arnés: el kernel B se empaquetaba como A (se copiaba A sobre la salida de
cargo), el directorio `a2-e2e-<ciclo>` de un intento anterior daba EEXIST,
la lectura de `v12-linux-models` pedía 128 MiB (tope 64 MiB), faltaba
`/var/lib` en el disco del ciclo, y la subida por SSH del kernel y del pack
no cabe en los plazos bajo TCG (ahora la release se escribe offline en
`/tmp/a2-release`).

Con eso el ciclo llega al preflight y se para en un problema de diseño, no
de arnés: sobre una raíz v12 las sesiones SSH son uid 0 **sin capacidades**
(`Credentials::ordinary(0,0)` en `task/mod.rs`). El `soso-update` de la
prueba, lanzado por SSH, recibe EPERM al leer `SOSOTXN.BIN`
(`txn_native_read=-1`, comprobado en el invitado), así que no detecta la
disposición nativa y responde «OTA deshabilitada». Esa vía nunca pudo pasar.

**Pendiente (decisión de diseño):** cómo obtiene el updater A2 la capacidad
`SystemUpdate`: por digest del binario `/bin/soso-update`, como ya se hace
con `soso-wm` en el escritorio v12; sólo en la build de prueba; o
lanzándolo desde init en lugar de SSH. Hasta decidirlo, A2 no está aceptada.
Además, el ensayo de la pareja de kernels falló una vez en local con
`native backup content mismatch or unreadable` y pasó al repetir: pendiente
de diagnosticar.


### A2 — ciclos reales `confirm` y `rollback` en QEMU (2026-12-22)

La capacidad se resolvió con `capa` (`PLAN-CAPACIDADES-SSH.md`).
`cargo xtask test-install-v12-a2` termina bien en local con KVM: 0.4.2→0.4.3
confirmada y conservada tras reiniciar, y prueba fallida que restaura kernel
y rootfs anteriores. La misma suite pasó en CI (TCG)
sobre `f49b1fe13` (run 51069358160).

Fallos corregidos, todos en rutas que nunca se habían ejecutado:

- la escritura de `SOSONXT.*` se autorizaba en `updslot` y la rechazaba
  `esp_write_sectors`; ahora va por `write_native_stage`, sólo en la build
  de prueba;
- armar y confirmar publicaban la decisión en la ESP con la ventana de
  escritura del rootfs abierta, y el escritor lo rechaza;
- un `SOSOTXN.BIN` nunca escrito impedía el primer armado; ahora equivale a
  Idle, y uno corrupto se sigue rechazando;
- el armado leía `etc/soso-release` con el lector del historial;
- `SOSONXT.MET` no quedaba alineado a 4 KiB tras la conversión offline;
- la confirmación (PID 1) chocaba con una comprobación de PID 0, con el
  filtro de capacidades y con el cierre de escrituras del NVMe;
- al confirmar, la copia intacta del diario se comparaba con la equivocada:
  ninguna confirmación podía completarse.

`cargo xtask test-install-v12-a2-ciclo [confirm|rollback]` repite sólo los
ciclos sobre el disco de la última suite completa. Sirve para iterar, no para
acreditar.

**Alineación de `SOSONXT.MET`.** `ota-prepare-image` lo alinea a 4 KiB, lo
crea si la ESP es anterior a A2 y lo comprueba al releer; también lo exige
`ota-check-boot-pins`. Test propio:
`ota_image::tests::kernel_pair_is_aligned_from_every_offset_and_created_when_missing`.
Hueco conocido: si a una ESP **ya nativa** le falta el fichero, lo crea el
shim (`provision.rs`) con el driver FAT del firmware, que no garantiza la
alineación; el kernel lo rechazaría sin escribir nada.

**Fallo intermitente `native backup content mismatch or unreadable`.** El
driver NVMe esperaba cada orden con un contador de vueltas, no con un reloj:
con KVM vencía entre 0,7 y 1 s, sin dejar nada en el log. Congelando las
lecturas del NVMe 2 s por QMP sale ese mismo mensaje sobre un disco sano. Es
la causa más probable del fallo original (el respaldo del disco era correcto),
pero aquel log no permite demostrarlo. Ahora el plazo es de 30 s por TSC, se
registran las órdenes lentas y las vencidas, se comprueba el CID, y tras un
vencimiento el controlador queda bloqueado hasta reiniciar, porque un DMA
tardío podría pisar el búfer compartido. «Ilegible» y «no coincide» son ya
mensajes distintos.

**Permiso de init en producción (decidido, 2026-12-22):** PID 1 sólo podrá
pedir `SYS_TXN_CONFIRM`; no recibe `SystemUpdate`. Se implementa al activar la
OTA nativa, después de A2.6 (ver `PLAN-CAPACIDADES-SSH.md`).

**Sigue abierto:** A2.6 (NVMe desechable y placa) no ha empezado. La OTA
nativa de producción sigue deshabilitada.

**Actualizaciones sucesivas (implementado y ensayado en QEMU el 2026-12-23).**
El kernel A2 exigía exactamente una operación en el historial, así que una máquina
v12 sólo podía actualizarse una vez. Ahora se certifica únicamente la operación que
nombra la decisión EFI, que es la única autoridad; las demás pueden convivir con
ella en cualquier número. Con la decisión cerrada, el shim tolera una pareja de
kernel de otra operación (una sucesora que no llegó a armarse) y conserva el kernel
instalado, que el kernel contrasta con el diario. Con una decisión pendiente la
pareja debe coincidir. El cliente retira las operaciones cerradas y sustituidas, o
no armadas, al preparar la siguiente, y nunca la que nombra la decisión vigente.
El ensayo es `a2_second_update` (B→C con corte antes de armar, y recogida de B);
pasa con sectores de 512 B y soso en el segundo NVMe. Su primera ejecución destapó
que el armado de C se certificaba como si su kernel ya estuviera instalado
(`ActiveKernel`), porque heredaba el sentido de la decisión anterior confirmada;
corregido en `b6552deff`. No se ha ensayado aún en placa.

**Ficheros grandes (resuelto el 2026-12-23).** A2 trataba cada fichero como una
imagen en memoria de 64 MiB como mucho, y las releases reales llevan
`bin/rustc` (232 591 680 B). Ahora la identidad de un fichero es su medida
(tamaño, SHA-256 y metadatos), calculada en tramos de 1 MiB, y el kernel publica
copiando de `etapa/` o `respaldo/` al fichero final dentro de una sola
transacción CoW, que sólo se confirma si lo copiado es exactamente lo anunciado.
No queda tope de tamaño por fichero ni por operación, ni en A2 ni en el camino
clásico: la descarga, el respaldo, la aplicación y la vuelta atrás van por tramos,
y el manifiesto ya no rechaza ficheros grandes. Manda el espacio del volumen, y
`soso-update` comprueba antes de preparar nada que cabe el respaldo, la etapa, el
crecimiento y las dos versiones del fichero mayor. Siguen acotados los registros
que se interpretan en memoria (`txn/history.rs`: 32 MiB y 65 536 entradas), como
guarda contra datos corruptos, y el kernel, por su hueco físico de 64 MiB en la
ESP. El ciclo A2 de QEMU sustituye un fichero de 68 MiB, así que CI
también lo ejercita aunque no tenga `rustc`.


## Camino a la ROG sin USB (2026-12-23)

- [x] **R1. Un solo kernel para v11 y v12.** `live-usb` incluye
  `v12-installed-root` y `v12-a1-desktop`; el superbloque decide la ruta y no hay
  escritor OTA ni privilegios de prueba. `test-install-v12-a1` arranca ese mismo
  kernel, sin features añadidas, y `test-update` cubre las raíces v11. Las dos
  suites pasan en QEMU. Con raíz v12 el acceso raw queda cerrado en ambos NVMe:
  antes sólo lo estaba el primero, y en la ROG la raíz está en el segundo.
- [x] **R2. Conversión v11→v12 al arrancar, pedida por `soso-update`.** Sin USB
  ni segunda copia (`crates/sosofs/src/convert.rs`, `drivers/conversion.rs`).
  Sólo se escriben bloques libres en v11 más los dos superbloques, y las dos
  cabeceras v11 viajan dentro de cada superbloque nuevo. El kernel consume la
  petición, convierte antes de montar y reinicia; v12 arranca a prueba con los
  bloques de v11 reservados, y PID 1 la acredita. Sin acreditación, el arranque
  siguiente vuelve a v11. Tras acreditarla no hay vuelta.
  La ESP no se toca: pasarla a la disposición nativa corresponde a R3, después
  de la acreditación, porque un kernel sobre v11 rechaza esa disposición.
  La orden exige `--experimental` y no debe usarse en la ROG hasta cerrar R5.
  Hecha en QEMU el 2026-12-23 (`cargo xtask test-conversion`, también dentro de
  `test-install`); sin prueba en placa.
- [x] **R2b. Alinear la raíz antes de convertir** (`crates/sosofs/src/realign.rs`,
  `crates/soso-resize-core/src/realign.rs`). Las instalaciones antiguas, como la
  ROG, tienen la raíz 2 sectores después de un múltiplo de 4 KiB. Con la misma
  petición, el kernel copia el árbol v11 a bloques alineados de su propia
  partición, sólo donde los dos bloques antiguos que pisa están libres; relee
  todo con sus CRC y al final cambia la entrada de la GPT, primero en la copia
  de respaldo. Hasta ese cambio sigue valiendo la raíz de siempre. Un corte
  entre las dos tablas se termina en el arranque siguiente. Después reinicia y
  convierte como en R2. La raíz pierde como mucho un bloque, no hace falta copia
  externa y no se mueve ninguna otra partición. Hace falta tanto espacio libre
  como datos haya; si no cabe, se niega sin tocar nada. Sólo discos de 512 B.
  La partición de modelos puede quedarse desalineada: v12 sólo la lee.
  Hecha en QEMU el 2026-12-23 con `cargo xtask test-conversion`, que ahora parte
  de un disco desplazado como el de la ROG y corta la alineación en tres puntos;
  sin prueba en placa.
- [x] **R3. OTA A2 en el kernel normal**, fuera de la feature de pruebas.
  `live-usb` incluye `v12-ota`: el kernel aplica, confirma y deshace, y reinicia
  solo entre pasos. Una máquina recién convertida conserva la ESP y el shim de
  v11, así que el arranque siguiente a la acreditación la prepara
  (`drivers/espnativa.rs`): renueva el shim desde `/lib/soso/bootx64.efi`, que
  ahora viaja en cada release, reserva `SOSONXT.*` y, como último paso, amplía
  `SOSOTXN.BIN`. Cada fichero cambia con un solo sector de directorio
  (`Volumen::publicar` en `espfat-core`) y `sanear` repara antes de certificar
  las FAT desparejadas por un corte. Antes de convertir se comprueba que habrá
  sitio en la ESP. Hecha en QEMU con `cargo xtask test-conversion`; sin prueba
  en placa. El historial de actualizaciones de v11 se aparta a
  `/var/lib/soso-update-v11` (ya no sirve para volver atrás) y el registro
  nativo empieza en blanco. Una versión cuyo `init` no arranca se deshace sola:
  la raíz se monta igual y el arranque de prueba reinicia sin esperar a nadie.
  Los permisos de una release salen de la política del sistema, no del equipo
  que compila, y una fecha distinta no cuenta como cambio. Queda fuera:
  renovar el shim en una máquina ya preparada.
  `revertir` a mano se añadió después (2026-12-25): el cliente describe la
  versión anterior como una release, a partir de las copias de la última
  operación y del kernel de `SOSOKRN.BIN`, y la arma como otra actualización
  (`txn/native_revert.rs`). Kernel y shim no cambian, y el kernel al que se
  vuelve también tiene que ir firmado. El ciclo `test-install-v12-a2` lo cubre;
  sin prueba en placa.
  Mejorable: preparar una actualización tarda unos 3 min en QEMU, y
  acreditarla detiene la máquina unos 30 s una sola vez.
- [ ] **R4. Uso habitual en v12:** GPU para `ask` y el compositor, importación y
  borrado de modelos, audio y apagado, con capacidades concedidas por servicio.
  Sin esto `ask` iría por CPU en la ROG.
  - [x] **GPU** (código y QEMU). La política compilada en el kernel admite el
    `soso-llm` exacto (`Gpu`, `Telemetry`) y el `soso-comp` exacto (`Gpu`,
    `DisplayInput`); sosh y el escritorio los piden para ese único lanzamiento y
    el escritorio de v12 arranca ya con compositor. Ni init, ni sosh, ni las
    sesiones SSH ni `soso-wm` ven la GPU. QEMU no tiene una NVIDIA: se prueba con
    el dispositivo software, que pasa por las mismas llamadas. Falta la placa.
  - [x] **Modelos, audio y apagado** (código y QEMU). Mismo mecanismo:
    `soso-hf` (`ModelStore`), `soso-voz` (`Audio`, `Gpu`), `halt` y `reboot`
    (`Shutdown`). El kernel escribe en la partición de modelos sólo durante un
    import o un borrado, tras certificarla contra la GPT. El catálogo nuevo se
    escribe en otro sitio y se publica con el superbloque alterno: un corte deja
    el viejo o el nuevo. Borrar (`soso-hf rm`) es nuevo y sólo existe en v12; se
    niega si el modelo está abierto o mapeado. Falta la placa.
    El permiso del micrófono funciona, pero `kernel/src/drivers/hda.rs` no llega
    a grabar (0 muestras en QEMU): programa el flujo en registros que no son y no
    configura el códec. No depende de v12 y queda aparte.
- [x] **R5. Ensayo completo en QEMU** con 512 B, soso en el segundo NVMe y cortes.
  La raíz desalineada de la ROG (sector 393250) ya no bloquea: ver R2b.
  `cargo xtask test-conversion ensayo` recorre el camino de la ROG con otro
  sistema en el primer disco, que debe acabar idéntico byte a byte. Mide cada
  etapa sin cortes y la repite matando la máquina en varios puntos; después de
  cada corte pasa el fsck y comprueba los modelos y un fichero del usuario.
  - Al alinear y al convertir: sigue en v11 o acaba en v12, y se puede repetir.
  - Primer arranque en v12: vuelve a v11 o queda acreditado. La preparación de
    la ESP siempre se termina.
  - Al aplicar una actualización: si el kernel nuevo no había anotado que
    arrancó (`Phase::Booted`), el cargador la deshace, porque no distingue un
    corte de un kernel colgado; después de esa nota, siempre la termina.
  - Al probarla: si el diario ya decía «confirmado», queda confirmada; si no,
    vuelve entera a la anterior. Al deshacerla, siempre termina.

  Se hizo en tres tramos (2026-12-24), reanudando desde el disco guardado:
  los dos primeros pararon porque la prueba exigía un solo resultado en esos
  dos últimos casos. No se ha repetido de una vez. Matar QEMU no reproduce la
  pérdida de lo que un disco real tenga en su propia caché. Falta la placa.
- [ ] **R6. La ROG.** Consultada por SSH el 2026-12-24, sin tocar nada: soso
  0.5.1 (`963a62940`), raíz de 65536 MiB con 61560 libres (unos 4 GiB de datos)
  y 12344 MiB de modelos. Hay sitio para alinear y convertir.
  1. Suites previas a la release en verde sobre el mismo código: `test-update`,
     `test-install`, `test-install-v12-a2` y `test-install-v12-a1`.
  2. Publicar la release: la 0.5.1 instalada no sabe convertir. Antes, firma de
     `soso-update` y del kernel (ver `PLAN-CAPACIDADES-SSH.md`): un kernel sin
     claves no la exige, y convertir la ROG con uno así la dejaría sin ella.
     CI ya no publica: deja un borrador que se firma con `release-firmar`.
     Al probar la firma salió un fallo grave que ya estaba: recién convertida, sin
     ninguna actualización nativa armada todavía, parar la máquina entre publicar
     la primera operación y armarla (corte, o kernel rechazado) bloqueaba el
     arranque siguiente. El ensayo de R5 cortaba a los 15 y 60 s, fuera de esa
     ventana. `history.rs` admite ahora esa operación si su diario prueba que no
     se aplicó nada; el ciclo A2 reinicia en ese punto.
  3. Actualizar la ROG en v11 y comprobar escritorio, `ask` por GPU y red.
  4. Copiar fuera lo que haya que conservar y convertir. Hasta que PID 1 la
     acredite se vuelve solo a v11; después no hay vuelta.
  5. Repetir escritorio, `ask` por GPU, red y apagado en v12, y hacer una
     actualización A2 completa.

## SosoFS v12 A1: estabilización (2026-12-19)

El alcance A1 está congelado en el PR #246. El objetivo es usar la raíz
instalada v12 en la ROG conservando su uso habitual, no completar todas las
funcionalidades de v12. A partir de ahora sólo se admiten correcciones de
regresión, seguridad, arranque, compatibilidad imprescindible, durabilidad,
migración/recuperación y pruebas de aceptación. No ampliar GPU, reclaim de
modelos, OTA (A2), contenedores (B), instalador directo ni resize por iniciativa
propia. OTA permanece deshabilitada en A1. No activar v12 por defecto.

Ejecutar el CI completo sin [skip ci] ni ocultar fallos; registrar la revisión,
resultados y logs. A1 exige arranque UEFI instalado, shell/SSH, lectura/escritura
y persistencia, DAC, aplicaciones habituales, escritorio básico si se utiliza,
modelos existentes y aislamiento de otras particiones. QEMU no certifica
hardware: antes de migrar, comprobar la geometría real, copia completa
verificada (GPT/ESP/root/modelos), restauración en medio desechable y arranque
de la release frontera. Nunca escribir el disco activo ni aceptar un fallo
como autorización para formatear. Plan: docs/PLAN-SOSOFS-V12-ROG.md.

## Prioridad anterior (2026-12-19): A1 antes de A2

Por decisión del operador, #246 se concentra ahora en **A1: raíz v12
instalada y utilizable en la ROG, sin actualizaciones OTA**. Se congela
la ampliación de OTA experimental (A2) y de contenedores (B).
El trabajo ya incorporado permanece en la rama, deshabilitado en el
perfil A1. No se considera que la cantidad de commits sea evidencia de
aceptación.

Criterios de implementación A1:
- Arranque instalado con el kernel de release que lee v11 y v12,
  opt-in de v12 instalada, sin features de escritor OTA o pruebas de
  escritorio/modelos. Init, shell, SSH, TLS, aplicaciones SAL/Linux,
  escritorio y modelos existentes; no exigir contenedores avanzados.
- Política explícita de OTA deshabilitada, visible al cliente antes
  de descargar o preparar una operación. Sin confirmación legacy,
  aprovisionamiento ni escrituras de ESP en el sistema v12.
- Migración offline desde una copia verificada de la ROG, geometría
  GPT real, release frontera compatible y ruta probada de restauración
  de la copia completa (incluida ESP/GPT). No convertir el disco activo.
- Cerrar regresiones y huecos de VFS, DAC, SMP, CoW, ENOSPC y
  persistencia que impidan el funcionamiento normal; conservar la
  partición de modelos sin migrar.
- Preparar arneses de aceptación con el perfil A1 y pruebas de
  regresión v11, incluidas las suites de componentes y las de A2/B
  ya incorporadas, aunque esas funcionalidades queden desactivadas.

Se congela la ampliación de A1 y se ejecuta ahora la batería completa,
con commits de estabilización sin [skip ci], antes de
fusionar o migrar. Pasar QEMU no sustituye V5: hardware desechable y
validación de la geometría/copia real. Sólo entonces se autoriza
evaluar el cambio del disco de producción. No se activa v12 por
defecto ni se modifica el disco de la ROG en esta tanda.

A2 queda para completar OTA nativa, lanzamiento de prueba, salud,
confirmación/reversión, inventarios con metadatos y dos releases
reales. B queda para la integración avanzada de contenedores. El
historial V0–V6 se conserva; sus requisitos de seguridad y aceptación
física siguen vigentes, pero la OTA funcional no bloquea la primera
migración A1 si está explícitamente deshabilitada.

### A1 — primer bloque de implementación

El perfil explícito live-usb-a1 conserva los drivers y firmware del
live-usb y añade únicamente v12-installed-root; no activa escritores
experimentales, reclaim de modelos ni privilegios de escritorio de
pruebas. El empaquetado local usa target/release-soso-a1/vVERSION y
rechaza publicar o subir VERSION mientras sea una candidata. No se
cambia el perfil predeterminado.

La ABI ofrece una consulta de política de OTA de tamaño fijo, accesible
a un usuario ordinario del namespace host sin conceder lectura ni
escritura de firmware. El cliente consulta antes de acreditar, descargar
o preparar, e informa de la política deshabilitada. El kernel bloquea
confirmación y escritura de OTA incluso si el montaje protegido falla.
Se conserva el selector legacy en kernels antiguos y se rechazan
respuestas malformadas. También se exige buzón/metadatos inactivos en
la ruta transitoria de raíz instalada con decisión de tamaño legacy.

cargo xtask test-install-v12-a1 añade al banco existente arranque UEFI
directo desde el NVMe desechable migrado, sin disco de arranque separado.
Prepara la ESP expandida, copia shim/loader/ELF recién compilados desde
la imagen UEFI del build, verifica hashes, FAT, decisión y geometría.
Arranca y reinicia el disco, verifica init/shell/modelos/SSH, una escritura
persistente, política y rechazo temprano de los comandos OTA, integridad
offline y hash de todos los bytes fuera de raíz durante el arranque.
El origen no se toca. El escenario no usa un ELF externo ni features de
prueba de escritorio/modelos/OTA. Se prepara el test, no se ejecuta.

Siguiente bloque A1: completar lanzamiento normal del escritorio
con delegación mínima y carga de dependencias certificada; revisar
dispositivos/servicios necesarios (especialmente GPU, red y audio)
sin dar capacidades globales a init, shell o sesiones SSH; cerrar
admisión de la raíz y revisión de interfaces acumuladas; preparar
la copia de la ROG y el procedimiento de recuperación completo.
Todavía no se declara A1 terminada, no se ha compilado ni ejecutado
la batería, y no se autoriza migrar el disco de producción.

### A1 — lanzamiento del escritorio interactivo con autoridad mínima

Se añade `v12-a1-desktop`, una feature explícita de la candidata A1,
no una feature de prueba ni un cambio al perfil por defecto. El perfil
live-usb-a1 y el arnés de instalación A1 incluyen esta opción.
El build fija el SHA-256 del WM y el manifiesto de dependencias nativas
transitivas; sin artefactos válidos el build falla. Se reutilizan las
comprobaciones de los bytes cargados y la delegación no heredable de
CAP_DISPLAY_INPUT, exclusivamente para el WM lanzado desde el kernel
en la raíz candidata coherente. Init, SSH y descendientes del WM no
reciben ese permiso. Se admite sólo la línea exacta --sin-comp para
el escritorio A1: composición CPU inicial, sin delegar GPU. Las
sondas experimentales conservan sus argumentos y sus comprobaciones.

El arnés exige lanzamiento y presentación real del framebuffer en
los dos arranques directos UEFI de la raíz instalada, además de SSH,
persistencia, política OTA deshabilitada, fsck y aislamiento de las
particiones. El test de perfiles mantiene las features experimentales
fuera de A1. No se han ejecutado compilación ni tests; falta acreditar
interacción, estabilidad del WM, salida y recuperación de consola,
aplicaciones y hardware. No se habilita OTA ni se escribe la ROG.

## Decisión de alcance (2026-12-17): primero raíz nativa, después contenedores

Esta decisión prevalece sobre las prioridades históricas de V1–V6 descritas
más abajo; se conserva su historial técnico y sus requisitos de seguridad.

**Fase A — cierre del núcleo V12 (#234).** El objetivo es que Soso se instale,
arranque y funcione normalmente con SosoFS v12 como raíz escribible,
sin features experimentales ni dependencia de v11 durante el funcionamiento
normal. Se mantiene la lectura/recuperación de v11 para migración y rescate.

- P0: terminar las rutas nativas kernel/VFS de lectura, escritura, DAC,
  propietarios, credenciales, descriptores y ambos ABI necesarios para la
  distribución; sin fallback inseguro al VFS legacy.
- P0: auditar SMP, orden de bloqueos, identidad de inodos y atomicidad;
  validar concurrencia con 2 y 4 CPUs.
- P0: cerrar durabilidad CoW, integridad de árbol y bitmap, ENOSPC,
  errores de E/S, fencing y remontaje tras cortes.
- P0: completar arranque normal, GPT real de instalación, migración v11
  no destructiva, copia verificada y rescate/rollback compatible con la
  release frontera. No migrar automáticamente ni escribir la ROG sin
  cumplir las condiciones de V5/V6.
- P0: ejecutar la suite de distribución V3 (init, shell, SSH, escritorio,
  aplicaciones y OTA), y corregir regresiones nativas.
- P1: herramientas de creación, inspección, fsck/reparación segura,
  instalación nueva y ampliación V12; validar geometría y recuperación.
- P1: validar QEMU y hardware desechable según V5, medir recursos y
  rendimiento y acreditar V12 como formato predeterminado de nuevas
  instalaciones. La activación en producción queda condicionada a la
  evidencia de aceptación; no se declara completada por añadir código.

**Fase B — contenedores, en PR posterior al cierre/merge de A.** Se conserva
el trabajo experimental ya incorporado en #234, pero no se amplía ahora:
cuotas de volúmenes compartidos escribibles, montajes multicapa avanzados,
estadísticas y políticas avanzadas de reserva por contenedor, e integración
adicional Socker/Compose. Sus pruebas y aceptación de producción se
realizarán separadamente. No se habilitan rutas inseguras de contenedores
para completar A; si un caso aún no está soportado, falla cerrado.
Mantener la interfaz Docker (`--storage-opt`, `storage_opt`) y documentar
las claves específicas del controlador SosoFS; no añadir flags
experimentales como interfaz pública definitiva.

**Avance de B (2026-12-25):** `socker` con capas, volúmenes, registros y permiso
propio sobre la raíz v12, tras la función `v12-containers` y fuera de los
perfiles de release hasta pasar QEMU. Alcance, límites y pruebas en
[PLAN-CONTENEDORES](PLAN-CONTENEDORES.md), C18.

**Seguimiento #234:** contiene trabajo de aliases/copy-up, múltiples
montajes, cuotas físicas de datos y registros, presupuestos CoW,
contabilización de bloques del árbol B y cuota equivalente de metadatos,
y opciones de almacenamiento de Socker/Compose. Implementación y tests
añadidos no significan aceptación: compilación, ejecución de tests y
auditoría siguen pendientes. Los commits intermedios pueden usar
`[skip ci]`; antes de fusionar se ejecutarán las suites relevantes completas
sin omitir checks. La fase A no espera a completar la fase B, pero sí a
resolver cualquier regresión que el código ya incluido cause al núcleo.

### Avance #239 — ampliación offline de la raíz v12

PR dependiente de #235; sólo fase A. La biblioteca publica la geometría
ampliada en el superbloque alterno después de escribir y sincronizar el
nuevo bitmap CoW; restaura geometría y bitmaps en ENOSPC y cerca el montaje
ante E/S ambigua. Se comprueba el agotamiento de generación antes de
asignar bloques. Pruebas de cruce de límite de bitmap, cortes, remontaje,
integridad y conservación de datos añadidas; todavía sin ejecutar.

Herramienta offline (Unix, imagen regular no enlazada, backup recomendado):

```sh
cargo run -p sosofs --features std --example migrate -- \
    --partition 2 --grow-v12 disco.img 262144 --offline
```

El número indica bloques de 4096 bytes. Omitir `--partition N` para una
imagen SosoFS independiente. La capacidad del fichero o de la partición
debe existir previamente; no se cambia GPT ni el tamaño del fichero.
Se valida GPT después de bloquear el fichero, se verifica toda la
integridad antes de publicar y se comprueba de nuevo tras remontar.
No se admite reducción ni reparación implícita de bloques huérfanos.
No ejecutar con QEMU u otro escritor activo: el bloqueo es consultivo.
No se habilita ampliación de dispositivos físicos ni redimensionado
automático del instalador. Pendientes compilación, pruebas y aceptación.

### Avance #239 — fsck y reparación conservadora del bitmap

`--fsck-v12` continúa siendo exclusivamente de lectura. Se añade una
operación explícita de mantenimiento offline:

```sh
cargo run -p sosofs --features std --example migrate -- \
    --partition 2 --reclaim-v12 disco.img --offline
```

Sólo recupera bloques marcados como ocupados sin referencia desde la
generación comprometida, después de comprobar el árbol completo, las
referencias, los inodos y CRC de datos. No reconstruye inodos, directorios
ni bloques vivos marcados como libres. Publica el mapa por CoW y verifica
un nuevo montaje bajo el mismo bloqueo de imagen. Si no hay espacio
libre previo para el bitmap alternativo, falla sin reutilizar los bloques
que pretende recuperar. Un error de E/S exige remontaje e inspección.
No se modifica la geometría GPT ni se admiten dispositivos físicos.
Conservar una copia verificada y detener todo escritor antes de utilizarlo.
Pruebas de idempotencia, ENOSPC, cortes y rechazo de asignaciones vivas
ausentes añadidas; pendientes de compilación y ejecución.

### Avance #239 — creación directa de una raíz nueva

El builder de host escribe directamente inodos v12 con la misma política
de permisos que la migración (rutas virtuales, ejecutables, secretos y
propietarios de homes explícitos). Antes de escribir datos exige ambos
superbloques vacíos y publica marcadores de protección; los superbloques
v12 sólo se publican tras sincronizar árbol, datos y bitmap.

```sh
cargo run -p mkfs-soso -- --v12 rootfs root-v12.img 4096
cargo run -p sosofs --features std --example migrate -- \
    --partition 2 --create-v12-root rootfs disco.img --offline
```

El primer comando publica una imagen nueva verificada sin sobrescribir
destinos; el segundo prepara una raíz dentro de una partición GPT
completamente vacía de una imagen regular desechable y bloqueada.
No crea ni cambia GPT, no toca otras particiones, no acepta discos
físicos ni reemplaza una instalación existente. Si la construcción GPT
falla, se descarta la imagen candidata. Los tests comparan la política
con la ruta de migración, comprueban ENOSPC, protección de formatos y
que GPT y las demás particiones no cambian.

Todavía no hay instalación física v12. v11 sigue siendo el formato
predeterminado. No se certifica v12 ni se escribe la ROG.
Compilación y pruebas de estos cambios pendientes.

### Avance #239 — admisión candidata de raíz GPT instalada

La feature explícita `v12-installed-root` (incluye `v12-root`, nunca por
defecto) añade la raíz escribible sobre NVMe slot 0. Se validan ambas
copias GPT, identidad de raíz y ESP, alineación 4 KiB, declaración
installed ligada a la ESP y journal de resize exactamente idle. Se
fija una capacidad de partición p2; cada escritura comprueba los 8
sectores completos antes de emitir E/S y el flush va al mismo NVMe.
La capacidad no se expone a usuariospace ni se usa en el VFS legacy.
Se conservan los bloqueos del ABI raw, cambios GPT y escrituras ESP
y modelos; el backend v12 conserva el fencing ante error de E/S.
USB, NVMe slot 1 y otros backends GPT siguen rechazados para escritura.

```sh
cargo xtask test-install-v12
```

Arnés opt-in: realiza la instalación v11 en QEMU, migra una copia y
arranca otra copia independiente con el kernel candidato, intenta
escribir por SSH, comprueba los datos y CRC en un montaje offline y
compara cada byte fuera de p2. Después comprueba rechazo de un
journal de resize pendiente, sin alterar los superbloques. La copia
reservada para verificar la recuperación v11 permanece separada.
Pendientes compilación y ejecución; no se ha demostrado aún el
arranque completo. OTA con cambios pendientes sigue bloqueada; tampoco
se amplían modelos ni se activa resize GPT online. Quedan por cerrar
servicios nativos, OTA/rescate y el instalador físico antes de cambiar
el formato predeterminado.

### Avance #239 — preparación nativa y servicios de arranque

> **Sustituido (2026-12-28).** `--prepare-v12` ya no existe: `soso-install`
> escribe directamente una raíz v12 desde el live, conservando modelos y WiFi.
> Es el camino B. Falta probarlo en la ROG.

El instalador nativo dispone de `soso-install nvme0 --prepare-v12`.
Este modo sólo prepara un destino vacío desde un USB legacy: requiere
destino explícito, no acepta `--force`, exige raíz v11 alineada y
superbloques válidos e iguales antes/después de clonar, pausa de logs,
GPT destino certificada y lectura de vuelta de la identidad installed.
No publica una petición UEFI ni convierte a v12. La conversión final
sigue siendo offline y requiere backup verificado y kernel candidato.
No se modifica el ABI raw para saltarse la protección v12.
El instalador ordinario y el formato predeterminado siguen siendo v11.

El kernel candidato pasa un argumento de arranque explícito a init:
`v12-candidate` inicia sosh y TLS, sin recuperación Compose, envío de
avisos de crash ni confirmaciones OTA. La marca
`V12_CANDIDATE_SHELL_READY` sólo acredita la disponibilidad de la shell.
SSH obtiene claves mediante lecturas acotadas y autorizadas de la raíz
v12 en el arranque coherente, sin consultar VFS legacy ni leer la semilla
ML-DSA desde el contexto de otra tarea. Una pareja incoherente no admite
autenticación SSH. Los procesos con padre kernel en la raíz candidata,
incluidas las sesiones SSH, no heredan las capacidades globales de
arranque; UID 0 no implica permiso raw ni administración del host.

`test-install-v12` añade un destino independiente para comprobar la
preparación, el rechazo de flags incompatibles, ausencia de nueva
petición de arranque, integridad GPT y la identidad instalada. También
exige la marca de shell, autenticación SSH y rechazo de capacidades
raw/log en un descendiente antes de comprobar escritura persistente.
Todos estos tests siguen sin compilar ni ejecutar. No se acredita
todavía el funcionamiento de TLS, WM, modelos, logs persistentes,
servicios privilegiados, OTA, ni una instalación física directa v12.
La conversión física in situ requerirá un camino de mantenimiento
específico, no una excepción a las escrituras raw.

### Avance #239 — logs nativos y firmware de la distribución

La raíz candidata v12 dispone de un escritor de los tres flujos nativos
en `/var/log`. Conserva los cursores, marcas de pérdida y suspensión
por fallo del log legacy, con lotes de hasta 4000 bytes de ring más
marca (máximo 4096 bytes por append). Sólo se inicia tras la comprobación
de coherencia OTA, usa try_lock del volumen sin consultar PROCS y no
retira ni escribe el log de la ESP. Los nombres están cerrados; se
comprueban los ancestros y los cuatro ficheros de cada flujo, sin
seguir enlaces ni aceptar aliases, propietarios ajenos o permisos de
escritura para grupo/otros. El modo de ficheros activos e históricos
es 0600; la política de migración también protege los logs existentes.
La rotación mantiene tres históricos mediante transacciones CoW
individuales; un corte puede dejar huecos en el histórico, no una
rotación global atómica. No se fuerza E/S en panic.

El camino lxdde de firmware utiliza la vista autorizada v12 tras
admisión de una pareja de arranque coherente, sin fallback legacy.
Sólo admite ficheros regulares bajo `/lib/firmware/`, raíz y
ancestros protegidos, blobs públicos root-owned sin aliases ni
symlinks, hasta 64 MiB por petición, con reserva de memoria comprobada.
Los paquetes que usan symlinks deberán materializar y verificar esos
blobs o recibir un resolvedor confinado explícito antes de certificarse.

Tests host añadidos: lotes y pérdidas, privacidad de logs, rotación,
remontaje, rechazo de enlaces y escapes de firmware. El arnés de
instalación comprueba cabeceras y permisos de los tres logs persistidos
desde el host. Compilación, ejecución, pruebas reales GPU/WiFi y cortes
durante rotación pendientes.

Modelos: el camino legacy de montaje puede ampliar el volumen y no
queda habilitado al montar v12. Se mantiene bloqueado hasta disponer
de una capacidad fijada a la partición de modelos, admisión de sólo
lectura y pruebas de autorización de los servicios que lo consumen.
No se amplía el ABI raw ni se otorga ModelStore al init candidato.
No se activa v12 por defecto.

### Avance #239 — admisión Sosomfs de solo lectura

Tras admitir la raíz candidata instalada y comprobar la coherencia del
arranque, se certifican ambas GPT y la identidad de p3. El dispositivo
de modelos fija su extensión en NVMe 0, comprueba los rangos antes de
cada lectura, excluye cualquier bloque parcial de cola y rechaza toda
escritura y flush. El volumen se monta en CANDIDATE_MODELS, separado
del MODELS legacy y sin grow, scratch ni importación. Un fallo de
admisión no impide que arranque la raíz.

El montaje Sosomfs estricto selecciona el superbloque CRC-válido más
reciente y comprueba su geometría de volumen único, capacidad y
catálogo (máximo 16 MiB de catálogo serializado). Valida nombres,
rutas, duplicados, extents, prefetch y límites antes de publicar el
volumen. El parser general también rechaza contadores imposibles y
registros truncados antes de reservar memoria.

Tests host: catálogo válido y lectura, superbloque nuevo inválido,
desbordamientos, extents fuera de volumen, escapes y duplicados,
contadores malformados y registros truncados. El arnés de instalación
exige V12_MODELS_RO_MOUNTED y compara todos los bytes fuera de p2;
comprueba que un resize pendiente no admita p3 y que la sesión SSH
no pueda importar ni reservar scratch.

Pendientes compilación y ejecución. No se habilitan escrituras ni se
conceden capacidades ModelStore a init o SSH. Los límites de catálogo
y geometría deben validarse con los modelos empaquetados reales antes
de activar v12 por defecto.

### Avance #239 — descriptores de modelos

El volumen candidato construye un índice inmutable acotado de archivos
y directorios bajo /models (máximo 65536 nodos, identidades sintéticas).
Sólo el namespace raíz no confinado accede a ese montaje; no se
introduce acceso implícito desde contenedores. Los leases v12 mantienen
identidad de tabla de descriptores, epoch, namespace y credenciales,
incluidos duplicación, delegación a procesos no confinados y cierre.
Se exponen open/read/stat/fstat/getdents, acceso relativo a directorio
y cwd mediante la ruta común de ambos ABI. Los ficheros son 0444 y
los directorios 0555. El camino explícito de modelos rechaza creación,
truncado, cambios de metadatos y ejecución. No usa VFS legacy ni
expone el dispositivo al importador.

Las lecturas aleatorias verifican el CRC de cada extent tocado antes
de devolver datos, incluso si empiezan a mitad del extent; se rechazan
rangos solapados (incluidos extents compartidos, pendientes de soporte).
El mmap reutiliza exclusivamente snapshots residentes privados RO/NX
de hasta 16 MiB por llamada. No se habilitan aún mappings perezosos
para shards grandes, escrituras, mappings compartidos ni ejecutables.
El recorrido explícito no sigue symlinks al montaje ni admite '..'
desde el interior; queda pendiente la semántica general de montaje
VFS (incluidos alias y la entrada sintética en el listado de /).

Pruebas añadidas: CRC aleatorio y cola parcial, prueba nativa de
listado, stat/fstat, dup con offset compartido, cwd, rechazo de
escritura y mmap persistente tras cerrar el FD. test-install-v12 exige
la marca V12_CANDIDATE_MODELS_IO_OK. El ABI Linux comparte los leases
y el camino mmap, pero aún necesita un test de aceptación específico.
Compilación y ejecución pendientes. Próximo bloque: mappings grandes
acotados y perezosos con validación de integridad, sin abrir el VFS
legacy; después aceptación de aplicaciones reales y WM.

### Avance #239 — mmap perezoso de modelos

Los descriptores de modelos autorizados reservan ahora una región
privada RO/NX de tamaño acotado por el fichero, la ventana virtual y
la cuota existente, sin el límite de snapshot de 16 MiB. No leen ni
reservan frames de payload al crear el mapa. El fault dedicado toma
la identidad inmutable del modelo, valida la región y el namespace,
comprueba CRC a través de Sosomfs y publica la página de 4 KiB sólo
si la lectura tuvo éxito. No utiliza los caminos huge/racimo legacy.
La última página se rellena con ceros fuera de la longitud solicitada.
Cerrar el descriptor no elimina el mapa; munmap parcial conserva los
offsets. mprotect, crecimiento, MAP_FIXED y fork privado conservan
los bloqueos de mappings protegidos. Linux utiliza MAP_PRIVATE RO.

Límite importante: no se conecta este backing a reclaim todavía.
El TLB shootdown global actual es asíncrono y la cola legacy puede
reciclar un frame antes de la invalidación remota. Las páginas tocadas
permanecen residentes hasta munmap/exec/exit; munmap de modelos en
un espacio compartido devuelve EBUSY. Se pueden reservar mappings de
varios GB, pero recorrer todo el fichero todavía puede agotar RAM.
Hace falta invalidación SMP confirmada y coordinación reclaim/munmap
antes de habilitar expulsión o prometer inferencia out-of-core.

Prueba nativa ampliada: página final parcial con ceros, rechazo de
mprotect W/X y mremap, selección del mayor shard del primer modelo,
mmap de hasta 64 MiB (según fixture), faults primero al final y luego
al principio, datos correctos tras cerrar FD y munmap interior.
No garantiza que el fixture actual tenga un shard mayor de 16 MiB.
Pendientes compilación, ejecución, prueba Linux y pruebas SMP.
Siguiente bloque: reclamación segura y pruebas con fixture grande
dedicado, después aceptación de aplicaciones y escritorio.

### Avance #239 — límites de fault y preparación de reclaim

La cuarentena de frames y los tickets de invalidación TLB ya están en
la rama; las copias de usuario validan y acceden bajo el mismo candado
de tablas. El fault de modelos comprueba ahora el intervalo exacto
dentro de la región, alineación, offset sin desbordamiento, permisos
RO/NX y ausencia de memoria compartida. Conserva el límite original
de bytes solicitados al partir una región; el resto de la última
página queda a cero. Antes de asignar el frame consulta el reclaim
existente para recuperar memoria de otros mappings evictables.

Regresiones añadidas: intervalos inválidos y desbordamiento, offset
no nulo, unmap de la primera página antes del fault de la segunda,
lectura correcta y cola a cero tras cierre de FD. La prueba nativa
forma parte de test-install-v12. No se han ejecutado ni compilado.

Los frames de modelos v12 siguen fuera de la cola de reclaim y se
mantiene EBUSY en munmap de modelos compartidos por hilos. Antes de
relajar estas restricciones se debe validar la cuarentena bajo SMP,
los caminos de acceso directo a buffers de usuario y DMA, el
agotamiento bajo presión y la recarga tras expulsión. No se certifica
inferencia out-of-core ni se cambia el formato predeterminado.

### Avance #239 — autorización de buffers y DMA antes de reclaim v12

Los copyin/copyout de syscalls, notificaciones de wait/clone/exit y
copias CPU de la GPU que usaban AddrSpace::read/write directamente
comprueban ahora permisos de usuario bajo el mismo candado que la
copia. Se mantienen las escrituras internas de inicialización de
snapshots, que no son copyout al llamante. La notificación de join
nativa sólo despierta el futex cuando ha podido escribir el resultado.
La traducción de una ventana DMA ya fijada comprueba rango de usuario
completo y permisos de las PTE bajo el candado de tablas; el fallo
impide entregar las direcciones físicas al dispositivo.

El fixture nativo de modelos comprueba EFAULT al usar la vista RO
como destino de fstat antes y después del primer fault y de read tras
materializarla; se comprueba que los bytes originales se conservan.
No se han compilado ni ejecutado los tests. Estos cambios no
certifican todavía los caminos de DMA ni la concurrencia de fallos
con reclaim. Sigue desactivada la expulsión de páginas de modelos
v12 y no se cambia el formato predeterminado.

### Avance #239 — reclaim experimental de modelos y prueba de refill

La cola identifica espacios por ID monotónico, no por el marco PML4
reutilizable. El trabajo bajo presión tiene un presupuesto de 4096
víctimas; los frames en cuarentena no cuentan como libres. La admisión
DMA valida el intervalo y reserva su registro de forma fallible. Se
elimina la inversión FRAME_ALLOC → RECLAIM en meminfo.

La feature explícita `v12-test-model-reclaim` habilita el registro de
páginas de modelos RO/NX verificadas por CRC. La expulsión conserva el
backing y el offset; sólo separa la PTE si su identidad física coincide,
no está fijada por DMA y retira el frame mediante el ticket TLB. La
feature incluye una única expulsión determinista para el fixture: al
tocar la primera página tras la última, separa esta última y exige
un fault posterior con recarga verificada. El arnés comprueba las
marcas ordenadas V12_MODEL_TEST_EVICTED y V12_MODEL_TEST_REFILLED,
además de los bytes comprobados por el guest.

```sh
SOSO_V12_TEST_MODEL_RECLAIM=1 cargo xtask test-install-v12
```

Ejecutar sobre la copia desechable y repetir con 2 y 4 CPUs. Prueba
incorporada, no compilada ni ejecutada. Sin la variable y la feature
se conserva el comportamiento residente anterior. Falta validar
presión real, concurrencia SMP/DMA, prefault de buffers grandes
(que puede devolver EFAULT bajo presión) y el ABI Linux. La expulsión
forzada es exclusivamente de prueba; no habilitar en producción.

### Avance #239 — exclusión de pins y copyin bajo reclaim experimental

Los intervalos de pin usan una única comprobación semiabierta, con
regresiones de extremos coincidentes, intervalos vacíos y solapamientos.
Antes de la expulsión determinista, la prueba del kernel fija la
página, comprueba que tanto la expulsión como la mutación explícita
se rechazan y que la identidad física no cambia; libera el pin y
exige que vuelva a permitirse la mutación. El arnés requiere las
marcas PIN_EXCLUSION_OK, EVICTED y REFILLED en ese orden. No utiliza
hardware DMA real.

En la feature experimental, user_slice fija el intervalo de entrada
antes de materializarlo y conserva el pin hasta terminar la copia.
Se valida el límite de syscall antes de reservar y la reserva del
buffer de kernel es fallible. La inyección determinista sólo se
dispara en faults de ring 3, no en prefaults de syscall. La prueba
guest copia bytes que cruzan dos páginas de modelo no materializadas
a un fichero v12, verifica su contenido y elimina el fichero. Las
lecturas de comprobación de la página expulsada son volátiles.

El arnés experimental añade tres rondas de dos procesos independientes
que mapean y leen modelos y comprueban copyin y limpieza al salir.
Ejecutar en copias desechables con `SOSO_QEMU_SMP=2` y luego con
`SOSO_QEMU_SMP=4`, junto a `SOSO_V12_TEST_MODEL_RECLAIM=1`.
No se ha compilado ni ejecutado el arnés. Falta prueba de presión
física de memoria, DMA real, concurrencia de hilos en un mismo espacio,
validación Linux y auditoría de las demás rutas de prefault/transferencia.
No se habilita reclaim v12 por defecto.

### Avance #239 — presión física de memoria y devolución del frame

La feature separada `v12-test-model-pressure` (incluye la de reclaim)
reserva temporalmente frames del asignador físico hasta quedar por
debajo de su marca de agua, con un máximo de 2 GiB de reserva y
capacidad de devolución preparada previamente. No publica los frames
reservados en PTE ni en dispositivos. Invoca el reclaim ordinario,
exige la expulsión de una página de modelo y que la página fijada
conserve exactamente su identidad física. Devuelve todos los frames
reservados aun cuando falle una comprobación.

La prueba guest vuelve a leer los bytes originales de la víctima.
El arnés exige tanto el fault con recarga verificada como una
observación de la devolución de su frame al asignador tras completar
el ticket de invalidación TLB en todas las CPU objetivo. La observación
se emite fuera de los candados de la cola y del asignador.

```sh
SOSO_V12_TEST_MODEL_PRESSURE=1 SOSO_QEMU_SMP=2 cargo xtask test-install-v12
SOSO_V12_TEST_MODEL_PRESSURE=1 SOSO_QEMU_SMP=4 cargo xtask test-install-v12
```

Usar el guest desechable y el tamaño de memoria habitual de 2 GiB;
una memoria mayor puede superar el presupuesto explícito del fixture.
Prueba incorporada, no compilada ni ejecutada. La reserva física
controlada no equivale todavía a ejecutar una inferencia con un modelo
mayor que la RAM. Pendientes validación SMP real, presión sostenida,
hilos del mismo espacio, DMA real, ABI Linux y aplicaciones nativas.
La feature permanece desactivada por defecto.

### Avance #239 — reclaim en espacios compartidos por hilos

El rechazo de mprotect sobre snapshots v12 se hace antes de borrar
registros de reclaim; anteriormente una petición denegada podía dejar
una página de modelo residente sin registro. La instalación de PTE de
modelo comprueba dirección de usuario, alineación y límite y realiza
la invalidación local al instalar una nueva hoja.

La prueba guest crea un mapping RO de dos páginas, cierra el descriptor
y arranca cuatro hilos del mismo espacio. El padre materializa la primera
página, verifica que munmap compartido sigue rechazándose con EBUSY
y que mprotect no puede convertir el modelo en escribible. Los hilos
comprueban repetidamente 32 bytes que cruzan el límite de página.
La feature experimental provoca una única expulsión de la primera
página al materializar la segunda desde un hilo y exige una nueva
recarga verificada. El arnés requiere las marcas SHARED_EVICTED,
SHARED_REFILLED y la finalización correcta de los cuatro workers.
El padre espera a todos antes de desmapear, con reintento acotado
si todavía queda una referencia temporal de salida de hilo.

Pruebas incorporadas, no compiladas ni ejecutadas. Queda por validar
la ejecución con varias CPU reales/virtuales, la presión sostenida
con working sets superiores a la RAM, DMA real y ABI Linux.
No se habilita el reclaim experimental en producción y se conserva
la restricción de munmap explícito de modelos compartidos.

### Avance #239 — streaming por encima de RAM y mmap Linux

El arnés opcional `SOSO_V12_TEST_MODEL_STREAM_MIB` exige una huella
virtual al menos 64 MiB mayor que la RAM configurada de QEMU (máximo
4 GiB). Requiere un árbol .som materializado con un shard de al menos
16 MiB. El guest mantiene aliases privados del mismo shard abiertos
simultáneamente, cierra el descriptor, recorre todas las páginas dos
veces y compara muestras de cada página con la lectura por descriptor.
No desmapea entre pasadas. El kernel experimental contabiliza sólo
expulsiones efectivas de modelos por el camino de presión ordinario,
no por la inyección determinista. El arnés exige al menos 4096
expulsiones y ambas pasadas correctas. Ejemplo:

```sh
SOSO_MODELS_DIR=/ruta/al/modelo-som SOSO_QEMU_MEM=2G SOSO_QEMU_SMP=4 \
  SOSO_V12_TEST_MODEL_STREAM_MIB=2304 cargo xtask test-install-v12
```

El directorio debe contener un modelo válido; si no se fija el tamaño
de su partición, se calcula a partir de ese árbol. Es una prueba de
working set superior a RAM, no una inferencia ni una garantía de que
un modelo físicamente mayor que RAM funcione. Puede ser costosa por
el camino de verificación CRC de los faults. No ejecutada ni compilada.

El ABI Linux utiliza el lease capturado para crear mappings privados
RO/NX de modelos, permite hints no fijos sin reemplazar regiones,
alinea la extensión de fichero a páginas y rellena con ceros sólo
la cola final tras EOF. Se rechazan páginas completas fuera del fichero
porque no se implementa SIGBUS para este backing. Se mantienen los
rechazos de MAP_FIXED, MAP_SHARED, escritura y ejecución y la política
anterior para snapshots residentes. Tests unitarios de extensión
incluidos; pendiente una prueba ELF Linux en el guest y validación
integral. No se habilita reclaim en producción.

### Avance #239 — aceptación Linux ELF de modelos instalados

Se incorpora `scripts/linux-tests/v12-linux-models.c`, un ELF x86-64
estático sin libc marcado explícitamente con el ABI Linux. El guest
nativo descubre un shard del catálogo de modelos y pasa su ruta al
ejecutable como argv[1]; exige el código de salida 0, no sólo una
marca escrita por el hijo. La regresión usa syscalls Linux reales:
openat, pread64, mmap, fstat, read, lseek, munmap y close.

Comprueba offsets no nulos, hints no fijos sin reemplazo, longitud
redondeada a página, último bloque del fichero, rechazo de páginas
completas más allá de EOF, cierre de descriptor antes del acceso,
split antes del fault de la región superviviente, rechazo de
MAP_SHARED, MAP_FIXED (también anónimo), MAP_FIXED_NOREPLACE,
mprotect W/X, mremap y copyout sobre páginas RO tanto lazy como
residentes. Un read denegado no puede avanzar el offset. Los
shards empaquetados normalmente tienen tamaño alineado: la cola EOF
no alineada queda cubierta también por las pruebas unitarias de
extensión, pero falta un fixture de disco con EOF no alineado real.

El arnés test-install-v12 compila el ELF, lo instala y concede
ejecución exclusivamente en la copia desechable del root candidato
mediante un adaptador de bloques limitado a p2. Comprueba los límites
de la partición e integridad tras instalarlo, y exige la marca
V12_CANDIDATE_LINUX_MODELS_OK en la sesión SSH. No cambia la imagen
origen, el rootfs distribuido, las otras particiones ni las políticas
de ejecución del kernel. Se mantiene la comparación posterior de
todos los bytes ajenos a p2.

Prueba incorporada, no compilada ni ejecutada. Sigue pendiente
validación integral con y sin reclaim experimental, Linux dinámico
(PT_INTERP no admitido en este root), DMA real, aplicaciones nativas,
escritorio y recuperación/OTA. No se activa reclaim por defecto.

### Avance #239 — aplicaciones nativas y servicio TLS

La aceptación de root instalado incluye la ejecución real de mkdir,
cp, mv, cat, echo, ls, rm, sosh y soso-std-test. El fixture crea un
fichero binario de 12 KiB + 17 bytes, lo copia y renombra, comprueba
un pipeline con redirección de entrada/salida y append, verifica
cada byte del resultado y del original, comprueba el listado y
elimina el árbol. Se exigen códigos de salida y contenido correcto,
no sólo que sea posible lanzar los ejecutables.

La shell libera inmediatamente los descriptores de redirección
propios tras spawn exitoso: en v12 la delegación crea un lease para
el hijo y conserva el original en el padre, a diferencia de la
transferencia legacy. El cierre antes del siguiente open evita
retener leases en la shell o cerrar un slot legacy reutilizado.
Coreutils reserva buffers de lectura de forma fallible y conserva
el errno de escritura y cierre, incluido ENOSPC. El test de soso-std
ya no ignora errores de escritura/cierre y limpia su fichero.

La regresión TLS conecta por loopback al servicio iniciado por init,
envía una petición de puerto inválido y exige la respuesta exacta
del proceso de túnel. No utiliza DNS ni servidores externos; prueba
listener, spawn, transferencia del socket y protocolo inicial, no
un handshake TLS real. Ambas regresiones son obligatorias en
test-install-v12, con o sin reclaim experimental.

Implementación sin compilación ni ejecución. Quedan por validar la
suite, la autenticación TLS real, las aplicaciones de escritorio,
inferencia/GPU, Linux dinámico y OTA/rescate. No se amplían las
capacidades globales de los procesos candidatos ni se habilita
el root v12 por defecto.

### Avance #239 — vida de los extremos de pipeline

Los pipes se transfieren al hijo por movimiento (no por delegación de
lease v12). Sosh deja de registrar los extremos transferidos y los
extremos descartados al sustituir stdin/stdout con una redirección.
Así el camino de error sólo cierra extremos todavía propios, nunca una
ranura antigua que haya podido reutilizar un open posterior. Si stdout
se duplica hacia stderr, se cierra el escritor del tubo no utilizado
antes de arrancar al consumidor, para que éste pueda observar EOF.

La regresión de aplicaciones nativas del root instalado comprueba un
pipeline cuyo stdin se sustituye por un fichero, y otro que desvía
stdout a stderr redirigido: exige el contenido binario esperado, la
salida desviada exacta y un fichero de salida del consumidor vacío.
Conserva las comprobaciones anteriores de copia, append y limpieza.
Compilación y ejecución pendientes. No se modifica la semántica de
transferencia del kernel ni se cambia el formato predeterminado.

### Avance #239 — entrada SSH nativa y autorización de arranque

La auditoría del arranque encontró que el cargador v12 sólo admitía
init cuando el padre era PID 0; también rechazaba una sesión SSH
legítima cuando el polling se ejecutaba en contexto de otra tarea.
La admisión candidata permite ahora exclusivamente /bin/sosh en la
consola SSH, con los cuatro centinelas de stdio, sin configuración de
namespace, cuotas, montajes o red, ni descriptores de la tarea actual.
Conserva las credenciales ordinarias sin capacidades globales. Una
ruta de ejecutable no representable por el router v12 ya no puede
caer al cargador legacy cuando la raíz es v12.

La sesión candidata exige el evento de autenticación y pareja de
arranque coherente antes de aceptar shell, exec o subsistema SFTP.
El motd opcional se obtiene una vez en contexto de arranque, con tope
de 4096 bytes; no se consulta el VFS legacy ni se vuelve a leer desde
el polling. Los cambios no conceden privilegios de dispositivos ni
modifican el comportamiento de autenticación de la raíz legacy.

El arnés test-install-v12 exige además una conexión SSH exec sin PTY
con stdout exacto y exit-status 3, y otra que verifica la denegación
de capacidades en sus descendientes con código de salida cero. Se
conserva la prueba interactiva posterior. No se ha compilado ni
ejecutado la suite. La admisión de escritorio y GPU necesita una
política explícita de capacidades de servicio; no se debe resolver
otorgando privilegios globales a init, sosh o sesiones SSH.

### Avance #239 — prueba de admisión gráfica con autoridad mínima

Se añade la feature opt-in v12-test-desktop (sólo imágenes de prueba
instaladas). El host fija el SHA-256 del binario soso-wm construido
fuera del guest. Después de admitir una pareja de arranque coherente
y publicar init como primer proceso, PID 0 puede iniciar una sola
sonda local /bin/soso-wm --fotograma, con stdio por centinelas y sin
opciones de namespace ni red. Se verifica el snapshot ELF exacto
antes de conceder exclusivamente DisplayInput, no heredable. No se
admiten intérpretes ELF ni dependencias DSO sin verificar. Una ruta,
UID 0 o un nombre de proceso por sí solos nunca otorgan esa autoridad.
Los hijos no heredan la capacidad; el exec Linux en v12 atenúa la
autoridad no heredable y devuelve el framebuffer si pierde DisplayInput.

Prueba en imagen desechable (requiere el binario SAL previamente
construido en rootfs/bin/soso-wm):

```sh
SOSO_V12_TEST_DESKTOP=1 SOSO_QEMU_SMP=2 cargo xtask test-install-v12
SOSO_V12_TEST_DESKTOP=1 SOSO_QEMU_SMP=4 cargo xtask test-install-v12
```

El arnés exige la marca de inicio, el resultado real de un fotograma
WM y el exit-status 0 observado por el kernel, fuera del bloqueo de
procesos. La regresión de credenciales SSH exige además EPERM para
operaciones de pantalla, entrada, audio y GPU, incluso con UID 0.
Se añaden aserciones estáticas de aislamiento de la capacidad.

No se han compilado ni ejecutado las pruebas. Si el WM empaquetado
requiere DSOs, la prueba falla cerrada hasta autenticar esas dependencias.
La sonda no habilita el escritorio interactivo, la GPU ni la inferencia,
no concede capacidad al init ni a SSH y no forma parte de producción.
Faltan pruebas negativas de manipulación del binario, validación de
liberación/propiedad del framebuffer y una política de servicios de
producción ligada al manifiesto de release y a sus dependencias.

### Avance #239 — rechazo de WM manipulado y evidencia del framebuffer

La aceptación gráfica positiva exige una presentación de framebuffer
completo observada por el kernel desde el PID autorizado mientras es
su dueño, el código de salida cero y la devolución del framebuffer
a modo texto (sin dueño). No basta una marca impresa por el WM.

Después de esa pasada y de verificar la integridad y los límites de
p2, el arnés modifica la copia desechable del binario soso-wm con un
byte adicional mediante una transacción CoW autorizada. Mantiene la
cabecera ELF y permisos originales y verifica los CRC y el árbol.
Arranca con exactamente el mismo kernel y digest esperado, usando
una NVRAM separada. Exige rechazo explícito por SHA-256, EACCES,
ausencia de inicio/presentación WM y funcionamiento de init y de una
sesión SSH exec sin privilegios. Vuelve a comparar todos los bytes
fuera de p2 con la copia migrada antes de la prueba de resize pendiente.
No se modifica el artefacto original del WM ni el disco de producción.

Pruebas incorporadas, no compiladas ni ejecutadas. El caso positivo
requiere que el WM autocontenido use la syscall de fotograma completo;
no acredita renderizado de ventanas, dependencias dinámicas autenticadas,
interacción gráfica ni GPU. La feature continúa siendo opt-in.

### Avance #239 — dependencias ELF nativas autenticadas

La restricción anterior a un WM autocontenido se amplía al enlazador
nativo eager: xtask enumera DT_NEEDED con readelf en el host de build,
recorre transitivamente rootfs/lib y fija los SHA-256 por basename en
el kernel candidato. Se admiten hasta siete DSOs más el ejecutable,
16 MiB por artefacto, nombres simples y objetos ELF64 x86-64 ET_DYN.
Los artefactos deben proceder del rootfs de construcción de confianza;
no se ejecuta el ELF en el host ni se consulta su cargador dinámico.

Cada petición del enlazador, incluidas las transitivas, obtiene el
snapshot autorizado de /lib en v12 y verifica el digest y formato
antes de mapearlo. Un nombre no fijado, dependencia ausente o digest
incorrecto aborta el spawn con EACCES antes de otorgar DisplayInput.
No se aceptan PT_INTERP ni objetos Linux en esta ruta, ni se abre
el VFS legacy. El manifiesto de prueba reside en el kernel y no
se carga desde la raíz escribible; no es aún un manifiesto OTA firmado.

El arnés exige una marca del kernel por cada DSO esperado durante
la prueba positiva. Si hay dependencias, añade un arranque con un
DSO alterado por CoW y CRC válidos, sin tocar el ELF principal.
Comprueba rechazo de la dependencia, ausencia de inicio y presentación,
SSH ordinario operativo, restauración del digest original e integridad
fuera de p2. Después conserva el caso de manipulación del WM principal.
Si el WM es estático, la prueba negativa de DSO se omite explícitamente.
Se añaden tests host del parser de nombres DT_NEEDED.

No se ha compilado ni ejecutado. Se requiere readelf en el host y
un WM nativo previamente construido. Falta certificar un fixture
realmente dinámico, escritorio interactivo, admisión de GPU y política
de producción ligada a releases. La feature sigue siendo experimental.

### Avance #239 — terminales y cliente nativo bajo el WM fijado

Se corrige la evidencia de presentación: el WM nativo usa
FB_PRESENT_RECT incluso para la primera pantalla completa. El kernel
registra el éxito de un rectángulo que cubre todo el framebuffer
lógico, no el de una actualización parcial ni un resultado fallido.
Se conserva la observación de FB_PRESENT completo.

La variante v12-test-desktop-apps (opt-in) admite un único WM fijado
con el argumento exacto --prueba-v12. Tras el fotograma inicial,
reutiliza la prueba de dos terminales PTY, composición de un cliente
nativo demo-cliente y transición de visibilidad de sus ventanas.
Comprueba las aperturas de terminal por separado y cierra sus PTY
matrices y mata sus hijos al finalizar, también en caso de timeout.
La sonda vuelve a consola y no necesita compositor GPU.

El kernel verifica antes de publicar descriptores que los hijos
directos del WM de prueba no tengan capacidades globales ni namespace
nuevo. Registra el número de shells PTY y clientes publicados; el
arnés exige exactamente dos shells y un cliente, éxito de la prueba,
fotograma, código de salida cero y devolución de framebuffer.
La modalidad corta --fotograma continúa disponible. Se conservan
los casos negativos de manipulación del WM y de sus DSOs.

```sh
cargo xtask sal-build
SOSO_V12_TEST_DESKTOP_APPS=1 SOSO_QEMU_SMP=4 cargo xtask test-install-v12
```

Implementación y pruebas aún sin compilar ni ejecutar. No es un
escritorio interactivo permanente: no certifica entrada física,
compositor GPU, navegador ni inicio de sesión de producción. La
siguiente aceptación debe comprobar más aplicaciones, salida por
fallo y ausencia de recursos huérfanos después de la prueba.

### Avance #246 — integración del montaje de modelos en la raíz candidata

Se continúa la fase A en el mismo PR de estabilización. El montaje
inmutable de Sosomfs aparece en el listado de la raíz por ambos ABI,
con la misma identidad sintética que stat/open/fstat de /models. Si
existe un directorio marcador en el SosoFS escribible, se sustituye
su entrada visible sin modificarla; si no existe, se añade una única
entrada después de los puntos Linux (primera entrada nativa). La
paginación mantiene el cursor ordinal, valida LIST_DIRECTORY por el
descriptor autorizado y no exige permiso de lectura sobre el
marcador oculto. Sólo se aplica al inode raíz, sin scope ni namespace
de contenedor, tras montar el catálogo candidato.

Se permite la navegación con punto y padre dentro de /models, mediante
resolución de cada componente contra el índice inmutable. Un nombre
ausente seguido de ".." falla ENOENT; una hoja regular seguida de
"." o ".." falla ENOTDIR. Escapar del montaje por ".." sigue
prohibido; para volver a la raíz se usa una ruta absoluta. No se
habilitan alias por symlink, escrituras, ejecución ni montajes de
contenedores.

Regresiones nativas y Linux: identidad de /models en getdents paginado,
exactamente una entrada, EOF, navegación de padres y rechazo de
escapes. La variante sin marcador físico sólo modifica una copia
desechable e íntegra de la instalación:

```sh
SOSO_V12_TEST_NO_MODELS_PLACEHOLDER=1 cargo xtask test-install-v12
```

Conservar también una pasada con el marcador habitual. No se han
compilado ni ejecutado estos cambios. No se certifica el arranque
instalado ni se cambia el formato predeterminado. Próximos bloques:
aceptación y limpieza de recursos del escritorio, aplicaciones nativas,
OTA/rescate e instalación directa.

### Avance #246 — cierre y reutilización de recursos del escritorio

La prueba WM exige líneas completas de salida de ambas terminales, no
caracteres aislados del saludo o del comando escrito. Conserva los PID
originales, cierra todos los paneles activos (incluidos clientes con
negociación incompleta), sus descriptores y segmentos SHM, también en
caso de timeout. El kernel registra los PID y espacios de direcciones
de los hijos antes de publicarlos. Tras una salida exitosa espera a que
hayan desaparecido las tareas del WM y las sesiones PTY, todos los
maestros estén liberados, no queden segmentos SHM de los espacios
registrados y la consola haya recuperado el framebuffer. La marca
V12_DESKTOP_TEST_CLEANUP_OK se emite fuera de PROCS.

Se corrige el ciclo de vida de maestros PTY: dup/dup2 e I/O en vuelo
mantienen referencias, el cierre último reserva la ranura durante la
muerte de sus esclavos, y no se reutiliza mientras un esclavo previo
siga vivo o ejecutándose. Los cierres diferidos se drenan también en
el planificador. La admisión a otra PTY exige un maestro del llamante,
fijado durante la carga ELF y revalidado bajo PROCS; la publicación
de la nueva sesión y su primer plano se hace bajo el mismo candado.
No se añaden capacidades de dispositivos a las tareas ordinarias.

El arnés exige, después del cierre, que un hijo SSH ordinario pueda
abrir las ocho ranuras, detectar agotamiento, duplicar/cerrar sin
liberación prematura, sustituir un maestro con dup2 y recuperar el
puerto del WM sin ganar autoridad gráfica. Estas regresiones forman
parte de SOSO_V12_TEST_DESKTOP_APPS=1 cargo xtask test-install-v12.
No se han compilado ni ejecutado los cambios; se mantiene pendiente
la aceptación SMP del nuevo ciclo de vida, la salida por fallo del
WM y el escritorio permanente. No cambia la configuración de CI,
el formato de raíz predeterminado ni la política de migración.

### Avance #246 — aceptación SSH y segundo arranque instalado

El arnés de test-install-v12 verifica un canal SSH sin PTY con 96 KiB
más 17 bytes de datos binarios y EOF, exigiendo igualdad byte a byte
y código de salida cero. Cada prueba de aplicaciones nativas, TLS,
modelos nativos/Linux y variantes experimentales de reclaim/stream
tiene ahora su propia sesión acotada y exige tanto el estado de salida
como todas sus marcas completas. No se reintentan pruebas fallidas
sobre el guest persistente. Se conserva una sesión interactiva PTY
para credenciales y escritura del marcador persistente.

Después del primer montaje offline íntegro, se arranca de nuevo
la misma copia instalada en un guest nuevo. Se exige raíz GPT v12,
shell, lectura exacta del marcador mediante cat por SSH y credenciales
sin capacidades globales. En las variantes de escritorio también se
espera la salida y liberación del framebuffer, y en la de aplicaciones
la limpieza de recursos. Se vuelve a verificar la integridad offline,
los bloques sin referencia y todos los bytes ajenos a la raíz antes
de alterar los fixtures negativos de DSO/ELF y resize.

Pruebas añadidas, sin compilación ni ejecución todavía. Un reinicio
QEMU no equivale a certificar durabilidad eléctrica ni la instalación
en hardware real. Pendientes aceptación SMP, salida por fallo del
WM, OTA/rescate y la instalación directa. Sin cambios en la fase B,
las capacidades de producción, el formato por defecto ni la
configuración global de CI.

### Avance #246 — admisión OTA y rescate antes de init

La raíz v12 candidata todavía no ejecuta la recuperación OTA ni
publica confirmaciones. Se endurece la admisión de sólo lectura:
sólo se admiten decisiones cerradas (Idle, Confirmado, Revertido),
sin agotamiento de secuencia y con reconciliación normal del diario.
Si hay suelo persistente, se lee la versión real de /etc/soso-release
mediante la vista nativa autorizada y se exige que sea inequívoca,
cumpla el suelo y coincida con la versión efectiva del registro.
No basta con comparar dos valores declarados por la propia ESP.

Tests unitarios de las decisiones, suelo y versiones incorrectas.
En test-install-v12 se fabrican cuatro registros sintéticos sobre
la copia GPT desechable: armado, rescate, suelo futuro y registro
ilegible. Se exige el motivo de rechazo y el bloqueo de init, sin
shell, modelos, fallback legacy ni cambios de los superbloques o
del registro. Tras las pruebas se restaura el registro original y
se comparan los bytes fuera de la raíz.

No se ha compilado ni ejecutado ninguna de estas pruebas. La ausencia
de suelo sigue permitida en las imágenes experimentales; falta
acreditar la release frontera, comprobar la identidad/version del
kernel y distinguir de forma estricta un hueco ESP inaccesible de
uno vacío (incluida la reposición temprana legacy). Queda pendiente
conectar y validar el escritor transaccional v12, la publicación
durable ESP y el ciclo completo aplicar/confirmar/revertir/rescatar
con cortes. No se conceden capacidades nuevas ni se habilita OTA
de producción.

### Avance #246 — protección EFI antes de montar v12

El descubrimiento GPT fija una guarda irreversible durante el arranque
si encuentra un marcador protegido (v12, migración interrumpida o
formato SosoFS desconocido). El backend de escritura de la ESP la
comprueba antes de emitir E/S, incluso cuando aún no se ha montado
la raíz o se rechaza su geometría. La inicialización de huecos OTA
sólo localiza las entradas existentes, sin reposición, asignación ni
reubicación FAT. El escritor updslot devuelve EROFS en este caso.

La lectura de SOSOTXN.BIN en una raíz candidata GPT protegida exige
un hueco preexistente, de tamaño correcto, contiguo y legible. Un
fallo de localización no se interpreta como registro vacío. Se
conserva la semántica legacy y de fixtures autónomos sin ESP.

El arnés test-install-v12 exige la marca de descubrimiento de sólo
lectura y añade una copia desechable independiente con dos casos:
entrada SOSOTXN.BIN ausente y de 512 bytes. Se exige rechazo antes
de init/modelos y conservación de la entrada, los superbloques y
los hashes de todos los bloques de la ESP. La copia positiva no se
modifica para construir estos casos.

Pendientes compilación y ejecución, auditoría de otros caminos de
escritura (incluido el shim), certificación del suelo y diseño de
una capacidad de publicación OTA v12 estrecha y explícita con
barreras y relectura. No se ha habilitado el escritor OTA ni la
recuperación automática; el bloqueo temprano no constituye una
protección del disco frente a escritores externos.

### Avance #246 — publicación comprobada del registro y diario OTA

El núcleo compartido BootPublication prepara una sola ranura de
SOSOTXN.BIN, valida la secuencia, el suelo y la posición física de
las ranuras anteriores, construye la imagen esperada de los 4 KiB
y exige que el registro seleccionado sea exactamente el nuevo.
La relectura posterior al flush compara todos los bytes, también
las ranuras no modificadas. El escritor EFI existente (legacy)
usa esta comprobación bajo su mutex y bloquea nuevas publicaciones
durante el mismo arranque si una escritura, flush o relectura falla.

Para el diario nativo, pick_native exige que las copias legibles
tengan formato soportado, inventario válido y paridad de secuencia
correcta; una copia cortada puede quedar detrás de otra íntegra.
prepare_native_advance exige un único incremento de secuencia,
identidad, versiones, hashes de kernel e inventario inmutables.
El adaptador del recuperador temprano v12 prepara ese avance,
reemplaza por CoW sólo la copia alterna y relee las dos copias
para verificar la nueva y la conservación exacta de la anterior.
La admisión v12 también rechaza directorios de operación no
canónicos, diarios inválidos, agotamiento de secuencia y versiones
del diario que no coincidan con el registro EFI.

Se añaden pruebas unitarias de publicación exacta, escritura
cortada, alteración colateral, ranura incorrecta, secuencia
obsoleta, pérdida del suelo, formato futuro y salto de secuencia.
No se han compilado ni ejecutado.

El recuperador v12 sigue en sólo lectura; no se ha conectado este
adaptador a una recuperación activa ni levantado la guarda EFI.
Faltan una capacidad de escritura EFI específica (no el syscall
genérico), certificar propiedad y no solapamiento de los clusters,
separación física de ranuras en medios 4Kn, validación de todas las
transiciones y pruebas de cortes. Antes de habilitar rescate, su
cierre de diario debe publicar cada avance por separado: el cierre
legacy puede incrementar dos veces la secuencia, que la nueva
publicación nativa rechaza deliberadamente. También queda pendiente
el tratamiento del diario PREPARADO tras un corte entre armado EFI
y diario ARMADO.

### Avance #246 — transiciones durables OTA y cortes de armado

El aplicador compartido resuelve explícitamente el corte con EFI
ARMADO y diario PREPARADO: publica primero el diario ARMADO,
después APLICANDO y sólo entonces modifica la raíz. Las
transiciones inválidas dejan de ignorarse. La cancelación de un
diario ARMADO publica REVERTIDO sin reescribir los ficheros
activos, ya que el contrato impide tocarlos antes de APLICANDO.
La secuencia usa suma comprobada al cambiar de estado y antes
de cada operación de fichero, para no envolver el contador.

La publicación nativa del diario valida que cada incremento sea
un único evento permitido sin modificaciones de progreso, o el
avance de exactamente un fichero dentro de APLICANDO o
REVIRTIENDO. No admite acreditar PROBANDO/CONFIRMADO sin todos
los ficheros aplicados ni cerrar una reversión normal antes de
restaurarlos. Se distingue la cancelación previa al primer
cambio de raíz.

El cierre del diario de rescate legacy publica cada transición
por separado (REVIRTIENDO y REVERTIDO), sin saltar secuencias
ni sobreescribir la copia activa. El recuperador no publica la
decisión final en EFI si algún paso falla. El adaptador nativo
todavía no se habilita para rescate: debe verificar la relación
entre el punto retenido y el inventario de la operación, y
acreditar los progresos necesarios antes de cerrar.

Pruebas de cortes simulados en el armado y aplicación, rechazo
sin escrituras de estados inválidos, cancelación previa,
agotamiento del contador, transiciones nativas y reanudación
tras fallo del segundo paso de cierre de rescate.
Pendientes compilación, ejecución host/QEMU, reserva de toda la
secuencia necesaria antes de iniciar una recuperación, capacidad
EFI estrecha y durabilidad sobre 4Kn. No se levanta la guarda
de escritura EFI de v12 ni se activa OTA de producción.

### Avance #246 — reserva de secuencias e identidad de rescate

El aplicador reserva antes de cualquier escritura el rango de
secuencias necesario para completar la aplicación y una posible
reversión completa, incluidos los cambios de estado y el progreso
por fichero. Una reversión iniciada reserva sus pasos restantes;
la cancelación previa a la aplicación sólo requiere un paso.
Se excluye u64::MAX como valor de agotamiento. No se reserva
espacio físico mediante este cálculo.

El cierre legacy del diario de rescate comprueba todos sus pasos
por adelantado. El recuperador comprueba también que quedan dos
publicaciones EFI (restaurado a prueba y acreditación) antes
de restaurar contenido.

La admisión del punto nativo requiere el mismo ID completo que
el diario y el punto referenciado por EFI, la versión anterior
compatible con el suelo, el GUID de la ESP real, hash y tamaño
del kernel anterior conocidos y exactamente el inventario de
rollback del diario: acción y respaldo por cada ruta. Rechaza
duplicados, rutas no canónicas y modificaciones de los diarios
OTA o de /models. Puntos de otra operación y kernels sin hash
siguen sin acreditarse; no se presupone que puedan recuperarse.

Se incorporan tests de los límites exactos del contador sin
escrituras en el rechazo, inventarios incompletos, destinos
ajenos y rutas reservadas. No se han ejecutado ni compilado.

El recuperador nativo comprueba estas condiciones pero aún
rechaza la ejecución de rescate: falta comprobar el contenido
y progreso por entrada, la identidad del kernel restaurado y
conectar una capacidad EFI estrecha con durabilidad. La reserva
de secuencias EFI para aplicación/confirmación/reversión y
el tratamiento 4Kn siguen pendientes. No se habilita OTA v12
ni se cambia el formato predeterminado.

### Avance #246 — certificación de la capacidad EFI nativa

La certificación de SOSOTXN.BIN comprueba la geometría FAT
contra la partición GPT, la cadena contigua exacta y todas las
copias de la FAT; rechaza enlaces entrantes externos a la cadena,
alias de entradas de directorio (también en subdirectorios),
nombres duplicados y recorridos cíclicos o excesivos. El análisis
es de sólo lectura y está acotado: hasta dos FAT, 4.194.304
clusters, 128 directorios y 65.536 sectores de directorio.
Superar cualquiera de estos límites no concede autoridad de
escritura. No es un fsck general ni una autenticación del disco.

NativeOtaDecision fija la partición y la entrada certificadas
en el mismo NVMe que la raíz instalada; vuelve a exigir GPT
coherente, identidad instalada y resize inactivo. Sólo se puede
construir y leer en el contexto temprano del kernel (PID 0).
La admisión nativa utiliza la lectura acotada y emite
V12_OTA_ESP_CERTIFIED o V12_OTA_ESP_REJECTED; no recurre
al localizador legacy si falla la certificación. La capacidad
no expone escrituras ni LBA arbitrarias.

El formato actual de SOSOTXN.BIN tiene cuatro ranuras de
1 KiB dentro de 4 KiB. No garantiza independencia de ranuras
ante cortes de alimentación en 4Kn ni en medios cuyo dominio
real de fallo sea de 4 KiB (incluido 512e si no hay otra garantía).
BootPublication::independent_slots exige alineación y tamaño
compatible con el dominio de fallo acreditado. La geometría
lógica NVMe es sólo una condición necesaria, no una prueba
de atomicidad ante pérdida de energía. Se necesita un formato
de registro con ranuras separadas físicamente (p. ej. 4 KiB
por ranura), migración offline y compatibilidad del shim,
cliente y herramientas antes de habilitar publicaciones allí.

Tests host de geometría, FAT discordantes, enlaces cruzados,
alias anidados y duplicados, y dominio de fallo. El arnés QEMU
de instalación exige certificación positiva y rechazo de huecos
ausentes o truncados. Sin compilación ni ejecución todavía.
La guarda de escritura EFI sigue intacta; quedan pendientes
la publicación restringida, el nuevo formato para 4Kn,
la protección del shim y pruebas de cortes reales.

### Avance #246 — geometría OTA de 16 KiB y preparación offline

BootLayout distingue explícitamente el fichero legacy de 4 KiB
(cuatro ranuras de 1 KiB) y el nativo de 16 KiB (cuatro ranuras
de 4 KiB), sin cambiar las constantes del ABI anterior ni la
versión lógica de los registros. La selección y publicación
compartidas comprueban tamaño exacto, posición, secuencia,
suelo y relectura completa en ambas geometrías.

expand_legacy_offline prepara un registro ampliado preservando
los bytes de todas las ranuras válidas, incluidos formatos
antiguos y suelo, en el mismo índice. Rechaza decisiones
pendientes, release distinta, registros ilegibles y posiciones
incorrectas. Las ranuras cortadas se descartan sólo en la copia
de salida. El comando de host
cargo xtask ota-expand-record ORIGEN DESTINO RELEASE --offline
lee un fichero regular extraído de 4096 bytes, crea un fichero
nuevo (no sobrescribe), sincroniza y comprueba la relectura.
No instala ni altera una ESP, ni acredita por sí mismo el
diario, shim o kernel que le acompañan.

El recuperador temprano nativo certifica cualquiera de los
dos tamaños y exige inicio alineado a 4 KiB para la geometría
nueva, también en dispositivos de sectores lógicos de 512 B.
Los fixtures GPT sin ESP no necesitan el registro de instalación.
El shim reconoce el tamaño ampliado y no ejecuta sobre él
el buzón, rescate o provisión legacy. El kernel impide
reprovisionar el registro ampliado, incluso fragmentado.
El cliente de recuperación desde live reconoce el registro
nativo para diagnóstico y rechaza restaurar o pedir provisión
legacy en dicho destino. La ABI legacy no concede acceso
a las nuevas ranuras.

Pruebas host de expansión, igualdad de decisión y suelo,
independencia de ranuras y corte en una ranura de 4 KiB.
No se han compilado ni ejecutado. No se ha modificado el
formato que genera el instalador ni ninguna imagen real.
La conversión de un fichero NO equivale a una migración
de disco certificada: faltan el instalador offline alineado,
verificación GPT/FAT y diario, acreditación y sustitución
de todos los lectores antiguos (incluidos medios de rescate),
protección contra downgrade a binarios anteriores y pruebas
QEMU/4Kn. Los binarios ya publicados pueden interpretar mal
el fichero ampliado o intentar reprovisionarlo: no desplegarlo
todavía. La publicación nativa EFI permanece deshabilitada.

### Avance #246 — preparación offline de la imagen OTA ampliada

replace_aligned_offline (sólo feature std) selecciona clusters
contiguos libres alineados respecto al LBA absoluto de la ESP.
Exige certificar el fichero original, conserva su cadena hasta
que la referencia nueva está certificada y comprueba los datos
releídos antes de liberar la anterior. Rechaza falta de espacio
alineado y alias, incluso referencias a clusters marcados libres.
No es una operación FAT atómica: todo fallo invalida la copia.

Nuevo comando experimental de host:
cargo xtask ota-prepare-image ORIGEN DESTINO --offline-test-copy
Sólo admite un fichero regular de origen offline y un destino
inexistente. Crea una copia dispersa y verifica ambas tablas
GPT (CRC, geometría, particiones y coherencia), integridad de
la raíz v12, identidad instalada de ESP, release real, resize
inactivo y buzón/meta de kernel estrictamente inactivos.
Por ahora requiere ausencia de directorios de operaciones OTA,
incluidos puntos retenidos: no se acredita migración de un
historial con diarios presentes. Conserva los registros válidos
del fichero de decisiones; instala el ampliado únicamente
en la copia, sincroniza, relee y compara todos los bytes fuera
de la ESP con el origen. En error elimina el destino propio,
sin sobrescribir ni modificar el origen.

Se añade cobertura host de asignación alineada, alias, falta
de espacio, destinos preexistentes y comandos OTA pendientes.
El arnés test-install-v12 puede incluir el nuevo escenario
SOSO_V12_TEST_OTA_NATIVE_LAYOUT=1: prepara otra copia, exige
arranque nativo con ESP certificada y sin cambios, y verifica
rechazo de una decisión ARMADO sin escrituras. Se arranca con
kernel de prueba desde un disco de arranque separado; no
acredita el shim que contiene la imagen convertida.

Aún sin compilación ni ejecución. El GPT/BPB de esta herramienta
usa sectores lógicos de 512 B; la alineación de 4 KiB es una
precondición del registro, no una prueba de arranque de un disco
con GPT 4Kn ni de independencia ante fallos reales de energía.
No es el instalador definitivo ni una autorización de despliegue:
requiere verificar también los binarios instalados, impedir
downgrade, ampliar el alcance a diarios/puntos coherentes y
certificar la publicación EFI de una sola ranura. La escritura
OTA nativa sigue deshabilitada y no cambia la geometría por defecto.

### Avance #246 — frontera del shim y comprobación de binarios

El shim distingue la geometría ampliada antes de BOOTMARK,
bootentry/provisión, rescate o recuperación del buzón. En
geometría nativa sólo permite una decisión cerrada (o registro
vacío), suelo coherente y metadatos/buzón estrictamente inactivos,
con sus tamaños exactos. El chainload usa una ruta sin escrituras
de diagnóstico, incluso al fallar. Una petición de rescate nativo
se rechaza explícitamente. Un tamaño de registro desconocido o
un error de lectura detienen el shim nuevo sin reprovisionarlo;
la ausencia de registro sigue permitida en el arranque legacy.
Esto modifica deliberadamente la respuesta del shim a registros
truncados: se deberá verificar la compatibilidad con los medios
antiguos en la matriz de pruebas.

La admisión pura compartida boot_guard evita confundir comandos
desconocidos del buzón con idle. Se usa también en la preparación
offline de imágenes, con pruebas unitarias de estados pendientes,
suelo, tamaños y contenido inválido.

Nuevo diagnóstico de sólo lectura:
cargo xtask ota-check-boot-pins IMAGEN RELEASE SHA_SHIM SHA_LOADER SHA_KERNEL
Exige los tres SHA-256 de una fuente de confianza independiente
de la imagen inspeccionada. Valida GPT, raíz v12, release, identidad
instalada, resize inactivo, alineación y registro nativo. Extrae
una copia acotada de la ESP a un directorio temporal privado,
comprueba FAT con fsck.fat -n y resuelve las rutas de firmware
con mcopy (incluido kernel-x86_64, no cualquier ELF de la raíz).
Compara todos los bytes de bootx64.efi, bootsoso.efi y kernel,
incluido el padding que pudiera existir. No escribe la imagen
original. Requiere dos herramientas host: dosfstools y mtools.
La comprobación todavía exige no tener diarios/puntos retenidos.

Esto no constituye Secure Boot ni protección criptográfica
contra downgrade. Un shim antiguo o un cargador alternativo
puede ignorar estas comprobaciones; la confianza en los hashes
y la exclusividad offline son responsabilidad del operador.
No se ha añadido una cadena de firmas, clave UEFI ni anclaje
monótono de firmware. Faltan una prueba directa del shim nuevo
en la ESP instalada, comprobación independiente por el kernel
si el shim se omite, y política de arranque/rollback autenticada.
No se activa el escritor OTA nativo ni se instala automáticamente
ningún binario. Sin compilación ni ejecución de tests todavía.

### Avance #246 — comprobación independiente en el kernel

boot_guard está disponible también con la feature txn, sin
arrastrar el cliente de actualización completo al kernel.
La capacidad NativeOtaDecision certifica por separado los
clusters de SOSOUPD.TXT y SOSOKRN.MET de la misma ESP
instalada y relee sus tamaños exactos. El recuperador aplica
la misma admisión de sólo lectura que el shim al registro
ampliado y a los dos ficheros. No depende de la ejecución
previa del shim ni de los handles legacy de updslot.

En geometría nativa se exige además una release real canónica
y única en /etc/soso-release, incluso cuando aún no hay suelo
persistente. Si existe decisión, debe coincidir con la release
efectiva. El ID completo debe corresponder al directorio del
diario; no basta con que su nombre tenga 16 dígitos hex.
Una raíz protegida no admitida o una geometría nativa sin
montaje v12 no caen en el recuperador legacy. El diagnóstico
del rechazo por suelo incluye la release ausente/ilegible.
No cambia la semántica legacy de comparación de versiones
cuando el registro de 4 KiB es válido y la raíz no es protegida.

El escenario optativo SOSO_V12_TEST_OTA_NATIVE_LAYOUT=1
exige V12_OTA_NATIVE_PAIR_CERTIFIED antes de iniciar la shell.
Arrancando desde el disco de prueba separado, se inyecta una
decisión pendiente, una release terminal equivocada sin suelo,
un buzón de reversión y metadatos de kernel staged. Se exige
rechazo antes de init, sin modificar la ESP ni las cabeceras
de la raíz. La preparación offline aplica igualmente la
validación canónica de release.

Estos cambios verifican coherencia de los registros y release,
no la identidad criptográfica del kernel que se está ejecutando.
No sustituyen Secure Boot ni impiden que un binario anterior
que no implemente estas guardas las omita. Falta certificar
arranque directo por el shim instalado, inventario completo de
diarios retenidos, publicación EFI nativa y durabilidad 4Kn.
No se habilita el escritor OTA y no se cambia el formato
predeterminado. Sin compilación ni ejecución de pruebas.

### Avance #246 — inventario de historial OTA nativo

El selector nativo de diarios verifica identidad entre copias,
rutas sin alias ni destinos reservados, secuencia no agotada
y progreso compatible con el estado. Un diario confirmado no
puede declarar entradas pendientes o sólo respaldadas. Las
reglas legacy de parseo permanecen disponibles.

history::inspect recorre todos los directorios OTA y exige
estados terminales, IDs canónicos, reconciliación normal
para el diario activo y existencia del punto referenciado.
Un registro vacío no autoriza un historial no vacío. Los
puntos se comprueban contra el GUID de la ESP, versión anterior,
kernel declarado e inventario del diario correspondiente;
se releen y hashean los respaldos de raíz completos. No se
autoriza un rescate por conservar un punto. No se acredita
la existencia o hash real del kernel respaldado en EFI:
ese contenido sigue siendo un requisito independiente.

Los lectores nativos de sosofs exigen propietario root, sin
escritura de grupo/otros, directorios reales y ficheros
regulares sin alias de enlaces duros ni symlinks intermedios.
La lectura comprueba tamaño antes de reservar memoria.
Presupuestos: sin tope de operaciones, 65.536 entradas por operación y
32 MiB por registro; los respaldos se miden por tramos y sin tope.
Superar el presupuesto, un punto sin diario legible o un
kernel anterior no identificado impide admitir ese historial.

El kernel aplica la inspección bajo un único préstamo de
la raíz nativa, antes de init (V12_OTA_HISTORY_CERTIFIED).
La migración offline y ota-check-boot-pins comparten esta
misma comprobación: ya no requieren siempre un directorio
OTA vacío; admiten el subconjunto de historial terminal
acreditado, sin modificarlo. No se han migrado instalaciones
reales ni comprobado la memoria disponible en hardware.
Las pruebas host cubren corrupción de respaldos, puntos
ausentes, GUID ajeno, diarios pendientes y operaciones
pendientes distintas de la referenciada. El arnés QEMU
exige el marcador de certificación en el arranque positivo.
Sin compilación ni ejecución de pruebas todavía.

Pendiente: fixture de disco con historial retenido completo,
pruebas de enlaces y límites reales, kernel respaldado y
escritor EFI nativo, además de certificación 4Kn y cortes.
No se habilita el rescate activo ni se cambia el formato
predeterminado.

### Avance #246 — kernel retenido y contrato de publicación nativa

La inspección de historial devuelve el tamaño y SHA-256 del
kernel del punto referenciado por la decisión EFI. Sólo ese
punto puede reclamar el único hueco SOSOKRN.BIN; otros puntos
archivados no se consideran recuperables a nivel de kernel.
La confirmación legacy puede haber borrado SOSOKRN.MET,
por lo que no se deduce el respaldo a partir de esos metadatos.

El kernel y las herramientas offline certifican la cadena
FAT exclusiva del hueco de 64 MiB y verifican el contenido
real contra la expectativa del historial, usando lecturas de
hasta 4 KiB y hasheando exactamente el tamaño declarado.
Padding ajeno al payload no forma parte del hash. Un respaldo
ausente, inválido o ilegible impide admitir la instalación
con ese punto referenciado. Esto no verifica firma ni concede
autoridad de restauración. Se incorpora el marcador
V12_OTA_KERNEL_BACKUP_CERTIFIED.

native_publish define un contrato estrecho de publicación
terminal: sólo completar una confirmación o reversión
ya acreditada en el diario, preservando ID, versiones, punto,
suelo y secuencia. Se exige geometría nativa, alineación 4 KiB
y dominio de fallo acreditado por el futuro backend. La
interfaz de E/S sólo acepta una ranura física de 4 KiB;
relee el fichero completo antes de escribir para detectar
cambios, sincroniza y verifica todos los bytes después.
Un fallo tras comenzar una escritura deja la sesión
bloqueada hasta reconciliar en un nuevo arranque. Se añaden
pruebas host de límites, estados, hash, fallo de escritura,
flush y modificación colateral. No se han ejecutado.

El contrato todavía NO tiene backend de escritura en el
kernel ni UEFI: el dominio de fallo real, la exclusividad
del escritor y la prueba de que la pareja activa corresponde
al diario deben acreditarse antes de conectarlo. No se habilita
OTA ni rescate nativo, ni se cambian formatos por defecto.
Pendientes fixture QEMU con historial y respaldo reales,
escritor acotado y pruebas de cortes persistentes.

### Avance #246 — transporte NVMe y evidencia terminal

La feature no predeterminada v12-native-ota-writer-dev compila
un adaptador privado NativeDecisionWriter. No es un interruptor
de activación: ninguna ruta de arranque o syscall construye
el escritor. La E/S restringida comprueba PID 0, raíz instalada,
NVMe0, geometría nativa, GPT, resize, identidad y certificación
FAT de la misma asignación antes de cada acceso. Sólo acepta
un índice de ranura 0..3, escribe 4096 bytes alineados dentro
del fichero y no expone direcciones arbitrarias al usuario.

El transporte usa un único comando NVMe Write con FUA, sin
read-modify-write ni división del comando, con comprobación
de capacidad, tamaño lógico de 512/4096 B y MDTS. El contrato
superior exige además Flush y relectura completa de las cuatro
ranuras. FUA y Flush no demuestran por sí solos atomicidad
frente a pérdida de energía. El futuro constructor debe ligar
la acreditación del dominio de fallo al namespace concreto;
no se presupone que el tamaño lógico sea esa acreditación.

TerminalPublication exige ahora certify_pair antes de llegar
a Session::publish. Además de diario terminal válido, se
comprueba la release activa, el tamaño/hash del kernel activo
aportado por el futuro verificador y los bytes de todos los
ficheros modificados (o su ausencia cuando corresponda).
El lector de sosofs ota_active_read no sigue enlaces, exige
propiedad y permisos protegidos, acota las lecturas y rechaza
rutas reservadas del historial y models. Es sólo evidencia,
no autoridad de escritura. Se añaden casos de confirmación,
reversión, contenido discordante y ficheros que debían desaparecer.

Pendiente: conectar el lector y un verificador del kernel
activo real, acreditar dominio de fallo y exclusividad del
namespace, construir una sesión única durante recuperación
temprana y probar cortes de alimentación, antes de habilitar
la publicación. El contrato y adaptador están implementados
pero no compilados ni ejecutados. No se modifica la geometría
predeterminada ni se habilita OTA o rescate activos.

### Avance #246 — evidencia de atomicidad NVMe y kernel de arranque

Bajo v12-native-ota-writer-dev se conserva la evidencia
Identify Controller/Namespace del NVMe seleccionado. El
parser compartido interpreta AWUPF y NAWUPF como cantidades
de bloques lógicos codificadas desde cero, aplica la selección
por NSFEAT y comprueba los límites de atomicidad NABSPF/NABO.
Exige capacidad y alineación de las cuatro ranuras, descarta
offsets de frontera no soportados, namespaces compartidos,
metadatos y protección de información. Tests de 512 B/4Kn,
límites, falta de capacidad y cruces de frontera. Esta evidencia
declarada por el dispositivo es una condición necesaria, no
una acreditación física de su dominio de fallo. El adaptador
privado exige ambas; no se construye automáticamente.

Referencias de implementación: bootloader_api 0.11.15 BootInfo
(kernel_addr, kernel_len, physical_memory_offset) y los campos
Identify NVMe de atomicidad en el NVM Command Set. La medición
experimental toma el ELF original recibido del bootloader,
antes del allocator y DMA, con límites y mapa reservado.
Sólo conserva tamaño y SHA-256, nunca un puntero. No se
confunde con el hash de un fichero de la ESP leído después.
Si falta el rango original o no está íntegramente dentro
de una región del bootloader, no hay evidencia y se rechaza
la preparación. No sustituye Secure Boot, TPM ni la confianza
en la ABI y el bootloader que entregó esos datos.

boot_terminal_plan prepara sin escrituras un cierre terminal
usando las dos copias durables del diario, el historial
respecto de la decisión prospectiva, release y ficheros
activos mediante lectura literal bajo el lock de la raíz,
y el digest del ELF de arranque. Devuelve también el informe
del punto retenido para que el coordinador compruebe el
respaldo EFI. Tests de rechazo de diarios ausentes o en
ranuras equivocadas. El coordinador aún debe acreditar
hardware, comprobar buzón/meta y backup reales, mantener
exclusividad entre verificación y publicación y unir una
sesión única al recuperador. No hay llamada al escritor desde
el arranque; el modo normal permanece de sólo lectura.

Sin compilación ni ejecución de pruebas. Los casos reales
4Kn y cortes de alimentación, la medición ELF en QEMU y la
autenticación de la cadena de arranque siguen pendientes.
No se cambia el formato predeterminado ni se activa OTA.

### Avance #246 — coordinador de ensayo y ventana de recuperación

La feature de desarrollo v12-native-ota-writer-dev conecta
un ensayo de cierre terminal con el recuperador temprano.
Se usa sólo ante rechazo de una decisión nativa pendiente
(o por suelo), no como camino alternativo de arranque normal.
Comprueba geometría y atomicidad anunciada por NVMe, relee
buzón y metadatos certificados e inactivos, prepara el plan
con el diario durable y la pareja activa medida, y verifica
el respaldo EFI del punto referenciado. Recertifica la misma
asignación GPT/FAT y compara de nuevo decisión, buzón y meta.
El plan se descarta: un resultado positivo sólo produce
V12_OTA_TERMINAL_REHEARSED, no habilita init ni escribe EFI.
Los 4096 bytes del dominio de fallo pasados al plan de ensayo
son una hipótesis de diseño, no una acreditación del hardware.

Se introduce una ventana de recuperación de un solo uso:
la feature exige raíz instalada protegida y PID 0; el estado
pasa de no abierto a abierto y queda sellado al salir del
recuperador, tanto si acepta como si rechaza. El adaptador
privado comprueba esta ventana además del contexto y la
geometría. No basta con ejecutar después código en PID 0.
La ventana acota el ciclo de vida, pero no sustituye una
prueba de exclusividad de todos los escritores del namespace.

Nuevas pruebas host modelan la persistencia de cada prefijo
de 0 a 8 sectores de una publicación de 4 KiB, con pérdida
del estado volátil y nueva reconciliación. Debe conservarse
la decisión anterior o seleccionarse la nueva terminal,
sin alterar las ranuras vecinas. Si sigue pendiente se
revalida y completa con una nueva sesión; si ya es terminal
no se vuelve a publicar. Es un modelo, no una prueba física
ni una simulación completa de todos los fallos de NVMe.

No se habilita el escritor ni se construye su backend desde
el coordinador. Quedan la prueba de exclusividad completa,
la acreditación del dispositivo, fixture QEMU con diario
terminal y kernel medido, cortes de alimentación efectivos
y validación de la cadena de arranque. Sin compilación ni
ejecución de pruebas todavía. No cambia el formato por defecto.

### Avance #246 — exclusividad del namespace y agotamiento de secuencias

El driver NVMe adquiere una reserva exclusiva bajo el mismo
mutex que serializa las escrituras normales. Durante la reserva,
write_lba_slot y flush_slot rechazan operaciones ordinarias;
las lecturas siguen disponibles para certificar GPT, FAT, raíz
y respaldos. El transporte FUA restringido y su flush exigen
la referencia a la reserva. El ensayo temprano toma esta
reserva y la libera al salir sin haber enviado escrituras.
El backend de publicación continúa sin constructor activo.

Un error de escritura, flush o relectura/verificación posterior
propaga el estado incierto a todo el controlador seleccionado,
no sólo a Session. Liberar la reserva no borra el bloqueo:
tampoco se permite otra reserva o escritura ordinaria en ese
controlador hasta reiniciar. Se amplían las pruebas de fallo
de lectura y de intentos directos de escritura posteriores.
La exclusividad cubre las rutas ordinarias del driver NVMe,
no acredita todavía agentes externos, DMA ajena al driver,
ni otros controladores que puedan acceder al mismo medio.

La reserva de secuencias del aplicador incluye ahora la
confirmación seguida de una reversión completa, en vez de
sólo una reversión desde Probando. El plan de rescate reserva
las tres publicaciones pendientes y rechaza el agotamiento
antes de tocar la ESP. Se añade diagnóstico específico al
shim y cobertura de límites para ambos casos.

Pendientes: revisar y compilar las interfaces acumuladas,
ejecutar pruebas host y QEMU, certificar el dominio de fallo
real, preparar un fixture con cierre terminal durable y
medición ELF, y conectar el escritor sólo tras esas pruebas.
Sin compilación ni ejecución en esta tanda; CI omitido.
No se modifica el formato predeterminado ni se activa OTA.

### Avance #246 — fixture QEMU de cierre terminal con respaldo

El escenario optativo SOSO_V12_TEST_OTA_TERMINAL=1 dentro
de test-install-v12 añade la feature de ensayo del escritor
y crea una copia desechable de la imagen expandida. Rechaza
SOSO_KERNEL_ELF externo: el hash esperado proviene del ELF
que se acaba de compilar y empaquetar en el disco separado
de arranque. Instala un diario confirmado, una decisión
Probando aún sin cerrar, un fichero activo y su respaldo
en sosofs, un punto ligado al GUID GPT certificado y los
bytes del ELF en SOSOKRN.BIN. Se usa la misma versión y
el mismo ELF como kernel anterior y nuevo: no representa
una actualización de release real.

Los cuatro arranques comprueban respectivamente ensayo
correcto, digest del kernel activo incorrecto, digest del
fichero activo incorrecto y corrupción del kernel retenido.
Cada uno exige su marcador específico, bloqueo de init y
comparación por bloques SHA-256 de toda la imagen antes y
después. No se toca el candidato principal. El ensayo puede
validar las demás evidencias aunque QEMU no anuncie
atomicidad suficiente: imprime el resultado anunciado de
Identify, pero la comprobación del escritor real no se
relaja y el coordinador no lo construye.

Se refuerza además el selector de diarios nativos: dos
copias CRC-válidas deben corresponder al mismo ID/versiones
y a secuencias contiguas. Tras armar, sus inventarios y
transición deben respetar el contrato de un paso durable.
La preparación previa conserva su margen para incorporar
el inventario. Se añaden casos de copias contradictorias,
saltos de secuencia y saltos de estado.

No se han ejecutado estos escenarios ni compilado el código.
Faltan verificar el ABI de medición del ELF en el bootloader
real, ejecutar el fixture completo, probar el backend con
escrituras en una imagen desechable y acreditar hardware.
La escritura OTA continúa deshabilitada incluso en el ensayo.
No se cambia el formato por defecto.

### Avance #246 — publicación host en la imagen de pruebas

El escenario optativo SOSO_V12_TEST_OTA_TERMINAL=1 contiene
ahora las dos copias contiguas del diario (Probando y
Confirmado). Tras los ensayos de rechazo y con QEMU parado,
reconstruye la pareja válida y ejecuta el mismo contrato
TerminalPublication/Session sobre un adaptador host de
fichero regular, exclusivo de la imagen desechable del test.
No se expone comando para escribir un dispositivo real.

El adaptador certifica GPT, identidad, resize, FAT, historial,
respaldo EFI y contenido activo. La evidencia del kernel viene
del ELF de la compilación del fixture, no de una medición
nueva por el host del código ejecutado en el invitado.
Sólo autoriza una escritura de 4096 bytes en el índice
prospectivo, sincroniza el fichero y verifica la imagen de
decisiones completa. Se hashean todos los bytes del disco
fuera de esa ranura antes y después; se exige igualdad y
la misma geometría. La hipótesis de fallo de 4096 bytes
sólo pertenece al modelo de prueba host.

Se añade un intento repetido de cierre que debe fallar sin
cambiar un byte, seguido de un arranque QEMU con la decisión
ya terminal, historial y respaldo certificados. El arnés
exige shell y que la ESP permanezca idéntica. Una prueba
unitaria adicional del adaptador comprueba el rechazo de
índices ajenos y escrituras repetidas.

La lectura de release de admisión nativa y offline usa
ahora la ruta literal acotada a 4096 bytes, sin seguir
enlaces. La verificación de puntos retenidos rechaza
respaldos imprescindibles ausentes incluso en el camino
legacy; el cálculo de reserva satura en vez de desbordarse.

No se ha compilado ni ejecutado el fixture. Aún no se
conecta Session al escritor NVMe del invitado: la prueba
host no acredita atomicidad, FUA o cortes físicos. El
fixture sigue siendo una operación sintética de la misma
release, no una actualización real entre dos versiones.
Pendiente ejecutar los escenarios y revisar las interfaces
acumuladas, incorporar casos de reversión y cortes, y
acreditar una activación experimental en el invitado.
Sin cambios al formato predeterminado ni a la política de
escritura OTA nativa en instalaciones reales.

### Avance #246 — publicación interrumpida y cierre de reversión

El adaptador host del fixture incorpora inyección de fallo
con prefijos de 0, 64, 512 y 4096 bytes persistidos mediante
sync_all, pérdida de acuse de flush y fallo de relectura
posterior. Se exige el error específico, el bloqueo de la
sesión y del adaptador, un único intento de escritura y
hash idéntico de todos los bytes exteriores a la ranura.
Una lectura nueva sin el estado de sesión debe seleccionar
la decisión anterior o la terminal. Si sigue pendiente,
se reconstruye el plan y se publica desde una sesión nueva;
si ya cerró, un nuevo intento debe ser rechazado sin cambios.
El caso de 512 bytes puede contener el registro completo:
no se presupone que todo prefijo parcial implique CRC roto.

El mismo fixture incluye diario Revirtiendo -> Revertido,
restauración sintética del fichero activo desde su contenido
anterior y decisión EFI Revertir. Un contenido activo no
restaurado impide cerrar la operación. El ensayo QEMU debe
bloquear init antes de publicar, y el arranque posterior a
la publicación host (con pérdida del acuse de flush) debe
certificar historial y respaldo, iniciar shell y conservar
la ESP. Se comprueba que no se repite el cierre.
No se ejecuta todavía el aplicador de rollback real: el
estado restaurado se prepara offline en la imagen de prueba.

Se separa además la lectura del tamaño declarado de una
entrada FAT de la traducción de su primer cluster a LBA.
Un registro ampliado con cluster inválido no se considera
ausente. La detección se efectúa antes de inicializar logs
FAT, petición de arranque y provisión legacy; un tamaño
mayor que el legacy o un error de lectura del directorio
activa una barrera de escritura temprana. La identidad
SOSOMODE permanece consultable en modo de sólo lectura.
Este rechazo conservador puede requerir diagnóstico en
medios legacy con un directorio FAT ilegible.

Los casos de fallo son inyecciones deterministas en fichero
regular, no interrupciones eléctricas de un dispositivo NVMe.
Sin compilación ni ejecución de pruebas en esta tanda.
Pendientes estabilización de interfaces, pruebas en QEMU,
escritura experimental en el invitado y aplicación/reversión
nativas reales entre versiones distintas. No se habilita
el escritor físico ni se cambia el formato predeterminado.

### Avance #246 — cierre de rutas legacy y cuarentena de arranque

La barrera de disco protegido/registro OTA nativo o incierto
se aplica desde el descubrimiento también a escritores legacy
de particiones, sectores absolutos y refresco GPT, sin esperar
a root_test. Se rechaza el montaje legacy y la recuperación
de resize si la geometría ha quedado protegida. El dispositivo
raw identifica el disco de arranque por el backend realmente
seleccionado por live_disk, no por una segunda búsqueda GPT
en un orden diferente (importante con disco de arranque
separado y raíz NVMe).

Se distingue la procedencia de un montaje instalado real de
los fixtures mediante un indicador específico, no deducido
de features, presencia de ESP o root_candidate. Una raíz
instalada sin ESP no equivale a una transacción ausente.
La certificación OTA y la ventana de recuperación exigen
esta procedencia. Los fixtures sin ESP siguen teniendo
su camino de prueba separado.

Cuando se rechaza la pareja OTA, la raíz nativa queda en
cuarentena de escritura durante el resto del arranque.
El permiso común de mutación y la capacidad del dispositivo
de raíz fijado rechazan escrituras; se mantienen lecturas
diagnósticas. La cuarentena se aplica antes de iniciar
servicios y se omite la persistencia del inventario de
hardware cuando la pareja no es coherente. Siete escenarios
negativos existentes exigen ahora V12_OTA_ROOT_QUARANTINED
además de V12_ROOT_INIT_BLOCKED.

Estos cambios son un endurecimiento previo a la activación
del escritor. No constituyen una auditoría completa de todas
las rutas de acceso a dispositivos ni una acreditación de
exclusividad física. Falta compilar y ejecutar las pruebas
acumuladas, incorporar publicación dentro del invitado
desechable y completar el aplicador nativo. No se habilita
OTA real, no se cambia el formato predeterminado y no se
ejecuta CI en esta tanda.

### Avance #246 — publicación experimental desde el invitado QEMU

La opción SOSO_V12_TEST_OTA_GUEST_WRITE=1 añade al banco
test-install-v12 la feature no predeterminada
v12-test-ota-guest-write. El modo v12-native-ota-writer-dev
por sí solo permanece en ensayo sin escrituras. La
construcción del escritor desde el coordinador requiere
esta nueva feature, un único controlador NVMe0 emulado
(PCI 1b36:0010, modelo Identify QEMU NVMe Ctrl, serie
soso-ota-test-only), la raíz instalada protegida y el
marcador literal root-owned /var/lib/soso-v12-ota-guest.
El marcador liga GUID de ESP y los 64 dígitos del ID del
manifiesto, no sólo el nombre abreviado del directorio.
El arnés sólo asigna la serie especial a la imagen
expandida desechable y a los arranques de prueba señalados.
Estos selectores son mecanismos de aislamiento de pruebas,
no credenciales criptográficas; nunca incluir la feature
en builds de distribución o usarla con un medio real.

Bajo la reserva exclusiva del namespace, se verifica el
plan completo, se construye el adaptador para un solo
índice y un solo intento de 4096 bytes, y se usa el
transporte NVMe FUA, Flush y relectura completa. Para este
fixture emulado se permite el supuesto de atomicidad de
4 KiB aun si Identify no anuncia el tamaño suficiente,
siempre que el parser de geometría haya tenido éxito
y el rango quepa en el namespace. La excepción está
limitada a la feature y controlador de pruebas; no
acredita persistencia ni se usa en builds normales.
Tras publicar, se exige reiniciar: el arranque en curso
permanece en cuarentena y no ejecuta init. El siguiente
arranque debe certificar de nuevo la decisión durable.

El banco añade confirmación y reversión desde el invitado,
cada una precedida de casos de marcador incorrecto y
controlador sin etiqueta. El host certifica por separado
la ubicación de la ranura, compara SHA-256 de todos los
bytes restantes del disco, relee la decisión exacta y
comprueba el arranque posterior sin segunda publicación.
El fixture conserva la misma release y ELF a ambos lados;
la restauración del contenido se prepara offline.

Se añaden pruebas unitarias del selector con PCI ajeno,
serie incorrecta y dos IDs con el mismo prefijo de
directorio pero distinto digest completo. No se ha
compilado ni ejecutado el arnés; el identificador de
QEMU, la medición ELF y la ruta FUA real siguen pendientes
de validación. Los cortes de alimentación efectivos,
el aplicador transaccional nativo y las actualizaciones
entre releases distintas siguen pendientes. OTA de
producción y el formato predeterminado no cambian.

### Avance #246 — aplicador nativo de raíz, sustituciones existentes

native_apply introduce un contrato compartido que ejecuta
el aplicador sobre una sola operación, con decisión Armado
para aplicar o Revertir explícita para restaurar. Rechaza
una versión por debajo del suelo, un ID/directorio/punto
incoherente, otros directorios de transacción, kernel activo
o retenido discordante y rutas reservadas. El llamante
debe acreditar por separado los bytes reales de los kernels
y mantener exclusividad del Store.

Antes de modificar nada se verifican todos los preparados,
respaldos y contenidos activos, tamaños, hashes y progreso.
Un fichero no marcado puede contener ya el resultado de
una escritura interrumpida; uno marcado debe coincidir con
el resultado durable. Si cambia la release, el inventario
debe contener su fichero con las dos versiones correctas.
Se limitan registros, entradas y contenido. El primer
subconjunto admite sólo sustitución de ficheros regulares
existentes, sin alias: los diarios legacy no codifican
metadatos suficientes para recrear archivos eliminados.
No se admiten creación/borrado ni rescate arbitrario.

El adaptador reutiliza aplicar/revertir, relee cada contenido
tras su CoW y publica cada avance en la copia alterna del
diario, comprobando bytes, copia vecina y selección exacta.
Ante un fallo tras iniciar una mutación se cerca el Store.
Al finalizar se verifican de nuevo los contenidos y la
release; aplicar termina en Probando y revertir en Revertido.
No se publica EFI ni se autoriza init desde este contrato.

sosofs expone sustitución literal de contenido existente
sin recrear inode, y escritura de las dos copias canónicas
de diario con padre existente y sin seguir enlaces. El
banco terminal ejecuta el aplicador sobre la raíz CoW de
la imagen desechable con QEMU parado, certifica el kernel
retenido en la ESP, comprueba preservación de inode/permisos,
integridad y ausencia de bloques perdidos, y ESP idéntica
durante la fase de raíz. Al completar la reversión usa
el cierre terminal host ya implementado. Los tests host
en memoria usan versiones y kernels diferentes y modelan
cortes después de cada escritura durable de raíz o diario.

Sin compilación ni ejecución de pruebas. El fixture de
disco aún utiliza el mismo ELF/release; la aplicación de
raíz no está conectada al recuperador del invitado.
Pendientes exclusividad que permita escrituras de raíz
sin abrir otros escritores del namespace, publicación de
Probando con pareja nueva, acreditación de la prueba de
arranque, inventarios con metadatos de creación/borrado,
dos releases reales y cortes QEMU. El modo normal no
habilita OTA ni cambia el formato predeterminado.

### Avance #246 — aplicador de raíz dentro del invitado desechable

Bajo v12-test-ota-guest-write el coordinador puede ejecutar
el aplicador compartido sobre la raíz realmente montada.
Exige el mismo controlador emulado y marcador ligado al GUID
e ID completo de la transacción, decisión Armado o Revertir
explícita, diario seleccionado e identidad del kernel medido
y respaldo EFI verificado. Mantiene el préstamo del volumen
durante la prevalidación, sustituciones CoW y avances del diario.

Dentro de la reserva exclusiva NVMe se abre una ventana
temporal limitada a páginas completas de 4 KiB de la partición
raíz GPT certificada. Sólo la capacidad de raíz fijada, con
PID 0 y la ventana de recuperación temprana, usa ese transporte
FUA/Flush. No hay fallback a escritura ordinaria durante la
ventana. El escritor EFI rechaza escrituras y flush mientras
está abierta. Al salir se cierra la ventana y se recertifica
la decisión, buzón y metadatos EFI; si falla la comprobación
se cerca el namespace hasta reiniciar. El arranque actual
queda en cuarentena incluso después de una aplicación correcta.

Se distingue aplicación (diario Probando, decisión Armado)
y reversión (diario Revertido, decisión Revertir). El cierre
EFI de la reversión se realiza en un arranque distinto,
mediante el contrato terminal ya existente. No se publica
automáticamente Probando ni se declara una prueba de arranque
superada. El aplicador sigue limitado a sustituciones de
ficheros existentes y una operación; creación y borrado
requieren metadatos adicionales.

El banco QEMU prepara un diario armado con etapa y respaldo
reales, prueba el rechazo de un marcador incorrecto,
ejecuta aplicación desde el invitado y comprueba contenido,
inode/permisos, integridad, progreso y ausencia de cambios
fuera de la raíz. El reinicio con aplicación ya hecha no
debe repetirla. Después se solicita reversión explícita,
se comprueban los bytes restaurados y se cierra EFI en otro
arranque; todos los bytes exteriores a la ranura deben
conservarse. El fixture conserva el mismo ELF/release.

Sin compilación ni ejecución de pruebas en esta tanda.
Falta comprobar el flujo QEMU y las garantías de persistencia,
probar cortes durante el CoW del invitado, implementar
publicación y acreditación de Probando y dos releases reales.
La reserva de pruebas no acredita exclusividad de hardware
externo. OTA de producción sigue deshabilitada.

### Avance #246 — publicación y observación de Probando

Se incorpora un contrato separado de publicación Armado ->
Probando. Sólo admite diario durable completamente aplicado
y punto propio, reserva secuencias para cierre posterior,
verifica el suelo de ambas releases y comprueba la pareja
activa nueva. La inspección del historial para esta decisión
permite únicamente el diario Probando de la operación actual,
con todos los respaldos certificados. No cambia la inspección
normal, que sigue rechazando operaciones pendientes.

El coordinador del invitado desechable selecciona este
contrato sólo con la feature y los selectores de QEMU
preexistentes. Publica una única ranura mediante FUA, Flush
y relectura, y deja el arranque en cuarentena. Una nueva
observación de Probando verifica diario, release, kernel
medido, contenidos activos e historial, y vuelve a comprobar
el respaldo EFI y la decisión. No crea una capacidad de
publicación ni permite init. El marcador de observación
V12_OTA_TEST_TRIAL_PAIR_OBSERVED no acredita éxito de
userspace y no autoriza confirmación.

El banco de pruebas incluye rechazo de marcador incorrecto,
publicación de la decisión Probando, verificación de todos
los bytes fuera de la ranura, reinicio de observación sin
escrituras ni init, y reversión explícita posterior.
Los tests unitarios comprueban separación de contratos,
rechazo de release discordante, no repetición y rechazo de
un diario pendiente ajeno o punto ausente.

Pendiente un permiso de lanzamiento de prueba de un solo
uso durable y una acreditación de userspace ligada a esa
prueba; no se confunde consistencia de archivos con éxito
del arranque. El shim normal continúa rechazando Probando.
No se han compilado ni ejecutado las pruebas de esta tanda,
no se acredita atomicidad física ni se activa OTA de
producción. El fixture conserva el mismo ELF/release.

### Avance #246 — reserva durable de arranque de prueba

native_trial liga la reserva a Probando y al diario aplicado,
GUID de ESP, ID completo y secuencias y SHA-256 de los dos
registros canónicos. Consume la reserva creando
trial-attempt.rec de forma CoW, exclusivamente si no existe.
Se relee el contenido exacto antes de devolver un permiso
volátil no clonable. Un recibo anterior, incluso vacío,
corrupto o de otra operación/secuencia, impide reutilizarlo.
Un fallo tras intentar crear o releer cerca el Store.
Tras reiniciar, el recibo no permite reconstruir el permiso.

La feature de invitado desechable puede ensayar la reserva
bajo la ventana exclusiva de raíz, después de observar la
pareja activa y verificar su respaldo. Exige una petición de
prueba adicional ligada al mismo registro. Se descarta el
permiso volátil deliberadamente y se conserva la cuarentena:
no se lanza init ni se declara éxito. El arnés comprueba
petición discordante, consumo correcto, recibo durable,
ausencia de cambios fuera de raíz y reinicio sin escrituras
ni repetición. Se prueban también pérdida de acuse de creación
y fallo de relectura mediante Store en memoria.

Se añade el contrato para preparar el avance de diario a
Confirmado consumiendo el permiso volátil, comparando recibo
durable y registros actuales. Es una preparación sin E/S,
para uso futuro tras acreditar salud del proceso exacto y
recertificar la pareja. No acredita por sí mismo userspace
ni tiene todavía un llamante en el kernel. No se convierte
un recibo antiguo en confirmación. Falta integrar el permiso
con un lanzamiento de prueba restringido, identificar el
proceso que puede acreditar salud, publicar y verificar el
diario durable y cerrar EFI por separado. La reversión
automática tras un intento fallido sigue pendiente.

Los escenarios y contratos no han sido compilados ni
ejecutados; el CI queda omitido. No cambia la admisión
normal de Probando ni se activa OTA de producción.

## Objetivo y lo que no entra

**Hecho** quiere decir que la ROG arranca el kernel *normal* (sin features de
prueba) con la raíz p3 en v12 escribible. Arranca el init de la distribución
(sosh, sshd, WM, `ask`), pasa las OTA y conserva sus datos. Antes ha hecho una
copia verificada y existe un camino de vuelta probado.

**No entra, al menos al principio:** la partición de modelos (p5) sigue como
está y la migración automática no existe. (El live USB sí es v12 desde el
2026-12-28: raíz propia, escrita sólo en su partición, y se instala con
`soso-install`.)

## Dónde estamos

| Pieza | Estado en main | Falta para la ROG |
|---|---|---|
| Formato v12, códec de inodos, guardas de superbloque (FS1–FS5) | hecho | — |
| Migración de imagen suelta, copia y en sitio, con `--recover` (FS6–FS8) | hecho, **sólo para ficheros de imagen** | particiones GPT, una política de verdad |
| Clasificación de disco secundario que falla cerrado | hecho | — |
| Descriptores v12 autorizados: read, exec, mmap, pwrite, creación exclusiva (CRED6, FS19) | hecho en el volumen secundario de prueba | rename/unlink/mkdir/enlaces en general |
| Raíz v12 de prueba en solo lectura con init mínimo (`v12-test-root`) | hecho en QEMU | init de la distribución, escritura |
| SEC26–SEC28 (VFS atómico, identidad de inodo, VFS v12 con DAC) | en curso (#174, #182 son borradores) | cerrarlos |
| Validación en hardware (SEC44) | arnés escrito, **sin ninguna pasada real** | hacerla |
| soso-update, rescate, instalador y redimensionado sabiendo de v12 | no | todo |

## Fases

### V0 — Decisiones previas (tomadas el 2026-12-15)

1. **Política de propiedad: el sistema es de root y los `/home` de sus dueños.**
   v11 no guarda modos, así que la política (`sosofs::policy`) los deduce:
   - directorios 0755; enlaces simbólicos 0777;
   - ficheros que empiezan por ELF o `#!` 0755; el resto 0644;
   - secretos (`/etc/ssh_host_key`, `/etc/ssh_host_mldsa`, `/etc/wifi.conf`)
     0600 y de root;
   - `/home/<nombre>` y lo que cuelga de él pasa a ser de quien diga
     `--home nombre:uid:gid`, con el propio home en 0700.

   Un enlace duro compartido entre un home y el sistema, o entre dos homes,
   se queda de root. Uso: `migrate --dry-run|--copy|--in-place …
   --production-policy [--home nombre:uid:gid]…`. **Hecho.**
2. **Base de usuarios.** Hoy no existe: todo corre con uid 0 y todas las
   capacidades, y el rootfs no tiene `/home`. Mientras no llegue SEC36, la
   migración deja todo en root, que es compatible con las sesiones actuales.
   Los `--home` sirven para cuando haya usuarios.
3. **Camino: en sitio**, con la reinstalación (camino B) como reserva.
4. **NVMe de sacrificio: no hay ninguno.** V5 queda **bloqueada** hasta
   conseguir uno. Nada de V5 se hace sobre el disco de producción de la ROG.

**Hallazgos de V0:**
- `stage` limita a 16 384 tanto los inodos como los bloques que prepara en
  memoria. Con el rootfs de QEMU (`soso-data.img`) ya prepara 13 314 bloques
  para 4 435 inodos. El de la ROG, con toolchains y cachés, casi seguro lo
  supera, así que V4 tiene que subir el tope o preparar por tandas. Antes hay
  que medir la ROG: `find / | wc -l` y el espacio usado de p3.

### V1 — Seguridad del VFS previa a activar (roadmap SEC)

Requisitos según `container-security-roadmap.md`:

- **#154 y #157 (SMP) estables.** Con 2 CPUs el paso `tls` todavía cuelga a ratos.
- **SEC26:** búsqueda y autorización atómicas en el VFS.
- **SEC27:** identidad estable de inodo y descriptor, y writeback seguro (#174).
- **SEC28:** VFS v12 con espacios de nombres, DAC, descriptores de directorio y
  carga de ejecutables (#182 y siguientes). Sin atajos hacia el sistema antiguo.
- **SEC29:** montajes de solo lectura en todos los caminos de mutación. Lo usa
  el rescate de V4.

Se acepta cuando todos están cerrados con sus pruebas de ambos ABI, también con
2 y 4 CPUs.

**Revisión PR #222 (2026-12-16):** #154, #157, #174 y #182 figuran
fusionados. No equivale a certificar SEC26–29. En esta rama se añaden
mutaciones relativas a dirfd con validación de ambas anclas bajo el bloqueo
v12, rechazo de anclas sustituidas, dup/dup2 del mismo propietario con
cursor compartido, y denegación de lecturas/escrituras crudas de la raíz
v12. El caché no sustituye la comprobación CRC de nodos v12. Se mantienen
las comprobaciones de sólo lectura y el rechazo de namespaces no soportados.
**Avance adicional en #222:** cwd y dirfd v12 se anclan al inodo, no al
nombre: la resolución recupera la ruta tras rename y rechaza el borrado
seguido de recreación. Las operaciones relativas resuelven el ancla y
autorizan bajo el bloqueo del volumen. Se añade fchdir Linux, y fork Linux
delega explícitamente descriptores con el mismo UID/GID y namespace,
revalida DAC, conserva la identidad y comparte el cursor. La identidad
de tabla de FD es común a los hilos; se mantiene la época del espacio de
direcciones. Los fixtures cubren ambos ABI para navegación y Linux para
fork. La vista confinada de sólo lectura en RestrictedV12 limita enlaces
absolutos y .. a su raíz y rechaza mutaciones. El spawn entre namespaces
rechaza importar FD de ficheros como stdio, con regresión Compose RO.

**Avance adicional:** namespaces de una raíz v12 escribible o RO integrados
en el kernel mediante una capacidad de raíz ligada al inodo, heredada
por spawn/fork/exec. Los descriptores se revalidan al delegar y tras mover
el inodo o crear enlaces fuera del árbol autorizado. La comprobación de
referencias tiene presupuesto acotado y falla cerrado; no es un índice
persistente optimizado. Spawn relativo y cwd explícito, delegación de stdio
dentro del mismo namespace y reemisión atómica en exec implementados.
La mutación utime pasa por la misma puerta de escritura y DAC.
`cargo xtask test-v12-namespace` añade procesos reales RW/RO y verifica
aislamiento y persistencia en imágenes desechables (VirtIO/2 CPU y
NVMe/4 CPU); el fixture de namespace es nativo, no una prueba completa
de Compose ni del ABI Linux confinado.

**Avance #229:** fixture Linux confinado RW/RO en la suite de namespaces,
con apertura por dirfd tras rename, enlaces duros/simbólicos, metadatos y
rechazo de mutaciones RO. Se comprueba persistencia offline. Pendiente CI.

**Avance #232:** búsqueda de ejecutables por PATH sobre la raíz v12, con
autorización y lectura bajo un único bloqueo y sin fallback al VFS legacy.
Regresión de búsqueda confinada (ruta inexistente, ruta de host y ruta
virtual correcta) en el fixture de namespace.

**Avance #233:** las entradas PATH relativas y vacías resuelven desde
el cwd autenticado por inodo bajo el mismo bloqueo del volumen; una raíz
nueva parte de su raíz virtual. No se normaliza `..` fuera del resolvedor
confinado. Regresiones RW/RO, cwd movido, entradas vacías y búsqueda que
no puede escapar a la raíz del host. Pendiente ejecución.

**Tercer bloque #233 — cuota lógica:** el campo `disco=` del spawn
ya se admite para raíces v12 de un solo árbol. El token de raíz conserva
el límite en descendientes y descriptores delegados. Bajo el mismo
bloqueo del volumen que publica la mutación, se cuentan bytes lógicos de
inodos únicos (incluidos enlaces simbólicos y archivos sin acceso DAC);
los enlaces duros no duplican bytes. El recuento tiene presupuesto de
65 536 entradas; creación de nombres, incluso directorios, archivos
vacíos y hardlinks, respeta ese límite. Fallo de recuento o exceso niega
crecimiento; sobrescritura, reducción y eliminación siguen permitidas.
Pruebas host y guest cubren ENOSPC, alias, truncado, herencia, raíz
renombrada y reutilización. No equivale a reserva física de bloques
CoW/metadatos ni a cuotas persistentes independientes de la configuración
privilegiada.

**Cuarto bloque #233 — exclusión de raíces activas:** se comprueba por
identidad de inodo la igualdad y la relación antecesor/descendiente,
independientemente de alias, cuota y modo RO/RW. La admisión final
revalida también el nombre canónico después de cargar el ELF; mantiene
PROCS hasta publicar la tarea, en orden PROCS → VOLUME. Renombrados y
borrados de directorios consultan el mismo conjunto de raíces vivas
bajo los dos bloqueos; no pueden mover ni eliminar raíces/antecesores
activos. Se permite renombrar subdirectorios internos y admitir raíces
disjuntas. La reserva termina al desaparecer el último proceso con
espacio de direcciones. Pruebas host y guest sobre alias, ambos sentidos
de anidamiento, EBUSY, liberación y reutilización. Pendiente ejecución
SMP y rendimiento de las búsquedas inversas acotadas. El host de confianza
sigue pudiendo modificar los datos dentro de las raíces; no equivale a
cuotas persistentes ni a aislamiento frente a administradores del host.

**Quinto bloque #233 — fundamento de overlay/copy-up:** la biblioteca
v12 admite copy-up de una entrada regular, enlace literal o directorio
superficial entre raíces disjuntas RO/RW. Los datos se copian en trozos
alineados de 64 KiB, con límite de 16 MiB por transacción, sin compartir
bloques físicos. Publicación de inodo, datos, nombre y permisos en un
único commit; se preservan UID/GID, modo ordinario y mtime sin introducir
set-ID. Se comprueba DAC, confinamiento y cuota antes de publicar;
el destino existente no se sustituye. Se añade selección por componentes
de hasta ocho capas inferiores (de abajo arriba), precedencia de la
superior, ocultación por tipo no directorio, fusión de nombres con
presupuesto de 4096 entradas y copy-up de la entrada visible. Un error
DAC o de integridad no se trata como ausencia. No se siguen enlaces
intermedios ni se normalizan componentes dot; árboles con whiteouts
legacy se rechazan para evitar resucitar nombres borrados.
Pruebas host de precedencia, fusión, cuota, permisos, alias externos,
datos independientes y cortes en cada escritura/flush. Pendiente
compilación/ejecución y medición de coste.

**Sexto bloque #233 — padres y whiteouts:** copy-up planifica hasta
64 componentes y materializa padres y hoja en un solo commit CoW,
comprobando DAC y cuota agregada antes de escribir. Whiteouts v12
persistentes en el directorio reservado `.soso-v12-whiteouts` de cada
padre superior (distinto de la convención legacy); directorio y marcas
de tamaño cero con permisos internos 000, UID/GID 0. No accesible por
rutas autorizadas, expansión de enlaces ni listados de directorio;
se contabilizan sus entradas en cuota. La resolución valida las marcas,
oculta las capas inferiores y permite recreación superior sin resucitar
la inferior. `overlay_unlink` admite archivos/enlaces, aplica DAC y
sticky del padre, y publica padres faltantes, retirada superior y
whiteout en la misma transacción; no toca la capa inferior. Las pruebas
de host cubren recreación, remontaje, permisos, cuota, metadata privada
y cortes de escritura/flush antes de cada publicación.
No admite aún rmdir fusionado ni rename overlay. La nueva convención
reserva ese nombre también fuera del overlay en v12; los whiteouts
legacy siguen rechazándose. Pendiente compilación y ejecución.

**Séptimo bloque #233 — rename, rmdir y enlaces virtuales:** `overlay_rmdir`
exige vacío fusionado, elimina únicamente metadatos whiteout internos
de un directorio superior vacío y publica la ocultación en un commit.
La recreación de ese nombre queda opaca frente a los hijos inferiores.
`overlay_rename` soporta archivos y enlaces literales: verifica DAC y
sticky de ambos padres y víctimas, cuota, reemplazo y no-op de mismo
inodo; materializa ambas cadenas de padres (incluido prefijo común),
mueve el inodo superior o copia el inferior al nuevo nombre y oculta
el origen en la misma transacción. No mueve ni escribe capas inferiores.
Pruebas de hardlinks, rechazo de directorios, ENOSPC, remontaje,
recreación y cortes de cada escritura/flush. No incluye rename de
directorios; ese caso necesita tratamiento explícito de subárboles
fusionados (o EXDEV al activar el ABI).
Resolución canónica de enlaces absolutos/relativos y componentes dot
en el espacio virtual fusionado, sin cruzar la raíz. Límites de 40
enlaces, 256 pasos y 4096 bytes; no se sigue el enlace final en
unlink/rename/copy-up literal. Los listados siguen el enlace final de
directorio. Se expone la ruta virtual canónica para futuras leases;
no se debe reutilizar una ruta sin resolver dentro de una capa física.
Pruebas de enlaces cruzados, bucles, escape, DAC y ocultación legacy.
Pendiente compilación/ejecución y optimización de búsquedas inversas.

**Octavo bloque #233 — rename de directorios, admisión y leases:** el
rename de un directorio fusionado planifica antes de mutar sus hijos
inferiores visibles; conserva inodos y hardlinks superiores, copia
literalmente enlaces y materializa el subárbol en el mismo commit que
el movimiento, reemplazo de destino vacío y whiteouts de origen/destino.
El nuevo directorio queda opaco para no mezclar hijos inferiores ajenos.
Rechaza ciclos por ruta virtual canónica, destino fusionado no vacío,
DAC/sticky insuficiente y exceso de cuota. Presupuesto conservador de
512 nombres inspeccionados, 64 niveles y 16 MiB de datos inferiores por
transacción; hardlinks inferiores con nlink > 1 requieren indexación
antes de poder copiarse sin cambiar semántica y se rechazan.
Pruebas de directorio inferior puro y fusionado, identidad superior,
reemplazo opaco, enlaces, cuotas y cortes en cada escritura/flush.

Se añade `RootReservation` con roles exclusivos y lower RO compartido:
sólo dos reservas de lower RO con exactamente la misma raíz pueden
coexistir; raíces anidadas, alias duplicados dentro del mismo overlay
y cualquier solapamiento con una reserva exclusiva se rechazan.
`OverlayRoots` prepara tokens canónicos y revalida identidad y conflictos
antes de publicación. La admisión simple del kernel utiliza el rol
exclusivo, sin relajar la política previa. Pruebas de alias, raíces
anidadas, dos uppers y sustitución del nombre entre preparación y
publicación. No se activan aún reservas compartidas en procesos: es
necesario inmovilizar también el contenido de los lowers frente a
mutaciones del host (incluidos descriptores ya abiertos).

La biblioteca ofrece apertura de lease de lectura de archivo regular
sobre el ganador fusionado y snapshot de ejecutable con READ+EXECUTE,
sin volver a resolver dentro de una capa física. La lease conserva
identidad y scope físico; delegación sólo dentro del namespace y sin
ampliar derechos. Tests de dos overlays con la misma imagen, copy-up
después de abrir, nofollow, permisos y delegación. Pendiente asociar
el token de overlay a cada namespace del kernel, rutas dirfd/cwd,
leases de directorio fusionado y escrituras. No habilita overlays
reales; pendiente compilación y ejecución.

**Noveno bloque #233 — imágenes inmutables y apertura de escritura:**
guardas volátiles por identidad de inodo y antecesores, reconstruidas
desde las reservas lower RO vivas bajo bloqueo exclusivo del volumen.
El conjunto nuevo se construye antes de reemplazar el antiguo; un
fallo mantiene la protección. Presupuesto de 65 536 referencias/inodos
y 256 raíces, deduplicación de reservas iguales. Las guardas de escritura
se aplican en los puntos internos de mutación CoW, incluidos cambios
de metadatos, dirents, enlaces duros, datos y descriptores previamente
abiertos. Se rechazan con EROFS las modificaciones de inodos congelados
y movimientos de antecesores; no se bloquean escrituras disjuntas.
Tests de rutas host, alias externos, descriptores anteriores, fallo al
reconstruir guardas y liberación de la última reserva. Aún falta conectar
el registro con el ciclo de vida real de procesos y leases del kernel.

API de escritura overlay: selecciona el ganador por resolución virtual,
comprueba DAC, nofollow, exclusividad y cuota antes de modificar;
materializa los padres y crea/copia el archivo superior en un commit.
O_TRUNC sobre un archivo inferior crea directamente una copia vacía,
sin leer los datos descartados. El descriptor siempre pertenece al
upper; los lowers permanecen intactos. Tests de permisos, symlinks,
cuota, creación, copy-up y cortes de publicación para copia, truncado
y creación. Se corrige una prueba previa que abría un directorio con
la API de archivos regulares.

**Décimo bloque #233 — registro, directorios y adaptador VFS:** el
registro de namespaces overlay publica las guardas al admitir el
namespace bajo el bloqueo del volumen, impide reutilizar IDs y valida
el token de topología. Las reservas exclusivas existentes entran en la
matriz de conflictos; los uppers y sus antecesores también se fijan
contra movimiento. Retirar un namespace impide aperturas/duplicaciones
nuevas, pero conserva las guardas hasta cerrar o revocar su último
descriptor. Si reconstruir las guardas falla, se conservan las antiguas
y la reserva retirada para reintentar. No se puede borrar manualmente
el conjunto de guardas de un registro activo.
Leases de directorio fusionado con ancla de inodo/capa y pista virtual;
la enumeración nativa/POSIX revalida el contribuyente y fusiona nombres,
respeta whiteouts y devuelve puntos dot virtuales. La ruta relativa se
recupera por inodo después de mover un directorio superior; la copia
de un directorio inferior mantiene el ancla si sigue contribuyendo.
No se sigue un reemplazo en el nombre antiguo. Duplicación/delegación
mantienen la identidad del ancla, y la API de descriptor físico no
expone el listado de una sola capa.

El adaptador kernel v12 contiene routing de namespaces ya registrados
para open/creat/trunc, leases de directorio, stat/access/readlink,
exec/PATH, cwd y dirfd, y unlink/rmdir/rename. Las mutaciones no
implementadas en vista fusionada devuelven ENOSYS, no consultan
directamente el upper. Añadidos hooks de preparación, publicación y
retirada, y validación de conflicto de una raíz simple con las reservas
del registro. Tests host de dos namespaces, cierre/revocación final,
paginación, nofollow, recuperación por identidad, copy-up de directorio,
stat y permisos.
**La admisión desde spawn sigue cerrada**: falta conectar los hooks a
la publicación/exit reales de Process, cubrir mutaciones pendientes
(mkdir, symlink, link, chmod/chown, utime y truncate por ruta), auditar
todos los consumidores de scope y añadir pruebas ring3 de overlays.
No se ha compilado ni ejecutado el CI.

**Undécimo bloque #233 — mutaciones y primera activación ring3:** las
operaciones mkdir, symlink, chmod, chown restringido, utime y truncate
validan el ganador fusionado antes de publicar padres, copy-up y
mutación en una sola transacción. O_TRUNC a cero no lee datos descartados;
extensión densa limitada a 1 MiB por llamada. Link crea dos nombres del
mismo inodo superior, materializando ambos padres y el origen inferior
en un commit. Se rechazan hardlinks de origen inferior con nlink > 1
hasta disponer de indexación de aliases. Las mutaciones del kernel se
enrutan a estas APIs; chown administrativo permanece prohibido.
Pruebas host de DAC, cuota, whiteouts, alias superiores y cortes de
cada escritura/flush para mkdir, symlink, chmod, truncate y link.

Candidato de spawn ligado a generación: ELF, DSOs y cwd del nuevo
overlay se resuelven desde una misma generación comprometida. La
publicación revalida generación, topología y conflictos bajo PROCS ->
VOLUME; cualquier commit intermedio obliga a descartar el lanzamiento
y reintentar (EAGAIN). El registro se publica tras la preparación
fallible de la tarea, antes de insertarla como runnable. Las rutas de
salida normal, hilos y muerte por señal retiran el overlay cuando no
queda otro proceso vivo; las leases pendientes retienen las reservas.
La apertura de escritura reserva el FD antes de cualquier copy-up.

Nueva feature explícita `v12-test-overlay` (incluye v12-test-namespace,
no se activa con v12-root): admite el bloque de raíz + capas del ABI
spawn en imágenes desechables, ELF/PATH/DSOs, cwd, descendientes y exec.
No permite overlays de producción ni montajes múltiples. Nuevo
`cargo xtask test-v12-overlay`: dos namespaces con uppers disjuntos y
lower compartido, descriptor host previo congelado hasta última salida,
copy-up, whiteouts, hardlinks superiores, cwd tras rename, herencia
PATH, confinamiento y fsck posterior en Virtio y NVMe. Prueba añadida,
no ejecutada. Pendiente compilación, auditoría completa de rutas
alternativas y validación de ciclo de vida bajo SMP antes de habilitar
Socker de producción.

**Abierto:** estabilizar la activación experimental (compilar y ejecutar
pruebas host y ring3), completar indexación de hardlinks inferiores y
límites de rename de directorios, montajes múltiples, contabilidad
física, habilitación de producción tras auditoría y CI
y compatibilidad completa de socker/Compose
sobre v12. Las configuraciones de capas/montajes no soportadas se
rechazan con ENOSYS. Completar auditoría legacy de SEC26–29 y validar las
nuevas pruebas de namespaces Linux y SMP. No declarar V1 aceptada sin CI verde.


### V2 — v12 escribible en el kernel (todavía tras una feature)

Lo que tiene que hacer y cómo se acepta:

- **Mutaciones generales de inodo:** create, unlink, rename (incluido el
  reemplazo), mkdir y rmdir, symlink, link, truncate, chmod y chown. Todas
  autorizadas por DAC y con commit CoW atómico.
  - Avance parcial: la vista autorizada v12 admite `remove_directory`
    (sólo vacío, sin seguir el enlace final) y `rename_replace_file`
    (ficheros/enlaces, comprobación sticky de ambos padres y un único commit
    CoW). La API previa sin reemplazo se conserva. Pendientes: integración
    VFS de ambos ABI, cambio de UID autorizado y activación de la raíz.
  - `rename_directory` mueve subárboles y reemplaza directorios vacíos
    en un commit; rechaza ciclos por ascendencia resuelta (también a través
    de enlaces). `change_group` admite sólo grupos autenticados del dueño,
    elimina bits set-ID y no concede privilegios implícitos al UID 0.
  - Pruebas de host para ambos renames con cortes en cada escritura y flush,
    incluyendo escrituras parciales; se exige remontar la generación anterior
    o la nueva completa. Pendientes CI, cortes QEMU y hardware real.
    No cambia el formato por defecto.
  - Escrituras posicionadas v12: se reescriben sólo los extents afectados,
    sin el límite anterior de 1 MiB por fichero; el tamaño de cada llamada
    sigue acotado a 4 KiB y no se permiten huecos. El crecimiento por
    truncate materializa ceros, limitado a 1 MiB por transacción.
    Se corrigen la fuga de bloques al hacer append y la pérdida del
    prefijo al truncar sobre un asignador fragmentado.
    Pruebas de archivos >2 MiB, límites de extent, enlaces, remontaje,
    extensión con ceros y reutilización del espacio. Pendientes CI,
    integración VFS y pruebas de estrés/fragmentación adicionales.
  - Integración parcial en el kernel: rename y borrado nativos seleccionan
    el tipo de inodo bajo el bloqueo del volumen. En Linux se añaden
    rmdir, chmod, chown restringido, truncate y las variantes *at con
    AT_FDCWD, rutas absolutas y flags soportados. No hay transferencia
    de UID ni privilegios implícitos; el chown sólo permite conservar UID
    y elegir grupos autenticados. Las operaciones nuevas no recurren al
    VFS legacy y sólo escriben en la imagen secundaria de prueba.
    Los fixtures de ambos ABI en test-v12-boot verifican operaciones,
    denegaciones, rutas cruzadas, montaje de sólo lectura y persistencia.
    Pendientes CI, descriptores de directorio, rutas relativas y namespaces,
    permisos de montaje de producción y la activación de la raíz.
  - Descriptores de directorio v12: apertura de sólo lectura, enumeración
    nativa getdents y Linux getdents64, O_DIRECTORY, fstat y rebobinado.
    Cada página (máximo 64 entradas) revalida identidad y permisos;
    no hay conversión de inodos v12 a handles legacy. Cursor ordinal
    sobre el árbol actual, no snapshot; todavía no hay dirfd relativo,
    entradas sintéticas punto/punto-punto ni namespaces de contenedores.
  - Validación de montaje en streaming: no se retiene el conjunto de
    inodos ni el de nodos visitados, y se exige orden global estricto,
    mínimos de hijos y niveles decrecientes. Se eleva el presupuesto de
    trabajo experimental del kernel a 1.048.576 nodos/inodos, no ilimitado;
    se conserva el API acotado anterior para compatibilidad. Quedan
    pendientes la validación en CI de volúmenes grandes, los límites del
    bitmap y las pruebas de memoria/tiempo en hardware real.
  - Navegación v12: chdir devuelve la ruta canónica tras comprobar SEARCH
    en cada componente, incluidas las transiciones por enlaces y puntos.
    Se enrutan rutas relativas de ambos ABI desde un cwd v12; nunca se
    vuelve al VFS legacy al escapar del volumen. El cwd sigue siendo una
    ruta revalidada, no un inodo POSIX retenido tras rename. Linux openat
    de sólo lectura admite dirfd v12 autenticado; comprueba el inodo
    original y la ruta bajo el mismo bloqueo, y falla si cambia el ancla.
    Pendientes mutaciones relativas a dirfd, fchdir, cwd por identidad
    estable y namespaces. Pruebas host y QEMU añadidas.
  - Raíz escribible experimental inicial: feature independiente
    `v12-test-root-write`, inicialmente VirtIO, sin registrar FS legacy y con
    init de pruebas sin capacidades. La prueba QEMU usa una copia
    desechable y verifica creación, rename, rutas relativas, truncate
    con ceros, fsync, permisos, denegación de disco crudo y remontaje.
    En esa primera iteración no se habilitaba NVMe, live ni la
    distribución/raíz de producción. Pendiente resultado CI y validación
    de fallos de energía reales.
  - Avance posterior: mutaciones Linux relativas a dirfd (incluidos dos
    anclajes para renameat), apertura Linux en lectura/escritura, append
    y creación exclusiva con modo explícito, pread/pwrite y ftruncate.
    Las combinaciones no soportadas de flags siguen denegadas. chmod/chown
    nativos y transferencia de propietario separada (SYS_CHOWN_ADMIN,
    CAP_USER_ADMIN global, no por UID 0); chown Linux sigue restringido.
  - NVMe: RootDev y ModelsDev llaman al comando de flush del namespace;
    la raíz de prueba escribe también en NVMe. Prueba QEMU en copia
    desechable con 4 CPUs y remontaje. Fencing v12 tras error de E/S:
    ni rollback ni commit posterior reanudan una generación ambigua;
    sólo un remontaje fresco. Tests host de cortes en cada escritura y
    flush de las mutaciones generales, además de los renames.
  - `--fsck-v12` y verificador compartido con RestrictedV12: comprueba
    árbol, referencias, alcance desde raíz, nlink, geometría/CRC de extents,
    solapamientos y bloques sin referencia. No repara. Prueba de estrés
    y comparación de informes host/vista restringida. Reserva fallible
    de bitmaps. El trabajo completo sigue limitado y necesita medir
    memoria/tiempo en el rootfs instalado.
  - `v12-root` independiente, desactivada por defecto, abre la raíz
    autónoma sin FS legacy e intenta el init normal con credenciales
    sin capacidades; no activa live/GPT/OTA ni una release de producción.
    V3 debe validar servicios y admisión de capacidades; V4 prepara
    el camino de instalación y recuperación.
- **Durabilidad:** flush/FUA de NVMe y de virtio en el orden correcto. Para
  aceptarlo, se inyecta un corte en cada escritura y cada flush, en QEMU y
  sobre las dos ranuras de superbloque, y después del corte el volumen monta
  coherente.
- **Feature nueva `v12-root`:** implementada como candidata autónoma,
  desactivada por defecto. Aceptación de la distribución pendiente V3.
- **Montar volúmenes grandes:** se ha sustituido la tabla retenida en RAM
  por recorrido en streaming, con presupuesto 1 048 576. Pendientes
  pruebas representativas de volumen instalado y recursos del kernel.
- **Fsck y verificador v12:** implementación compartida y pruebas añadidas;
  pendiente ejecución CI y contraste sobre imágenes de QEMU.

**Avance adicional en #222:** `cargo xtask test-v12-crash` añade una
matriz QEMU sobre copias desechables: VirtIO con 2 CPUs y NVMe con 4 CPUs,
ambas ranuras del superbloque, trazado de cada escritura/flush de un
rename con reemplazo y parada del guest antes de cada operación.
Se remonta offline, exige una generación completa anterior o nueva,
conserva el enlace duro y verifica CRC, referencias y bloques.
La matriz forma parte del workflow de migración, sin sustituir sus pruebas
anteriores. Es inyección de parada en QEMU, no prueba de corte eléctrico
físico ni de escritura parcial del hardware. Los tests host cubren además
otras mutaciones y escrituras parciales. Se añade una imagen sintética de
18.021 inodos reales, que supera el límite anterior de 16.384, para probar
montaje streaming, integridad y escritura.

**Avance adicional:** matriz QEMU ampliada a 14 mutaciones (56 combinaciones
operación/controlador/ranura antes de recorrer los cortes individuales):
rename de fichero y directorio con reemplazo, creación exclusiva, unlink,
mkdir, rmdir, symlink, link, chmod, chown de grupo, pwrite, truncate en ambos
sentidos y append. Se divide en cuatro shards en CI. El comando
`cargo xtask test-v12-large` arranca el kernel sobre una raíz sintética
de más de 18.000 inodos, lee y enumera, modifica, registra duración del
arranque y comprueba integridad y persistencia offline. También se impide
el desbordamiento del contador de inodos y se endurece fsck ante entradas
de nombre/tamaño inválidas y bits reservados ausentes.

**Avance #229:** openat relativo escribible (flags explícitamente soportados),
linkat, symlinkat, readlinkat y newfstatat con anclas y scope revalidados
bajo el bloqueo v12. Se reserva el descriptor antes de crear. No se
admiten todavía todas las combinaciones POSIX de apertura/creación.

**Segundo bloque #229:** apertura y creación ordinaria con O_CREAT,
O_EXCL y O_TRUNC explícitos, escritor posicional sin permiso de lectura,
RDWR+APPEND con cursor actualizado bajo el bloqueo del volumen, fstat/seek
con derechos del descriptor y creación implícita nativa en raíz candidata.
Las operaciones que modifican el namespace reservan primero el FD y no
reemplazan symlinks colgantes. Se rechaza convertir un descriptor append
en escritor posicional al duplicarlo. Regresiones host y de ambos ABI
incorporadas; no ejecutadas.

**Avance #233:** `pwrite` Linux sobre `O_APPEND` usa la autoridad append y
publica al final sin mover el cursor compartido (el ABI nativo mantiene
su restricción). Se añade `O_CLOEXEC` de Linux por descriptor v12, y
`fcntl(F_GETFD/F_SETFD)`: fork conserva el flag, dup/dup2 a otro FD lo
limpian; exec prepara primero las delegaciones y sólo al publicar cierra
los marcados. Las regresiones prueban apertura, exec fallido, cierre
selectivo, cursor compartido y append de solo escritura y lectura/escritura.
Otros flags POSIX siguen pendientes; no se pretende compatibilidad total.

**Segundo bloque #233:** `fcntl(F_DUPFD/F_DUPFD_CLOEXEC)` admite el mínimo
de FD bajo el bloqueo de la tabla compartida; `F_GETFL` informa del modo
efectivo soportado. Se autoriza fcntl en namespaces v12 y se rechazan
offsets negativos de pread Linux. `access`, `faccessat` y `faccessat2`
(sólo flags cero) comprueban los bits DAC solicitados, incluso F_OK sin
exigir lectura final, con ancla de directorio y scope revalidados y EROFS
para escritura sobre montajes RO. `O_NOFOLLOW` rechaza enlaces finales
antes de abrir o truncar, conserva EEXIST en creación exclusiva y no
reemplaza enlaces colgantes. `getdents64` Linux sintetiza punto y
punto-punto desde identidad de inodo; en la raíz confinada ambos son
la misma raíz. El ABI nativo conserva su enumeración anterior.
Se amplían pruebas host y guest RW/RO para estos casos y se corrigen
los fixtures de ejecutables para conceder explícitamente permiso de
ejecución tras la creación. Pendientes compilación y ejecución; no se
amplía la autoridad sobre el VFS legacy ni se cambia el formato.

**Cierre V2 pendiente:** ejecutar y aprobar las suites, validar estrés de
fragmentación/ENOSPC y recursos sobre volúmenes representativos. No hay
resultados de ejecución de las nuevas suites todavía. No se declara
V1/V2 aceptada sin estas evidencias ni se activa v12 por defecto.

### V3 — La distribución entera sobre v12, en QEMU

1. `migrate` con la política de V0 convierte el rootfs que genera `cargo xtask`.
2. Se añade `cargo xtask test --v12-root`, o un modo equivalente. Corre **todos
   los shards** de la suite normal sobre la raíz migrada, con el mismo listón
   que hoy: sólo se admite `voz` como inestable conocido.
3. Hay que pasar las pruebas de escritorio (WM, soso-web), `ask` con GPU
   desactivada, compilar en el guest (cargo) y SSH con la clave de pruebas.
4. Se compara el rendimiento de disco con v11 usando el TSC, no el PIT ni tok/s.

**Avance #229:** `cargo xtask test --v12-root` prepara una copia migrada
con política de producción, usa el kernel candidato y los shards normales,
y comprueba la integridad offline de las imágenes tras el guest. Es un
arnés de validación, no evidencia de que init o todos los servicios funcionen.
Pendientes resultados, integración de las operaciones/servicios que fallen
y comparación de rendimiento.

Se acepta cuando la suite queda verde en v12 dos veces seguidas y en v11 sigue
verde.

### V4 — Instalador, redimensionado, OTA y rescate

Es la fase con más trampas, porque el disco instalado lo tocan muchos
componentes.

- **Migración de particiones.** `--in-place` y `--recover` aceptan una
  partición GPT dada por número sobre un disco desmontado, desde el live o desde
  Linux. Comprueban el GUID de tipo y los límites de la partición. Se prueba en
  QEMU con la imagen de `test-install`.
  **Avance #229:** `--partition N` selecciona una región de un fichero GPT
  offline, con CRC de las dos cabeceras/tablas, concordancia, tipo, límites,
  alineación, ausencia de solapamiento y backup de partición independiente.
  **Tercer bloque #233:** se comparte el validador GPT estricto entre
  migrador offline y kernel. La inspección instalada v12 requiere ambas
  cabeceras y arrays válidos y concordantes, capacidad del backend,
  ausencia de solapamientos/GUID duplicados en toda la tabla, tipo Linux
  y alineación de p2 y coincidencia con la geometría cacheada. El camino
  v11 de recovery no cambia; v12 continúa reservado y no montado. Pruebas
  host de CRC, geometría, entradas tardías y discrepancias.
  **Cuarto bloque #233:** `test-v12-boot` incorpora imágenes GPT
  desechables reproducibles, válidas sobre Virtio/NVMe y casos de CRC
  secundario dañado y solapamiento tardío. Sin feature se exige rechazo
  de montaje y ausencia de cambios byte a byte. Con la nueva feature
  `v12-test-gpt-root`, sólo se admite una GPT sintética con p2 única,
  sin ESP/modelos, sobre Virtio0 o NVMe0; se prueba ejecución ring 3 en
  ambos controladores y rechazo de GPT corrupta. Se bloquean escrituras
  live y recarga de geometría mientras la raíz está montada. No es
  arranque de una instalación real (ESP/OTA/modelos), no permite
  combinación con features de escritura ni activa v12 por defecto.
  Pendiente ejecución de las regresiones, montaje instalado real,
  recovery/OTA y validación física.
  Tests sintéticos verifican copia, migración, rechazo de GPT dañada,
  recuperación y bytes intactos fuera de la partición. Se rechazan dispositivos
  físicos. Recuperación endurecida contra generaciones v12 posteriores a
  la candidata. #230 incorpora el ciclo de migración, verificación, fsck y
  recuperación en `test-install` sobre una copia de la imagen instalada;
  pendiente ejecución y acceso a disco real.
- **Release frontera N.** Es la primera release cuyo kernel, `soso-update`,
  boot-shim y rescate *leen* v12 y siguen arrancando v11. Debe estar instalada y
  acreditada en la ROG **antes** de migrar. Después de migrar, la vuelta atrás
  de la OTA no puede bajar de N: un kernel anterior rechaza la raíz, que es el
  comportamiento correcto, y la máquina se quedaría sin arrancar. Por tanto:
  - `soso-update` guarda un **suelo de versión** en el registro de arranque y
    se niega a instalar nada por debajo.
  - El rescate del boot-shim no se queda en una ranura anterior a N.
  - `ABI_VERSION` **no sube** por esto, porque se compara por igualdad exacta.
    El suelo es un dato aparte.
  **Avance #230:** comparación estricta de versiones de release y pruebas de
  rechazo de versiones ambiguas o inferiores en `soso-update-core::semver`.
  Se añade formato 3 de BootRecord, conservación del suelo en las transiciones
  OTA y de rescate, comprobaciones del kernel y shim, y metadatos de versión
  del backup del kernel. Las publicaciones del kernel validan secuencia y
  suelo, se serializan y exigen flush. La opción experimental
  `--partition 2 --require-floor N --in-place TARGET BACKUP POLICY --offline`
  verifica la ESP bajo bloqueo exclusivo antes de escribir la raíz; rechaza
  registros ausentes, pendientes, dañados o con suelo insuficiente.
  Para imágenes regulares desechables, la operación explícita
  `--partition 2 --publish-floor IMAGE RUNNING N --frontier-certified --offline`
  verifica la release de la raíz v11 y el registro estable, publica una sola
  ranura sin cambiar la transacción, sincroniza y verifica por relectura.
  La declaración `--frontier-certified` es una precondición del operador,
  no una certificación generada por el programa. No inicializa registros vacíos
  ni escribe dispositivos físicos. Debe conservarse la copia offline previa
  a la publicación: recuperar sólo la raíz no reduce el suelo de la ESP.
  Pendientes la acreditación real de la release frontera, publicación desde
  el sistema instalado, arranque instalado en v12 y ejecución de las pruebas. No habilitar migración
  de producción por ello.

  **Detección GPT #232:** los marcadores v12, migración y desconocidos
  reservan el dispositivo antes de montar. Se inspecciona el root v12
  completo de forma no destructiva, y no se ejecuta el resize legacy
  sobre formatos protegidos. No se monta aún v12 GPT en producción.
- **`test-update` sobre v12.** Corre todas las fases, también la de vuelta
  atrás, y una fase nueva: «OTA a una release anterior a N rechazada».
  **Avance #233:** `cargo xtask test-update suelo` añade una fase en la
  imagen GPT v11 desechable con un registro estable de suelo sintético.
  Prueba rechazo de una versión numérica inferior y una versión ambigua,
  incluso con `--forzar`; compara el marcador administrado y SOSOTXN
  antes/después. El cliente rechaza antes de descargar o crear el punto
  de recuperación y mantiene la comprobación al armar. Aún no es una
  prueba OTA con raíz v12 ni acredita la release frontera; pendiente CI.
- **Instalador y redimensionado.** `soso-install` crea v12 directamente (camino
  B, 2026-12-28; suite `cargo xtask test-installer`).
  Queda auditar `gptdisk` y el redimensionado con una p3 en v12, y que
  `test-install` cubra los dos formatos.
- **Copia de seguridad.** soso no monta USB de datos, así que la copia de p3 se
  hace **por SSH al host** (`dd` de la partición desmontada desde el live, o
  desde Linux) con SHA-256 a los dos lados. Hay que documentar cuánto ocupa, que
  pueden ser hasta 64 GiB.

- **Raíz alineada (2026-12-17).** Una raíz v12 tiene que empezar en un
  límite de 4 KiB: el kernel la rechaza si no, porque un bloque a caballo
  entre dos sectores físicos puede quedar a medias tras un corte de luz.
  El live (y por tanto el instalador, que copia su disposición) ponía la ESP
  en el sector 34 y todo lo demás quedaba 2 sectores desalineado.
  - Instalaciones nuevas: el live alinea todas las particiones a 1 MiB.
  - Instalaciones viejas, como la ROG: `--partition 2 --in-place` detecta la
    raíz desalineada y la mueve al siguiente límite de bloque mientras migra
    (`crates/sosofs/examples/migrate/realign.rs`). Aquí no vale el protocolo
    de escribir sólo bloques libres, porque se desplazan todos: antes de
    tocar el disco guarda la GPT original y la posición en
    `BACKUP.realign`, junto a la copia; bloquea las cabeceras v11, escribe el
    v12 entero desde la copia en la región alineada, lo verifica y al final
    mueve la entrada en las dos GPT. Desde la primera escritura, la copia es
    la única fuente: `--recover` con la misma copia devuelve los datos y la
    GPT byte a byte y borra el `.realign`. La región alineada tiene un bloque
    menos; el v12 declara ese tamaño, y la migración se niega si ese bloque
    final está en uso en el v11 (en la imagen de `test-install`, el último
    bloque usado es el 212 118 de 1 572 864).

### V5 — Pruebas en hardware desechable (SEC44)

Siempre en una máquina o NVMe de sacrificio, nunca en el disco de producción
de la ROG.

1. Arranque en solo lectura, lo que ya se puede hacer hoy:
   `cargo xtask prepare-v12-hardware` y las tres marcas del serie en orden.
2. Ejecutar `scripts/sosofs-hardware-validation.py` (prepare, reinicio y
   verify) en NVMe y, si hay, en SATA y USB. Se guardan `prepared.json` y
   `verified.json`.
3. Arranque escribible con `v12-root` y la distribución entera sobre una copia
   del p3 *real* de la ROG, migrada fuera de ella.
4. Opcional, con supervisión: cortes de corriente sobre el disco de sacrificio.

Se acepta con evidencias atadas a la revisión del código y revisadas por un
operador. Una pasada de QEMU no cuenta como pasada física.

### V6 — Día de migración de la ROG

Lista de comprobación. Se para en el primer fallo, y un fallo nunca autoriza a
formatear.

1. La release ≥ N está instalada, acreditada y lleva unos días de uso normal.
2. Se arranca desde un live USB de la misma revisión. La partición p3 queda
   desmontada.
3. Copia de p3 al host por SSH, con los hashes comprobados.
4. `--in-place` sobre p3 con la política de producción y `--verify` contra la
   copia. Si la raíz está desalineada (lo normal en una instalación anterior
   al 2026-12-17), la migración la realinea y deja `COPIA.realign` junto a la
   copia: los dos ficheros se guardan juntos durante todo el periodo de gracia.
5. Primer arranque con `v12-root`. Se mira el serie, `ps`, sshd, WM y `ask`, y
   se hace una OTA de prueba.
6. **Periodo de gracia.** Se guarda la copia durante N días. Mientras no haya
   habido un montaje escribible, la vuelta atrás es `--recover`. Después, la
   única vuelta atrás es restaurar la copia y perder los cambios. Esto hay que
   tenerlo claro antes del paso 5.
7. Cuando todo cuadra, `v12-root` pasa a estar activa por defecto, sólo en
   releases ≥ N+1 y sólo si V5 está cerrada.

## Orden y dependencias

```
V0 ─┬─────────────────────────────┐
    │                             │
V1 ─┴─> V2 ─> V3 ─┬─> V4 ─> V5 ─> V6
                  └─────────────> (V5.1 puede ir ya en paralelo)
```

V5.1, el arranque en solo lectura en un disco de sacrificio, no depende de nada
y se puede hacer ya para descubrir pronto problemas propios del NVMe de la ROG.

## Riesgos principales

- **Vuelta atrás que no arranca.** Una OTA o el rescate podrían elegir un kernel
  que no lee v12. Lo cubren el suelo de versión de V4 y una fase específica de
  `test-update`.
- **Política de propiedad equivocada.** Binarios sin permiso de ejecución o
  `/home` ajeno dejarían una máquina que arranca pero no se puede usar. Lo cubre
  V3 al correr la suite entera.
- **Durabilidad del NVMe real distinta de la de QEMU.** Lo cubre V5. El arnés no
  certifica protección ante cortes de corriente.
- **Interferencia con otras sesiones y ramas.** Trabajan a la vez en cred6, SEC
  y socker. Los PR de este plan deben llevar los checks del workflow de
  migración y no desactivar ninguna prueba.

### Reanudación A2 — inventario y preparación de aceptación (2026-12-20)

Sobre el HEAD previo `8de91e51859ca595f21ece9a755e2be6b74fe79d` se han
corregido dos discrepancias que impedían confiar en el preflight nativo:

- El inventario transaccional incluye `etc/soso-release` aunque el fichero
  esté excluido del pack descargable. Se añade `es_inventario_nativo` y una
  regresión que distingue identidad de release y configuración local.
- Si una release omite `bin/soso-update`, el objetivo conserva la imagen
  activa del actualizador; si el manifiesto sí lo incluye, prevalece la imagen
  nueva. Se añade una regresión para ambos casos.
- El fixture QEMU exige versiones A/B y hashes de kernel distintos, y deja
  evidencia explícita del preflight satisfactorio antes de staging.

El workflow de esta rama está configurado para compilar primero
`soso-update` (normal y con `v12-test-ota-guest-write`), ejecutar las
regresiones de inventario y conservación del updater y, sólo si el job host
termina bien, ejecutar la matriz QEMU que incluye
`cargo xtask test-install-v12-a2`.

**Estado de aceptación:** no se ha ejecutado ni aceptado todavía ninguna
prueba host ni QEMU sobre estos cambios. Los workflows generales del PR
están en cola; no hay una ejecución de `SosoFS migration` asociada al HEAD
actual. No atribuir éxito a los ensayos descritos por el fixture: son
aserciones pendientes de ejecución.

**Siguiente paso reproducible:** en GitHub Actions, abrir `SosoFS migration`,
usar `Run workflow` con la rama `sosofs-v12-a2-native-ota` y comprobar
primero `migration-host`. Si pasa, dejar completar
`migration-qemu / test-install-v12-a2` y las regresiones de la matriz.
Corregir cualquier fallo en commits incrementales y repetir sobre el nuevo
SHA. No habilitar OTA de producción, no fusionar y no desplegar en la ROG.

### A2 — reanudación adicional y correcciones de compilación (2026-12-20)

Desde el registro anterior se han añadido estas correcciones en el PR #248:

- El test de `native_apply` forma la ruta de historial con
  `record.id.dir()`; no intenta formatear `TxnId` como `Display`.
- El test de `native_trial` conserva el `BootRecord` al construir el
  `BoundBootRecord`, evitando usar un valor ya movido.
- La verificación QEMU del par de kernels compara tamaño y SHA-256 exactos
  de las imágenes A y B, y comprueba que ID y versiones del registro
  `SOSONXT.MET` coinciden con la decisión EFI. También rechaza fixtures con
  imágenes vacías o idénticas.
- El workflow incorpora regresiones explícitas de identidad, conservación del
  actualizador y recibo de trial, y la matriz QEMU mantiene la secuencia
  confirmación B y rollback conjunto a A.

**HEAD de desarrollo:** `b04fc19b2d87f6c6ea36f8f3a56d0270772c7c45`.

**Validación:** el registro host antiguo de SHA `0cef4158763430c802b9da1fdd16c69ba9822e0f`
mostró E0277 en el formato de `TxnId` y E0382 en el test de trial; ambos
sitios se han corregido en el HEAD de desarrollo. No se ha ejecutado todavía
`migration-host` ni `test-install-v12-a2` sobre el SHA actual. Los checks
generales del PR están pendientes/en cola y no sustituyen esa aceptación.
Los intentos de push automatizado de la rama aparecen sin jobs; hace falta
iniciar `workflow_dispatch` desde GitHub Actions para ejecutar la aceptación
específica. No se ha realizado ninguna OTA de producción, despliegue en ROG
ni fusión.

### A2 — integración del kernel y cierre de regresiones previas (2026-12-20)

El registro anterior queda supersedido por los siguientes cambios acumulados
en el mismo PR:

- `a57e169`: `soso-update` desactiva el proveedor TLS predeterminado
  `crypto-ring` y selecciona `crypto-rust` + `pq`, compatible con el
  target sin runtime C. La aceptación host avanzó más allá de esa compilación.
- `902892f`: los checks del kernel se ejecutan desde su workspace y usan
  `kernel/x86_64-soso.json`. La guarda QEMU protege todos los bytes fuera de
  ESP y rootfs, también huecos sin particionar.
- `ef1a7aa`: la identidad A2 del rootfs exige que `kernel=` en
  `etc/soso-release` coincida con el hash del kernel medido. Se añaden
  regresiones para hash discordante y campo ausente.
- `537cb6b`: se corrigen imports, visibilidad del selector QEMU, lecturas de
  `RootStore`, errores de publicación y propiedad del mailbox en el kernel.
- `59efa43`: `SYS_TXN_ARM_A2` pasa a 140; 93 queda reservado a
  `SYS_FLOCK`. Se añade una aserción de compilación contra esa colisión.
- `083b307`: los fixtures de publicación con metadatos incluyen ahora el
  hash del kernel en la identidad de release.

**Evidencia de CI anterior, no válida como aceptación final:**

- En `ef1a7aa`, la suite de `soso-update-core` ejecutó 99 tests:
  98 pasaron y falló `metadata_terminal_and_trial_require_complete_file_images`
  porque sus fixtures todavía usaban una identidad sin campo `kernel=`.
  Los tests de identidad A2 y recibo de trial sí pasaron. El fixture fallido se
  ha corregido en `083b307`.
- En `902892f`, el host llegó a compilar el actualizador y ejecutar las
  regresiones previas, pero falló al invocar `cargo check -p kernel` desde el
  workspace raíz. El kernel estaba excluido de ese workspace.
- La compilación de kernel en `902892f` había detectado errores de
  integración; sus causas se corrigieron en `537cb6b`. La colisión de syscall
  se corrigió después, en `59efa43`.

**HEAD de desarrollo antes de esta actualización:** `083b307ca82c5fd6ba4d1c9de5c94aaa874aa874`.

**Aceptación pendiente:** no se ha completado aún `migration-host` sobre el
código corregido, ni se ha ejecutado `test-install-v12-a2` en QEMU sobre el
HEAD final. Los commits de desarrollo anteriores llevan `[skip ci]`; esta
actualización del roadmap activa una nueva ejecución sobre el estado completo.
La ejecución debe superar, en orden:

1. Compilación del actualizador con `crypto-rust` y ambas variantes de guest.
2. Tests completos de `soso-update-core`, incluida la identidad kernel/rootfs.
3. Checks del kernel desde su workspace para `v12-test-ota-guest-write` y
   `v12-test-ota-fail-health`.
4. `cargo check -p xtask`, build no-std de SosoFS y validación del script
   hardware.
5. Matriz QEMU, especialmente `test-install-v12-a2`: confirmación B,
   rollback conjunto a A, recuperación tras cortes, conservación del updater
   y no modificación de bytes fuera de ESP/rootfs.

El workflow se activa ahora por push de esta rama y por los cambios del PR;
`workflow_dispatch` sigue disponible como alternativa. Corregir el primer
fallo vigente y repetir sobre el nuevo SHA hasta que host y QEMU terminen con
éxito. No habilitar OTA de producción, no desplegar en la ROG y no fusionar.

### A2 — aceptación QEMU: correcciones tras CI #50690258764 (2026-12-21)

Se inspeccionaron los logs serie y artefactos de las ejecuciones anteriores:

- A1 arrancaba desde el USB live y se detenía al intentar reponer `SOSONXT.BIN`
  en la propia ESP del instalador. `updslot::init` no distinguía el medio live
  del disco instalado y ejecutaba una reparación FAT de 64 MiB sobre USB MSC.
  El medio live pasa ahora a modo sólo lectura para los huecos OTA; la
  provisión se reserva al arranque instalado en NVMe.
- A2 rechazaba `terminal rehearsal ELF`: el kernel de desarrollo incluía
  información DWARF y excedía el slot ESP de 64 MiB. El fixture de ensayo
  elimina sólo secciones de depuración con `objcopy --strip-debug` y verifica
  que entry point y todos los segmentos `PT_LOAD` permanecen idénticos antes
  de usarlo para las pruebas de identidad/backup. No se reduce el tamaño del
  slot ni se relajan las comprobaciones.
- La prueba de intercambio de asignaciones FAT de shim grande permanece
  habilitada y verifica lectura posterior de ambos ficheros y `fsck.fat -n`.

**SMP/TLS:** los fallos de #50690258760 no pertenecen a la aceptación A2:
el job scheduler-only falló en la prueba de reemplazo de ejecutable por
faults de mmap de `/bin/init`; TLS-only expiró esperando el banner SSH tras
fallos de acceso a memoria. Los modos combinados pasaron. Se conservarán como
fallos independientes y se volverán a ejecutar con la siguiente matriz; no
se ocultarán ni se relajarán.

**HEAD de desarrollo:** `294da05d16d0bf29eeb442f6195bbfdf2c6bee4b`.
**Pendiente:** ejecutar de nuevo host, shim/FAT, A1, A2, cortes de energía y
resto de checks obligatorios en este SHA; corregir el primer fallo vigente.
No activar OTA de producción, no desplegar en ROG y no fusionar.

### A2 — corrección de slots de instalación y resultado CI #506999 (2026-12-21)

El CI #506999 completó la puerta host y 9/12 casos QEMU, pero fallaron
`test-install`, `test-install-v12-a1` y `test-install-v12-a2`. Los tres
artefactos muestran el mismo fallo exacto en las dos comprobaciones de ESP:
faltaban `SOSONXT.BIN` (slot contiguo de 64 MiB) y `SOSONXT.MET` (16 KiB).
El instalador clonaba la ESP live y ésta sólo precreaba `SOSOKRN`; el kernel
instalado podía reponer los huecos al arrancar, pero eso llega demasiado tarde:
la garantía de instalación recuperable exige que estén presentes antes del
primer arranque. Como el arnés aborta las fases v12 cuando falla la
comprobación de ESP, esa ejecución no llegó a validar el ciclo A2 completo.

Corrección aplicada en `xtask/src/package_live.rs`:
- La ESP live ahora precrea `SOSONXT.BIN` de 64 MiB y `SOSONXT.MET` con
  `kernel_pair::IMAGE_SIZE`, además de los slots retenidos `SOSOKRN.*`.
- El tamaño del metadata slot usa el contrato de `soso-update-core`; una
  prueba de xtask comprueba que coincide con el ABI y con el inventario U6.
- La capacidad ESP sigue reservando tres slots de kernel (kernel live,
  retenido y candidato) más 64 MiB de holgura; no se reduce ningún slot.

También se eliminó una llamada espuria a `SYS_TXN_CONFIRM` en los arranques
ordinarios de PID 1. Sólo el camino de lanzamiento explícito de candidato
puede acreditar un trial A2; en un arranque normal, con el escritor OTA
deshabilitado, la llamada devolvía `EROFS` y producía el mensaje falso
«no pude confirmar la pareja». La confirmación del buzón legado permanece.

> **Corrección (2026-12-22).** La llamada no era espuria en v11: sin ella la
> pareja se queda «probando» y el arranque siguiente deshace la actualización.
> `init` vuelve a pedirla **antes** de tocar el buzón, y calla sólo ante el
> `EROFS` de una raíz v12.

El filtro del workflow ahora incluye `xtask/src/package_live.rs`,
`kernel/src/drivers/updslot.rs` y `user/init/**`, para que cambios en estos
puntos ejecuten la aceptación SosoFS.

**SMP/TLS pendiente separado:** en #506999 falló sólo la combinación de cuatro
CPU con scheduler+TLS; las otras cinco combinaciones pasaron. El artefacto
muestra que, tras varias ejecuciones SSH, el guest deja de aceptar conexiones.
Las muestras de CPU sitúan un core en `page_fault_handler`, otro esperando
el mutex del rootfs y dos en `schedule_inner` esperando `PROCS`. Es evidencia
de posible bloqueo entre gestión de fallos de página, VFS y scheduler, no una
causa todavía demostrada. No se relajará ni se omitirá ese caso.

**HEAD tras estas correcciones:** `8cb3d3f48e6c4a1cce6f39671a6a0b989a5dff5f`.
**Siguiente paso:** ejecutar CI completo sobre el nuevo HEAD; comprobar que
los tres casos de instalación pasan y que A2 llega al ensayo de confirmación
PID 1 y rollback kernel+rootfs; después aislar y corregir el bloqueo SMP/TLS
de cuatro CPU. No activar OTA de producción, no desplegar en ROG y no fusionar.


### A2 — diagnóstico y corrección del fixture terminal tras CI #50710063376 (2026-12-21)

**HEAD de entrada:** `27eeb84f19078381b65b665853df416b0bbb9f59`.

La matriz push y la matriz del PR coinciden: `migration-host`, instalación normal,
A1 y los demás casos QEMU pasan; el único job fallido es
`test-install-v12-a2`. SMP/TLS también pasó en los checks del PR. Los logs
serie y el artefacto `sosofs-test-install-v12-a2-none-logs` confirman que
los rechazos de layout nativo, mailbox, metadatos y decisiones OTA ya se
ejecutan. El fallo ocurre al preparar el fixture terminal de
`comprobar_arranque_v12`, antes de crear los logs de sus ensayos posteriores.

La causa estaba en `write_journal(create=true)`: el fixture intentaba crear
`/var/lib/soso-update` sin garantizar que existieran los directorios padres.
En una raíz mínima, `AuthorizedV12::create` no crea recursivamente los
ancestros y devolvía `Filesystem(NotFound)`.

**Corrección en `xtask/src/test_install.rs`:** crear y validar en orden
`/var`, `/var/lib`, `/var/lib/soso-update` y el directorio de transacción.
Se mantiene el rechazo de componentes existentes que no sean directorios y
se añade contexto al error de creación. No se modifican los criterios de
aceptación ni las comprobaciones OTA.

**Commit de corrección:** `6d537ba521f979821e4762933ce3d0903e212017`
(`fix(test): create A2 terminal fixture parent directories [skip ci]`).

**Validación pendiente:** repetir la puerta host y la matriz QEMU completa
sobre el SHA final. En particular, comprobar que el fixture terminal avanza,
que se ejecutan las dos releases A/B y que la confirmación y el fallo de salud
restauran conjuntamente kernel y rootfs. Mantener sin cambios los ensayos de
cortes, la conservación del kernel anterior y las guardas de bytes ajenos a
ESP/rootfs. No habilitar OTA de producción, no desplegar en la ROG y no
fusionar.


### A2 — identidad del ELF de arranque tras CI #50730517052 (2026-12-21)

Las matrices PR #50730517052 y push #50730513655 sobre
`5fd2bf7ce72c9d7ffed625c7e907d0b769e4727d` superaron host e instalación
normal, y A2 dejó atrás Filesystem(NotFound). Ambas fallaron esperando
`V12_OTA_TERMINAL_REHEARSED: no write authorized`.
El fixture calculaba la identidad sobre un ELF sin DWARF mientras
DiskImageBuilder empaquetaba el ELF original. La identidad debe corresponder
a los bytes completos del artefacto arrancado, no a equivalencia PT_LOAD.

- `8df2826`: el ensayo lee directamente el ELF de la ESP de arranque
  independiente, verifica el límite del slot y usa esos mismos bytes para
  diario y copia retenida.
- `fc0997b`: las builds de ensayo A2 con escritor experimental compactan
  el ELF antes de empaquetar BIOS/UEFI, incluida la generación B, y publican
  tamaño y hash en el log. El resto de builds conserva el camino habitual.
  No se modifica la validación del kernel ni el límite del slot.

Hipótesis de causa pendiente de confirmar mediante QEMU. Ejecutar nuevamente
host y ambas matrices sobre el SHA final. Deben pasar el ensayo terminal,
sus rechazos negativos, los ciclos reales A/B de confirmación y rollback,
y las guardas de integridad. No fusionar, habilitar OTA de producción ni
desplegar en ROG.


### A2 — optimización de la aceptación QEMU tras cancelación por límite de tiempo (2026-12-21)

La ejecución #50738130707 del SHA `9ae3e7d80716c99a0b1eeb204b466107402280d7`
no falló una aserción A2: GitHub canceló el job `test-install-v12-a2` al
alcanzar sus 240 minutos. El artefacto `sosofs-test-install-v12-a2-none-logs`
muestra que llegó a los fixtures terminales de confirmación, rechazó los
casos de kernel/root/backup incorrectos y arrancó el fixture ya cerrado. No
aparecen todavía los logs del fixture de reversión pendiente ni de los ciclos
A/B reales; por tanto la confirmación y el rollback extremo a extremo siguen
sin verificar.

**Causa de rendimiento identificada en el arnés:** cada comprobación de
inmutabilidad recorría secuencialmente los aproximadamente 23,3 GB de la
imagen, aunque la mayor parte son agujeros sparse. `disk_hash`,
`hash_outside_slot`, `hash_outside_range` y la guarda de particiones
repetían esos recorridos en los cuatro rechazos y en los seis cortes
persistidos de publicación terminal. `prepare_copy` también leía y
comparaba secuencialmente las regiones grandes.

**Corrección del arnés (sin reducir escenarios ni aserciones):**
- `ota_image::sparse_extents` usa `SEEK_DATA/SEEK_HOLE` en Linux; si el
  filesystem no lo soporta, mantiene el recorrido completo como fallback.
- `update_sparse_range` calcula una huella lógica de ventanas de 1 MiB que
  contienen bytes no nulos, incluyendo todos los bytes y ceros de cada ventana.
  Los agujeros y ventanas enteramente cero se omiten; una escritura no nula en
  un agujero incorpora la ventana y cambia la huella. La huella es independiente
  de la fragmentación de extents y de la asignación física de bloques cero.
- `prepare_copy` copia los extents de datos y verifica las regiones ajenas a
  ESP con la misma huella lógica. No se cambia qué regiones se comparan.
- Los ensayos conservan los cuatro fixtures de decisión, seis cortes de
  publicación, el escenario de reversión pendiente, los rechazos negativos,
  los dos ciclos de release A/B y las comprobaciones de bytes fuera de las
  regiones autorizadas.
- Se añadieron mensajes de progreso para identificar el último subescenario
  alcanzado si el job vuelve a detenerse.

Commits de desarrollo: `2b1178a` (huellas sparse y prueba de cambios en
agujeros), `98fedac` (fallback de copia), `df877af` (inmutabilidad del
fixture terminal), `fbdb63a` (guarda fuera de ESP/root), `fd6b874` y
`8a1a9d4` (marcadores de progreso), `7cec90d` (regresión de copia sparse),
`8f6b260` (equivalencia de asignación cero) y `d435119` (lecturas
posicionales cortas). Los commits de desarrollo llevan `[skip ci]`; el
siguiente SHA de esta rama activa la matriz completa.

**Validación pendiente:** ejecutar CI host y matriz QEMU completa. En A2 deben
aparecer y pasar `terminal-reversal-pending`, `terminal-reverted`,
`kernel-pair`, el ciclo real A→B confirmado y el ciclo real A→B con fallo
de salud y restauración conjunta A. Mantener los límites de A2/QEMU; el ajuste específico de SMP/TLS descrito
más abajo no modifica los timeouts de migración ni reduce escenarios. No fusionar, habilitar OTA de producción ni
desplegar en ROG.


**Pruebas adicionales y reejecución:** `7cec90d` añade una regresión para la
copia sparse y la igualdad lógica de bytes; `8a1a9d4` añade marcadores de
progreso a los ciclos reales A/B. Este commit cierra la tanda de desarrollo y
activa la matriz completa en un único SHA.


### A2 — marcador de cuarentena esperado incorrecto en el arnés QEMU (2026-12-21)

La ejecución #50779860699 sobre `4309a2fa223bf6fdf3b4e1ddbd19ee99d212f5b6`
ya no agotó el timeout global. Pasó los cuatro fixtures de decisión terminal,
los seis cortes de publicación (prefijo, flush y readback), el cierre terminal
y los ensayos de aplicación/reversión del rootfs de prueba. Falló después en
el caso de selector incorrecto de confirmación, esperando durante 240 s el
texto `V12_OTA_ROOT_INIT_BLOCKED`.

El artefacto `sosofs-test-install-v12-a2-none-logs` incluye
`boot-v12-ota-guest-confirm-wrong-marker.log`. En ese arranque aparecen
`V12_OTA_ROOT_QUARANTINED` y
`V12_ROOT_INIT_BLOCKED: incoherent kernel/rootfs update`. El kernel emite
el segundo marcador sin el prefijo `OTA_`; el arnés tenía una errata aislada
en la espera de `xtask/src/test_install.rs` (caso de selector incorrecto).
Los otros usos del marcador en el mismo arnés ya esperaban el texto correcto.
No es un fallo de la cuarentena ni una autorización indebida de init: el log
muestra el bloqueo de init, pero el test no reconocía su nombre real.

- `ddb952b`: corregir la espera para usar exactamente
  `V12_ROOT_INIT_BLOCKED`, manteniendo el timeout, la comprobación de disco
  inmutable y las verificaciones de rechazo del selector.
- Se relanza A1 por separado para repetir el fallo externo de repositorio
  Microsoft (HTTP 403) observado en el intento anterior. El resultado de
  ese reintento sobre el SHA anterior no sustituye la matriz del SHA final.

**Siguiente validación obligatoria:** matriz completa sobre el nuevo SHA,
incluidos A1 y A2. A2 debe continuar desde el caso del selector incorrecto,
completar confirmación y reversión del rootfs/kernel A/B en ciclos de release
independientes y verificar el arranque final con B confirmado y A restaurado.
No reducir escenarios ni timeouts. No fusionar, habilitar OTA de producción
ni desplegar en ROG.


### A2 — primera publicación vinculada tras historial A1 (2026-12-21)

La matriz del SHA `c38f9e80f0153a189d06d95f0bdce2eed034da7c` pasó
`migration-host`, A1 y los otros diez escenarios QEMU. A2 llegó al fixture
de pareja de kernels y falló al preparar la primera publicación vinculada:
`Registro(CampoInvalido("downgrade A2"))`.

La causa era el selector `BoundBootRecord::pick`: interpretaba cualquier par
de decisiones legacy consecutivas como una vuelta atrás de formato. El disco
A1 conserva legítimamente varias ranuras de formato 1/2/3 antes de la primera
decisión A2 de formato 4. El rechazo confundía ese historial previo con una
reintroducción de formato legacy después de haber empezado A2.

- `e7911c4`: valida el historial legacy retenido con el lector A1 existente,
  acepta la cadena legacy anterior a la primera decisión vinculada y sigue
  rechazando cualquier ranura legacy posterior al primer registro A2.
  También mantiene la validación de cada transición adyacente que termina
  en una decisión vinculada.
- Se añadió la regresión
  `first_bound_publication_accepts_multiple_closed_legacy_predecessors`.
- No se cambia el formato del registro, el suelo de versiones, el número de
  ranuras ni los criterios de aceptación; no se debilita el rechazo de
  retrocesos posteriores a A2.

A1 pasó en el SHA anterior; no se repite por el fallo A2.

**SMP/TLS observado en la misma matriz:** el job `reproduce-107 (4, combined)`
falló, mientras que las otras cinco variantes pasaron. El artefacto muestra
un bloqueo del invitado y fallos de página concurrentes en `tcp_close`,
`schedule_inner` y `Sosofs::read_extent_bytes`. Entre el SHA anterior que
pasó SMP/TLS (`4309a2f`) y `c38f9e8` no cambió ningún archivo del kernel
(sólo el marcador de espera del arnés A2 y este roadmap). La investigación
de SMP/TLS permanece separada en el PR correspondiente; no se modifica ni
se debilita aquí.

**Siguiente paso:** lanzar la matriz completa en el nuevo SHA. A2 debe pasar
la primera publicación vinculada y completar los dos ciclos de release:
A→B confirmado y A→B con fallo de salud y restauración conjunta A, incluido
el arranque posterior y la conservación del kernel anterior. Repetir el
resultado SMP/TLS sobre ese SHA para distinguir regresión reproducible de
fallo intermitente. No fusionar, habilitar OTA de producción ni desplegar
en ROG.


### A2 — compatibilidad con identidad A1 sin digest de kernel y timeout de repetición SMP (2026-12-21)

La matriz del SHA `af0200bccdbb78ccb4fd8b2e519cf91cec54eeef` pasó
`migration-host`, los shims UEFI, el fixture de pareja A/B, Socker OCI,
Alpine OCI, Linux real y aplicaciones SAL. El ciclo A2 real falló al preparar
el primer release porque el fixture esperaba que la identidad A1 anterior
incluyera `kernel=`. Las imágenes A1 históricas generan
`/etc/soso-release` con versión/build/fecha, pero sin ese campo. El updater
también rechazaba ese formato en la admisión y en la recuperación de staging
no armado, aunque el kernel en ejecución se mide por separado y el diario ya
lo vincula por tamaño y SHA-256.

- `daaeb64`: en la verificación de pareja A2, el nuevo release sigue
  requiriendo exactamente un `kernel=` que coincida con el kernel medido.
  En rollback se admite la identidad A1 histórica sin ese campo; si el campo
  existe, debe coincidir y no puede estar duplicado.
- `e750c1a` y `0921bcb`: el updater admite la ausencia del campo únicamente
  como formato A1 legado. La identidad medida del kernel anterior se guarda
  y verifica en el diario; cualquier digest declarado que no coincida sigue
  siendo un rechazo. La recuperación de staging no armado aplica la misma
  regla.
- `f83cd37`: identidades con `kernel=` vacío o duplicado se consideran
  malformadas, no identidades A1 antiguas.
- `2ba7226`: el fixture QEMU ya no modifica preventivamente la identidad
  antigua. Deriva el hash anterior del ELF A realmente instalado, ejecuta el
  ciclo de actualización desde una identidad A1 sin `kernel=` y comprueba
  que el rollback restaura bytes y metadatos originales exactos.
- Se añade una regresión unitaria que exige digest en el nuevo release,
  permite la identidad A1 sin digest sólo en reversión y rechaza valores
  incorrectos o duplicados.

**SMP/TLS:** en `reproduce-107 (4, scheduler-only)`, la primera repetición
pasó y la segunda agotó el presupuesto de 420 s durante la batería completa
`init test`; no hubo un `init: FALLO` ni un panic equivalente al fallo
anterior. Las otras cinco variantes pasaron. `cd7682b` permite que
`ssh_init_test` lea un presupuesto acotado entre 420 y 900 s, y
`c11c74d` fija 900 s sólo para la matriz `scheduler-only` (420 s en las
demás). Se mantiene la misma batería PID 1, el mismo número de repeticiones,
los mismos asserts y el timeout global de 90 minutos del job; no se omite ni
relaja ninguna prueba.

**Siguiente paso obligatorio:** esta tanda activa la matriz completa en el
nuevo SHA. Verificar host A2, no-std, los dos shims, todos los escenarios A1,
el ciclo real A→B confirmado, el ciclo A→B con fallo de salud y restauración
conjunta A, el arranque posterior, el kernel retenido y las seis variantes
SMP/TLS con sus repeticiones. Si aparece un fallo, leer el log/artefacto
vigente y corregir su causa antes de otra oleada. No fusionar, habilitar OTA
de producción ni desplegar en ROG.
