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

Los cambios posteriores a 3aba7fb requieren nueva validación en CI.

## Pendiente
- [x] Ejecutar matriz existente de 2/4 CPU sin reducir repeticiones (TLS pasa).
- [ ] Validar el arreglo del vigilante con el test de framebuffer en 1/2/4/8 CPU.
- [x] Revisar retención/liberación de inodos y propagar errores al conservar
  ejecutables; validar la corrección en CI y revisar la semántica tras fallos
  de publicación del backend.
- [ ] Capturar propietarios y esperas de PROCS, FS y consola mediante
  instrumentación diagnóstica no bloqueante, sin imprimir con locks
  conflictivos; preservar evidencias antes de cambiar el scheduler.
- [ ] Revisar resolución de mmap y duración de PROCS, cuotas y vida
  de AddrSpace; no liberar el lock sin asegurar invariantes.
- [x] Revisar almacenamiento de contexto de excepciones y sustituirlo por
  una foto local a cada invocación, sin dependencia de GS.
- [ ] Compilar y validar el cambio en QEMU, incluyendo excepciones simultáneas.
- [ ] Revisar cierres de descriptores durante la muerte de procesos: la
  publicación de archivos puede ocurrir bajo PROCS. No aplazarla sin
  preservar la visibilidad de los datos al regresar wait y la política de cuotas.
- [x] Identificar etapas TLS clásica/PQ y añadir controles de 1 y 8 CPU.
- [ ] Ejecutar matriz ampliada y confirmar resultados; si persiste el fallo,
  aislar la etapa en un guest independiente.
- [ ] Verificar diagnósticos fuera de PROCS y medir contención restante;
  las operaciones de mapeo y cuota siguen serializadas.
- [ ] Validar CI final del SHA exacto y no fusionar hasta estabilizar.
