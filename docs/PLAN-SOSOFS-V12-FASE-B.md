# SosoFS v12 — fase B: contenedores y almacenamiento

Inicio: 2026-12-26. Base: `bb53511763c3ce6d7f8bd0a51b5ddf528c846427` (main).
Este trabajo se desarrolla en una rama independiente de la release 0.5.x y de la estabilización A1/A2. No acredita la migración física de la ROG ni modifica su disco.

## Contrato de alcance

Fuente: PLAN-SOSOFS-V12-ROG.md, decisión de alcance del 17-12; container-security-roadmap.md (SEC29, SEC31, SEC42, SEC44).
Se mantiene el formato v11/v12 y la recuperación A1/A2; no se cambia VERSION, la configuración de producción ni el perfil por defecto. No ampliar la autoridad de los contenedores. El núcleo sigue siendo responsable de autorizar y reservar por identidad de objeto, no por una ruta de usuario. Las opciones no soportadas se rechazan.

Estado inicial comprobado por lectura de código: existen montajes overlay, límites separados (datos, items de metadatos, bloques CoW temporales y hojas de metadatos), partición de cuota lógica entre capas exclusivas y opciones storage_opt. `kernel/src/task/v12_io.rs::prepare_configured_overlay_spawn` sigue rechazando exportaciones y volúmenes escribibles sujetos a cuota; esta barrera no se retira hasta implementar y probar la contabilidad correspondiente. La entrada overlay sigue condicionada a overlay_test() y ContainerAdmin. No confundir código presente con pruebas aprobadas.

## Orden de implementación

| Bloque | Estado | Criterio de aceptación |
|---|---|---|
| B0. Admisión coherente | Primer cambio en b4d99382b15c042ecedef3d0539e3f29bf85074e; tests añadidos, no ejecutados | Las mutaciones del manifiesto mantienen las mismas restricciones independientemente del orden; rechazo atómico de volúmenes o binds incompatibles, controles positivos read-only y roundtrip. |
| B1. Contabilidad y reservas (SEC31) | Pendiente | Definir propietario estable del volumen e identidad persistente; separar cuota lógica, datos físicos, metadatos y presupuesto transitorio CoW. Contabilizar sparse, enlaces, copy-up y snapshots sin doble cargo. Reservar antes de mutar y liberar sólo al cierre durable. Pruebas ENOSPC, overflow, concurrencia, remount y cortes. |
| B2. Volúmenes compartidos escribibles | Pendiente | Un volumen con dos contenedores usa una única cuota física de volumen; política explícita para cuotas por contenedor, sin bypass mediante alias, mmap, writeback o ambos ABI. Reservas y permisos vinculados a inodos/generación; no habilitar exportaciones arbitrarias. |
| B3. Montajes avanzados | Pendiente | Reglas de precedencia y conflictos entre destinos, capas y volúmenes, RO efectivo, copy-up, whiteouts, rename, exec/dirfd y cierre diferido. Casos positivos y negativos, sin fallback al VFS legacy. |
| B4. Socker/Compose | Pendiente | Integrar el contrato ya existente --storage-opt / storage_opt (size y claves soso.*), preservar compatibilidad y manifiestos legacy, mostrar límites/consumo efectivos autorizados y rechazar opciones no aplicadas. No inventar flags públicos definitivos. |
| B5. Estabilización | Pendiente | Tests host SosoFS/Socker, QEMU native/Linux, stress SEC42 con 2/4/8 CPU, regresiones A1/A2, Socker OCI, Alpine y Linux real. Evidencia SEC44 en dispositivo desechable antes de producción. |

## Siguiente paso reproducible

1. Ejecutar `cargo test -p socker-core phase_b_` y la suite completa de socker-core al estabilizar B0.
2. Auditar las definiciones de StorageLimits, OverlayMountTable, RootReservation, las rutas de publicación en migration.rs y los tests ya existentes. Registrar las unidades, propietario y límites de cada contador; identificar casos que no tienen cobertura.
3. Diseñar el contrato B1 sobre las transacciones CoW existentes, con tests host de dos escritores y rollback antes de tocar el gate del kernel. Mantener el rechazo de cuotas sobre volúmenes compartidos mientras no se pruebe el contrato.
4. Commits pequeños con [skip ci] durante desarrollo; ejecutar la matriz completa en un SHA de estabilización sin [skip ci]. No fusionar, publicar release ni desplegar sin orden y evidencia.

## Registro

- Base main exacta indicada arriba. B0 evita que agregar_montaje o set_binds dejen un manifiesto con cuotas v12 en estado incompatible después de su validación inicial. No sustituye la autorización del kernel ni habilita B1/B2.
- Ninguna compilación ni prueba ejecutada en este primer bloque; la aceptación permanece pendiente.
