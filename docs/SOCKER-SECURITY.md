# Socker: seguridad de contenedores

SEC1/SEC2 — política de syscalls. El kernel mantiene una lista explícita de
operaciones nativas permitidas para procesos confinados. Las operaciones
administrativas y de dispositivos globales se deniegan con EPERM antes de
validar argumentos. El host conserva la ABI anterior. La ABI Linux conserva
su despacho separado; cada ampliación debe revisar también sus permisos.

La lista es una primera barrera, no una certificación de aislamiento.
Las operaciones permitidas aún necesitan autorización sobre cada objeto.
Pendientes: raíces/capas/volúmenes, enlaces y carreras, descriptores y
terminales, IPC, red, cuotas jerárquicas, importación OCI y fuzzing.
No ejecutar imágenes no confiables hasta validar estas fronteras.

Prueba en QEMU desechable:
`cargo xtask test -- --guest sys --only socker-seguridad`.
La prueba de regresión comprueba EPERM, operaciones ordinarias y que el
host invitado sigue vivo. No ejecutar el binario de prueba en el host real.
