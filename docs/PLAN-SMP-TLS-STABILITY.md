# SMP/TLS — estabilidad y regresiones VFS

PR independiente de SosoFS A2 (#248), basado en main 0192fc5.

## Evidencia
CI 50738130684 sobre 9ae3e7d: scheduler-only 2/4 y combined 2 pasan;
tls-only 2/4 bloquean también el banner SSH; combined 4 falla en la
supervivencia de un ejecutable reemplazado (22 pruebas de hilos pasan).
En tls-only 2 se repiten esperas en FS y consola; en tls-only 4 se repiten
PROCS, page_fault_handler y CRC. No demuestra aún un ciclo de locks ni
un fallo criptográfico. Confirmar los fallos también en main.

## Cambios
- aa719ee: serializar lectura de inodos retenidos con reemplazo bajo FS.
- 119a854: tres procesos independientes deben sobrevivir al reemplazo del
  mismo ejecutable; verificar todos los PID y resultados.

## Pendiente
- [ ] Ejecutar matriz existente de 2/4 CPU sin reducir repeticiones.
- [ ] Revisar retención/liberación de inodos y publicación de reemplazos
  ante errores de memoria o IO; mantener semántica y orden de locks.
- [ ] Capturar propietarios y esperas de PROCS, FS y consola mediante
  instrumentación diagnóstica no bloqueante, sin imprimir con locks
  conflictivos; preservar evidencias antes de cambiar el scheduler.
- [ ] Revisar resolución de mmap y duración de PROCS, cuotas y vida
  de AddrSpace; no liberar el lock sin asegurar invariantes.
- [ ] Revisar diagnóstico de excepciones por CPU, incluidos arranque
  temprano y excepciones anidadas; evitar depender de GS no inicializado.
- [ ] Separar TLS convencional/PQ, añadir controles de 1 y 8 CPU y
  repetir matrices para confirmar que no quedan bloqueos.
- [ ] Validar CI final del SHA exacto y no fusionar hasta estabilizar.
