# SMP/TLS — estabilidad y regresiones VFS

PR independiente de SosoFS A2 (#248), basado en main 0192fc5.

## Evidencia
CI 50738130684 sobre 9ae3e7d: scheduler-only 2/4 y combined 2 pasan;
tls-only 2/4 bloquean también el banner SSH; combined 4 falla en la
supervivencia de un ejecutable reemplazado (22 pruebas de hilos pasan).
En tls-only 2 se repiten esperas en FS y consola; en tls-only 4 se repiten
PROCS, page_fault_handler y CRC. No demuestra aún un ciclo de locks ni
un fallo criptográfico. Confirmar los fallos también en main.

CI 50744884260 sobre d01dabc: cinco de seis jobs pasan, incluido combined 4.
TLS-only 4 pasa las dos primeras repeticiones y falla en la tercera.
Los registros apuntan de nuevo a PROCS, page_fault_handler y drop_fd_con.
El test engloba conexión PQ, clásica y dos rechazos; el nombre del test
no permite atribuir el bloqueo exclusivamente a ML-KEM.

CI 50757294590 sobre 3aba7fb: TLS-only pasa 3/3 en 1, 2, 4 y 8 CPU.
Scheduler-only 8 pasa 2/3: en la tercera repetición, init termina por SIGKILL
justo después de la suite de señales, antes del primer resultado de framebuffer.
El guest sigue respondiendo y probe de hilos pasa sus 22 comprobaciones.
Hay una carrera en el armado del vigilante: el plazo se publicaba antes
que la marca temporal, sin serialización con poll_fb_watchdog (bajo PROCS).
La corrección se debe validar, no se ha demostrado aún que explique el fallo.

## Cambios
- aa719ee: serializar lectura de inodos retenidos con reemplazo bajo FS.
- 119a854: tres procesos independientes deben sobrevivir al reemplazo del
  mismo ejecutable; verificar todos los PID y resultados.
- d92992ab: conservar los resultados de todas las repeticiones, incluso si falla alguna.
- 80b177d: contexto de excepción local a cada invocación, sin almacenamiento global ni GS.
- c2450d81: identificar cada etapa TLS, sin cambiar aserciones ni plazos.

- 338c1d4: propagar errores al conservar ejecutables y serializar la retirada de copias.
- a7f9789: ampliar la matriz estricta a 1/2/4/8 CPU (44 repeticiones).
- 29ddef0: emitir diagnósticos ordinarios de fallos mmap fuera de PROCS, conservando las decisiones de cuotas y mapeo.

- 3aba7fb: ejecutar matriz ampliada y evitar que el diagnóstico interrumpa las repeticiones.
- 5bac72f: serializar renovación/desarmado de keepalive con poll_fb_watchdog.
- 82aecb7 y 0c4f244: comprobar PID y terminación del hijo, y 64 ciclos de armado, renovación y desarmado del vigilante.

CI 50761329739 / 50761329768 / 50761329789 sobre 3f174655: los jobs
fallan al compilar init por usar la función local salida fuera de su ámbito
(E0425); corregido en 19862f9. No cuentan como resultado del vigilante ni TLS.

- 543104d y siguientes hasta 630aa1f: telemetría opt-in de PROCS, FS y
  CONSOLE_LOCK (dueño, esperas por CPU, adquisiciones, contención y try_lock
  fallidos), registro del ancla reubicada y captura por el monitor QEMU.
  SOSO_LOCK_DIAG=1 solo en matriz diagnóstica; se exige el ancla al arrancar.
  Cada fila tiene cuatro contadores seguidos por MAX_CPUS+1 contadores de
  espera; el último slot representa GS no inicializado. Un dueño 0 también
  puede representar una transición de adquisición/liberación. Las muestras
  son observaciones vivas, no una captura global atómica.
- 8bf3494: EXCL no espera PROCS; si la tabla está ocupada se conserva la
  exclusión, y solo se libera con evidencia de dueño muerto. No imprime
  mientras tiene EXCL.
- de41e52 y 2812917: conservar PID y cuota del propietario para cierres
  diferidos; publicar y vaciar cola/flag bajo el mismo lock y permitir un
  solo drenador no bloqueante. Mantener publicación síncrona antes de wait
  y la política histórica de cuota en la salida normal.
- 19862f9: corregir el E0425 del nuevo test framebuffer.
- 065b143: test host para validar límites y formato del ancla diagnóstica.

CI 50763161458 sobre e181869: diagnostic-host pasa. En check 50763161444
pasan qemu-sys y qemu-socker-smp 2/4; Linux real userland 50763161454 pasa.
La matriz instrumentada y el resto de jobs aún no han terminado.

- bf3fe58, 857cae5, c67d680: decidir el último cierre bajo CACHE y conservar
  una entrada reservada mientras se publica; el guard libera la entrada
  incluso si falla la I/O. Un open concurrente durante publicación sucia
  recibe EAGAIN; los cierres limpios no reservan la entrada. Un WriteBuf
  cuyo cierre es rechazado libera su referencia.
- 6a88b5b: 16 rondas con dos hilos cerrando escritor y lector de un mismo
  inodo; reabrir y comprobar los bytes exactos tras ambos joins.
- a928c32: revalidar exclusión de actualizaciones en fsync de escritor
  cacheado y streaming.
- be4acb2, 18ac117: separar descriptores de archivos legacy en exit_current
  si la tabla es exclusiva y la tarea sigue Running. Publicar sin PROCS
  antes de avisar WAIT_EXIT; mantener los otros cierres, tablas compartidas
  y muerte remota en la ruta previa y la política histórica de cuota.
- 15f98a1: hijo sale dejando archivo abierto; el padre comprueba datos
  inmediatamente después de wait.

CI 50763161458, job 156647290787, sobre e181869: TLS-only 4 falla en
la tercera repetición, durante reject-classic (PQ y clásico previos pasan).
Las tres capturas de telemetría son idénticas: CPU 3 posee PROCS y FS,
CPU 0 espera PROCS; CONSOLE libre. PROCS: 140820 adquisiciones, 46601
contenciones; FS: 667 adquisiciones, 16 contenciones. La simbolización
incluye RawVec::finish_grow y Talc llist::IterMut::next, además del
scheduler. La captura confirma contención y falta de progreso, no
demuestra aún un ciclo de locks ni corrupción del asignador. Priorizar
auditoría de heap y telemetría de adquisición de Talc sin imprimir
ni reservar memoria en sus caminos críticos.

- 4fda15f4 y bc94b0d: reservar entrada de caché antes de cargar el
  contenido inicial, fuera del lock CACHE; liberar reserva ante error.
  Los opens concurrentes con carga/volcado en curso reciben EAGAIN.
- 15a799f, c4d401d, 5c2ea46: reservar conversión exclusiva a streaming,
  comprobar cuota/posición y conservar el búfer si falla; utilizar el
  inodo devuelto por la publicación, sin resolver otra vez el nombre.
  La entrada del nuevo write queda en el búfer de streaming y se publica
  al vaciar, fsync o close.
- b1cd37e: pruebas de terminación remota de un hijo bloqueado o activo
  con un archivo sucio abierto, verificando los bytes tras wait.

## Auditoría de Talc (4.4.3)
La matriz 50763161458 terminó con 10/12 jobs SMP correctos y el job host
correcto. Los otros cinco workflows sobre e181869 pasaron. Combined 4,
job 156647290606, falla 1/5 en reject-classic, igual que TLS-only 4
(1/3). En combined 4 aparecen espera en Talc::dealloc y recorrido
llist::IterMut::next. Las lecturas virtuales del monitor fallan con
Cannot access memory; no inferir propietarios de esa captura.

- fbe8f5d, 0e2fe80: extender seguimiento de locks a TALC y HEAP_NOTES.
  Se mantiene una sola exclusión para malloc/free/claim y auditoría.
  No se sustituye la versión del asignador.
- e1eec9f, 73ac733, beb975b, f30c63b: página alineada de telemetría
  física, ancla tras mm::init, contadores y progreso por CPU. Fases:
  0=terminado, 1=validación de alloc, 2=espera de Talc, 3=malloc,
  4=registro, 6=validación de free, 7=retirada de nota,
  8=espera de Talc, 9=free, 10=free rechazado.
  Las observaciones no son una fotografía global atómica.
- ed06ce8: recorrido acotado y comprobación de nodos y ciclos de listas
  libres sin imprimir ni consultar DMA bajo Talc. Una lista demasiado
  larga no equivale por sí sola a corrupción. El layout inspeccionado
  corresponde a Talc 4.4.3 de Cargo.lock; revisar antes de actualizarlo.
- b5701c8: historial de alloc/free copiado con try_lock y mostrado fuera
  de sus locks.
- 970dd69: comprobar registro vivo, extensión, tamaño, alineación y
  centinela antes de free; ante incoherencia se detiene sin mutar Talc.
- 02a70c3: prueba host del formato y recuento de palabras y verificación
  de lectura de la página física completa al arrancar cada guest.

Validación de ff297c8, CI 50789132336: al preparar la segunda tanda,
11/12 jobs SMP y diagnostic-host han pasado, incluido TLS-only 4 (3/3)
y combined 4 (5/5); solo combined 2 sigue ejecutándose. Los otros cinco
workflows del mismo SHA han terminado con success. El guest TLS-only 4
verifica la lectura física de las 207 palabras en las tres repeticiones.

Segunda tanda de control: mismo código de kernel y userspace, mismas
44 repeticiones (1/2/4/8 CPU, tres suites), SOSO_LOCK_DIAG=0. El CI de
pull_request usará el modo normal; workflow_dispatch permitirá seleccionar
0 o 1 para reproducir ambos modos. Cada repetición sin telemetría debe
tener log de serie y no contener el ancla SOSO_LOCK_DIAG. No se desactivan
los centinelas, la auditoría ni las comprobaciones del asignador.
No fusionar por el éxito de una sola tanda; el origen exacto del bloqueo
anterior sigue sin demostrarse.

## Segunda tanda y revisión de transición SMP
- CI instrumentado 50789132336: 11/12 jobs SMP correctos. Combined 2
  falla 2/5: un bloqueo en init y otro en TLS clásico. Primera captura:
  CPU 1 posee PROCS y espera FS; CPU 0 posee FS; TALC, HEAP_NOTES y
  CONSOLE libres. Los contadores permanecen constantes. No se demuestra
  que Talc sea la causa raíz.
- CI normal 50800138124 sobre 9f5eb16: 9/12 jobs correctos. Scheduler
  4 falla 1/3 y combined 4 falla 1/5 tras setpgid de dos hijos; TLS 8
  falla 2/3 en reject-classic. Aparecen page_fault_handler, PROCS,
  NET/tcp_close y Talc/dealloc. Los demás cinco workflows pasan en
  ambas tandas.
- c502ef2, e6ddc91, a09e856: seguimiento del lock NET real y primera
  falta de página de kernel por CPU (RIP, RSP, CR2, error y marcador de
  registro completo). La página física de diagnóstico contiene 330
  words con MAX_CPUS=16, y el host verifica que todos sean legibles.
- 9202d17: preservar el marco original antes de panic y no desreferenciar
  RIP/RSP ni recorrer heap/DMA desde el handler fatal. El panic sigue
  siendo fatal; no se intenta recuperar una falta de kernel.
- 015b0d9: eliminar force_unlock y flush síncrono desde muerte/panic de
  usuario; el log se conserva y persiste por las rutas normales. No
  liberar por la fuerza locks que otra CPU pueda estar usando.
- 015b0d9, 77bf52b, fd8e49b, 7585801: retirarse al CR3 de kernel antes
  de publicar bloqueo/desalojo; actualizar estado y current_pid bajo
  PROCS en block_current, wait nativo/Linux, futex y timer. Atender
  kill_pending antes de dormir. No modificar la autorización de señales.
- e6ab0be: ocho rondas de señales a dos hijos del mismo grupo, con
  esperas de 0/1/5/20 ms y waitpid exacto por PID y código.

Validar ambas variantes con la misma matriz estricta. Aún se necesita
revisar la publicación síncrona de archivos en muerte remota bajo PROCS,
y comprobar si los fallos de página originales se resuelven. La causa
raíz no está demostrada. No fusionar hasta tener resultados del SHA.

## Diagnóstico de VirtIO y DMA
CI 50815468549 sobre a8c5a6d: al revisar, 21/24 jobs SMP correctos,
1 fallido (combined 4 instrumentado), 2 combined 8 en curso. Todas
las suites aisladas TLS/scheduler pasan en ambos modos. Combined 4
instrumentado falla 1/5 durante reject-untrusted, con capturas repetidas:
CPU 3 posee PROCS/FS y su RIP cae en VirtQueue<...,16>::can_pop
dentro de add_notify_wait_pop; CPU 0 posee NET y su RIP se encuentra
en la entrada de page_fault_handler; CPU 1 espera NET; CPU 2 está
en el scheduler. TALC y HEAP_NOTES libres. No hay un primer fallo
de kernel registrado en la página física: no asumir que el handler
alcanzó el shim, ni que VirtIO causó la falta. La cola de 16 es
compatible con el camino de bloque; falta identificar el dispositivo.

- 1e250ae, 3136df0, 1dbb31e: seguimiento BLK0/BLK1, camino común
  de E/S para rootfs/modelos/live y registro de operación pendiente
  (lectura, escritura, flush, sector, bytes, entradas al driver,
  retornos y errores). Se registra después de adquirir el lock del
  dispositivo, no se afirma que la petición llegó al hardware.
- ff5884f: seguimiento del mutex de la NIC VirtIO; retirar el printk
  de la primera MSI-X en IRQ dura (se mantiene el contador).
- 5d7da5b, 8fc04f6: seguimiento DMA_FREE y diagnóstico de listas DMA
  con try_lock y copia escalar, sin imprimir con sus locks cogidos.
- 6cd6268: captura física por QEMU, diez locks, heap, faltas y dos
  registros de E/S; 426 words con MAX_CPUS=16, verificados en el
  arranque de los guests instrumentados. Test host ajustado al layout.

No introducir un timeout que devuelva/desasigne un buffer DMA mientras
el dispositivo aún lo pueda usar. Para abortar peticiones será necesario
verificar un protocolo de reset/quiescencia y propiedad de descriptores.
Las rutas de FS bajo PROCS (mmap y muerte remota) siguen pendientes;
la instrumentación no demuestra aún un ciclo de locks. Validar las
modificaciones nuevas antes de atribuirles una mejora.

## Terminación remota y CR3 del planificador
- a8d4dc3: eliminar las activaciones CR3 de procesos bloqueados
  durante sondeo TTY/pipe/socket. Esas rutas usan copias verificadas
  del AddrSpace explícito a través del mapeo físico. No dejar un CR3
  prestado al soltar PROCS y quedar ocioso.
- 3b59537, c9558b6, e6c2882, 2e92dbf: estado interno Finishing para
  muerte con ficheros legacy en una tabla exclusiva. Un planificador
  reclama el proceso y retira descriptores de uno en uno bajo PROCS,
  sin reservar una cola, publicando fuera de PROCS/NET y de la IRQ
  del temporizador. Solo después se ejecuta la finalización previa y
  se publica WAIT_EXIT. La ABI de ps lo representa como Sleeping.
  Una muerte posterior no puede reclamarlo de nuevo; teardown SSH
  puede dejarlo huérfano sin tocar sus descriptores. Un proceso
  detenido sigue siendo elegible para finalizar.
- 69344e0: ampliar regresión de muerte remota a dos ficheros sucios
  por proceso y tres casos: bloqueado, activo y detenido. Comprobar
  datos exactos de ambos inmediatamente después de wait.

Alcance: se conserva la política histórica de cuota de salida y la
finalización previa para tipos de FD no legacy, tablas compartidas,
cierre de consola bajo NET y muerte de hilos en el timer. Falta
validar que pipe/PTY, señales y wait mantienen sus invariantes; no
dar por eliminadas todas las rutas de E/S bajo PROCS (mmap sigue ahí).
No se modifica el protocolo VirtIO de abortar DMA; falta identificar
la petición atascada mediante el nuevo diagnóstico antes de diseñar
un reset seguro. Estos cambios no tienen aún resultados de CI.

## Lectura legacy de mmap fuera de PROCS
La matriz 50815468549 sobre a8c5a6d terminó con 21/24 jobs correctos,
dos fallos (combined instrumentado 4 y 8, uno de cinco intentos en cada
caso) y combined normal 8 cancelado. El fallo combined 8 vuelve a
aparecer durante reject-classic. No equivale a una validación completa.

- ff26a85: revisión monotónica del libro mmap, snapshot y guard de
  validación; instalación de hoja nueva sin reemplazar una presente.
- c8a5e19: plan privado de fault legacy bajo PROCS, lectura de archivo
  de 4 KiB, racimo de hasta 128 KiB y huge de 2 MiB sin PROCS.
  Eliminar buffer TRANSITO global. Mantener frames candidatos con RAII,
  liberar al fallar, revalidar identidad de AddrSpace/revisión/cuota
  bajo PROCS antes de publicar; registrar reclaim después de instalar.
- 729fc5f: regresión de dos hilos sobre la misma región file-backed,
  con intervalo alineado de 2 MiB, racimo y EOF parcial; verificar
  datos de cada página y cola a cero.
- 1a6b3a0, 861d15a: validar región ganadora en todo el intervalo,
  invalidar TLB local en nueva hoja huge, y reintentar un fault de
  hardware tras cambios repetidos del libro sin instalar datos obsoletos.
  Los prefaults sintéticos fallan si no estabilizan la revisión.

Se conserva el camino protegido v12 y sus fixtures bajo PROCS; requiere
una revisión específica de autorización, pinning y reclaim. La revisión
global invalida conservadoramente también usos de with_mmap_mut que solo
inspeccionan. El test no garantiza que QEMU elija siempre el camino huge:
si no hay bloque contiguo se permite fallback. Validar las nuevas
rutas, especialmente cambios de permisos concurrentes y cuotas.
No se modifica todavía el protocolo de reset de VirtIO.

## Pendiente
- [x] Ejecutar matriz existente de 2/4 CPU sin reducir repeticiones (TLS pasa).
- [ ] Validar el arreglo del vigilante con el test de framebuffer en 1/2/4/8 CPU.
- [x] Revisar retención/liberación de inodos y propagar errores al conservar
  ejecutables; validar la corrección en CI y revisar la semántica tras fallos
  de publicación del backend.
- [x] Implementar telemetría atómica de propietarios y esperas de PROCS, FS
  y consola y captura externa mediante el monitor local de QEMU.
- [ ] Verificar el ancla y las muestras en una compilación instrumentada;
  comparar con una ejecución no instrumentada para medir perturbación.
- [ ] Validar resolución legacy de mmap fuera de PROCS y revisar ruta v12, cuotas y vida
  de AddrSpace; no liberar el lock sin asegurar invariantes.
- [x] Revisar almacenamiento de contexto de excepciones y sustituirlo por
  una foto local a cada invocación, sin dependencia de GS.
- [ ] Compilar y validar el cambio en QEMU, incluyendo excepciones simultáneas.
- [x] Revisar contexto y sincronización de cierres diferidos; eliminar la
  espera de PROCS bajo EXCL y evitar drenadores concurrentes.
- [x] Reducir I/O bajo PROCS en exit_current de tarea Running con tabla
  exclusiva (archivos legacy); prueba de visibilidad tras wait añadida.
- [x] Hacer atómica la elección del último cierre de caché y liberar la
  referencia de WriteBuf rechazada; añadir regresión de cierres concurrentes.
- [ ] Validar cierre TCP/PTY, exec/dup2, wait y publicación con cuota, incluida
  la nueva regresión. Revisar muerte remota y cierre en timer por separado.
- [x] Reservar la entrada antes de la lectura inicial, sin I/O bajo CACHE.
- [ ] Validar reapertura tras writeback y comportamiento EAGAIN bajo carga;
  revisar si es necesario esperar/reintentar fuera de locks.
- [ ] Completar revisión de autorización de writeback del último lector
  y de identidad de escritores mezclados; revisar gestión de referencias
  ante fallo de admisión de FD. No cambiar cuotas ni relajar la exclusión.
- [x] Hacer reversible la conversión a streaming ante error previo a commit.
- [ ] Validar conversión (éxito, fallo, cuota, reapertura y lectores activos).
- [x] Auditar rutas de Talc y añadir seguimiento de propietario, espera y
  progreso alloc/free, con captura física y comprobación de registros.
- [ ] Validar CI instrumentado del nuevo HEAD; si hay bloqueo, comparar
  fase y contadores por CPU con propietarios de TALC/HEAP_NOTES/PROCS/FS.
- [ ] Confirmar causa raíz; comparar ejecución sin instrumentación y
  revisar los límites de la auditoría y posibles rutas de IRQ/DMA.
- [x] Identificar etapas TLS clásica/PQ y añadir controles de 1 y 8 CPU.
- [ ] Ejecutar matriz ampliada y confirmar resultados; si persiste el fallo,
  aislar la etapa en un guest independiente.
- [ ] Verificar diagnósticos fuera de PROCS y medir contención restante;
  las operaciones de mapeo y cuota siguen serializadas.
- [ ] Validar CI final del SHA exacto y no fusionar hasta estabilizar.
