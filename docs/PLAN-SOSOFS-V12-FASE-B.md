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
| B1. Contabilidad y reservas (SEC31) | En desarrollo: invariante de partición lógica reforzado; tests sin ejecutar | Definir propietario estable del volumen e identidad persistente; separar cuota lógica, datos físicos, metadatos y presupuesto transitorio CoW. Contabilizar sparse, enlaces, copy-up y snapshots sin doble cargo. Reservar antes de mutar y liberar sólo al cierre durable. Pruebas ENOSPC, overflow, concurrencia, remount y cortes. |
| B2. Volúmenes compartidos escribibles | Prototipo de cuota común y restauración explícita de política externa; sin activar en kernel | Un volumen con dos contenedores usa una única cuota física de volumen; política explícita para cuotas por contenedor, sin bypass mediante alias, mmap, writeback o ambos ABI. Reservas y permisos vinculados a inodos/generación; no habilitar exportaciones arbitrarias. |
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

### B1 — auditoría inicial de contabilidad (2026-12-26)

- `RootStorageUsage` distingue bytes lógicos, bloques físicos de datos y registros de inode/dirent/extent. La contabilidad recorre el árbol bajo el bloqueo del volumen, deduplica inodos dentro de cada raíz y limita el recorrido. Los equivalentes de hojas son una carga estable por número de registros, no la ocupación exclusiva real del árbol B; `MetadataBlockUsage` informa hojas y nodos internos exclusivos/compartidos por separado.
- `check_physical_limits` verifica el árbol staged antes de publicar el superbloque alterno. `with_transaction_limit` acota asignaciones CoW acumuladas en la mutación serializada y conserva el techo global más estricto. `DescriptorTable` conserva guardas y límites de namespaces retirados hasta el cierre de sus descriptores. Son mecanismos existentes, no una acreditación de sus tests en esta rama.
- La cuota lógica finita se divide entre raíces escribibles exclusivas; no equivale a reservar capacidad física. Antes, `OverlayMountTable::add` permitía añadir otra raíz escribible después del reparto. El commit `8dcdb240a450980b111a0ad642c540929167130f` conserva el presupuesto total en la tabla, impide añadir raíces escribibles posteriormente y lo vuelve a verificar antes de publicar reservas. Las adiciones RO no consumen cuota. No se retira la prohibición de cuotas sobre volúmenes compartidos escribibles.
- `caa72cd10069920202fb5c4e7cddf5c0f6631290` amplía `v12_multimount_partitioned_quota_caps_descriptor_growth` con rechazos de raíces tardías con cuota finita/sin límite, volumen compartido, reparto insuficiente sin mutación y control positivo RO. Mantiene las comprobaciones de escritura mediante descriptor y los contadores exactos de la prueba original.

Pendiente B1: definir reserva y propietario de volumen compartido con identidad estable, contabilización de capacidad física global y publicación/reapertura durable; cubrir dos escritores, errores de E/S, ENOSPC, rollback y vida de descriptores antes de tocar el gate del kernel. No se ha ejecutado CI ni compilación sobre estos commits. Reproducir con `cargo test -p sosofs --features std v12_multimount_partitioned_quota_caps_descriptor_growth` y luego las suites completas.

### B1/B2 — primer contrato de cuota común por raíz (2026-12-26)

- `36a9e19c5f317a71528a62a9a7bf856f9ce99ee8`: `SharedVolumeLimits` distingue límites explícitos de bytes lógicos, bloques físicos de datos y registros de metadatos; cero es un límite real. El administrador prepara la política en el token de raíz, no desde un descriptor o argumento no autorizado. La comparación de reservas exige que todas las referencias al mismo inode de volumen compartido (incluidas las RO) tengan exactamente la misma política. Una referencia ilimitada o con límites diferentes se rechaza mientras exista una reserva activa o retirada aún retenida por descriptores.
- La admisión mide el uso real comprometido antes de publicar guardas. El precommit comprueba el árbol staged y deduplica las raíces compartidas por inode entre todas las tablas vivas; no suma la misma capacidad por contenedor. Un exceso devuelve ENOSPC y usa la reversión CoW existente. Se conservan las cuotas exclusivas de contenedor y su prohibición de mezclar raíces compartidas escribibles: todavía no se ha diseñado una política combinada. La política no sustituye la reserva de bloques libres globales ni el presupuesto transitorio CoW.
- `9ec6454043aa1fd2181720accd92a2841aa5deda` y `c41f2f540f847350bfdb09364482580a1aecda0c`: prueba host `v12_shared_volume_limit_is_common_and_survives_retired_leases`, dos escritores del mismo volumen vía alias, rechazo de políticas discrepantes, recuperación de capacidad al truncar, ENOSPC sin modificación de integridad, guardas de namespace retirado mientras vive un descriptor, admisión sobre contenido existente y techos lógico/metadatos independientes. No se afirma que estas aserciones hayan pasado.

**Límite importante:** la política actual vive en el registro de reservas del montaje. Desaparece al cerrar la última referencia y no sobrevive al remontaje ni al reinicio. El test explicita ese comportamiento para no confundirlo con una cuota persistente. No activar esta API desde el kernel ni exponerla a Socker/Compose. Próximo paso: contrato persistente de identidad/propietario/límites de volumen, validación de cambios de política, restauración antes de aceptar escritores, control de alias y enlaces exteriores, accounting de mmap/writeback/cierres, límites de capacidad física global, y ensayos de cortes y reapertura. Mantener sin cambios el gate de producción y las rutas A1/A2.

Reproducir: `cargo test -p sosofs --features std v12_shared_volume_limit_is_common_and_survives_retired_leases`. Después ejecutar los tests de cuotas anteriores y la batería completa. No se ha compilado ni ejecutado CI sobre estos commits de desarrollo.

### B1/B2 — registro externo y restauración explícita de cuotas (2026-12-26)

- `71ccb0e` y `9d23536`: codec no_std `SharedVolumePolicy` (SOSOQ001) con identificación externa de dispositivo de 128 bits, revisión explícita no nula, registros ordenados de inode raíz/UID propietario/límites, tamaño acotado a 256 entradas, CRC32C y rechazo de longitudes, orden, duplicados, versión y campos reservados incorrectos. CRC no autentica la política: la fuente de confianza y la revisión mínima deben suministrarse por un llamante autorizado.
- `2b5d72a` y `955a304`: política restaurada separada del registro de leases. Se verifica antes de admitir escritores y en cada publicación CoW, incluso sin contenedores vivos: identidad de directorio, UID propietario, disjunción de raíces configuradas y límites sobre uso real. Los montajes compartidos heredan la cuota del registro y no pueden sustituirla por una distinta. Se deduplica el mismo inode entre política restaurada y leases. Se rechaza restaurar sobre conversión pendiente.
- `5f8e7e0`: nueva entrada experimental `RestrictedV12::open_streaming_with_shared_policy` recibe bytes de registro, identidad y revisión esperadas. Si falla la restauración, no devuelve un volumen escribible. Prueba de rechazo antes de crear namespaces, discrepancia de cuota por alias, cierre de última reserva, reapertura del dispositivo con el registro y reutilización de capacidad tras truncar. El codec incluye pruebas de roundtrip, identidad/revisión incorrectas, truncamiento, corrupción, padding y orden canónico.

**Decisión de compatibilidad y límites:** SosoFS v12 no tiene UUID de filesystem ni indicador de feature incompatible para esta política. No se modifica la representación on-disk ni se introduce un tipo de item que un kernel antiguo pueda ignorar. El registro es serializable pero su publicación durable/autenticación, asociación con la identidad física (por ejemplo GPT GUID más ancla externa contra sustitución), recuperación de revisiones, y selección obligatoria de la apertura con política por kernel/live/rescate siguen pendientes. Una reapertura por la API ordinaria aún no restaura el registro, por lo que no es una cuota persistente de producción. No afirmar protección contra rollback de disco, hardlinks exteriores o restauración con otro kernel hasta cerrar esas rutas. No habilitar opciones de Socker/Compose.

Siguiente bloque: cerrar contabilidad de enlaces cruzados y movimiento de raíces bajo política, diseñar publicación durable del registro con cortes y recuperación, y conectar la selección de perfil únicamente después de verificar compatibilidad y pruebas. Ejecutar `cargo test -p sosofs --features std registry_is_canonical_bounded_and_revision_bound` y `cargo test -p sosofs --features std v12_restored_shared_policy_survives_last_lease_and_reopen` al estabilizar. No se ha compilado ni ejecutado CI sobre esta tanda.
