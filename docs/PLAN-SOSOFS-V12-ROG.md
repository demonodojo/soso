# Plan: la ROG con la raíz en SosoFS v12

Estado: propuesta (2026-12-15). Punto de partida: `origin/main` en 0.4.2.

## Objetivo y lo que no entra

**Hecho** quiere decir que la ROG arranca el kernel *normal* (sin features de
prueba) con la raíz p3 en v12 escribible. Arranca el init de la distribución
(sosh, sshd, WM, `ask`), pasa las OTA y conserva sus datos. Antes ha hecho una
copia verificada y existe un camino de vuelta probado.

**No entra, al menos al principio:** la partición de modelos (p5) sigue como
está, la migración automática no existe y el live USB no se migra.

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

### V0 — Decisiones previas (cortas, pero bloquean)

1. **Política de propiedad en producción.** Hay que decidir qué UID/GID y modo
   recibe cada fichero del rootfs migrado: qué es de root, qué es de
   `demonodojo`, cuáles se pueden ejecutar y qué pasa con `/home` y `/var`.
   Hoy sólo hay `--locked-policy`, que es de demostración: pierde el permiso de
   ejecución y no crea usuarios. Esto sale como un fichero de política
   versionado con tests de que se aplica.
2. **Base de usuarios.** Depende de SEC36, o de un subconjunto mínimo de SEC36
   que baste para una sola persona más root.
3. **En sitio o reinstalando.** Hay dos caminos:
   - **A.** Migrar p3 en sitio, con `--in-place` generalizado a particiones.
   - **B.** Reinstalar en v12 desde el live y restaurar los datos.

   Se recomienda **A** con B de reserva. A conserva todo el sistema y ya tiene
   la recuperación (`--recover`) hecha para imágenes.
4. **Segundo NVMe en la ROG.** Hay que confirmar si la ROG tiene una segunda
   ranura M.2 o si hace falta otra máquina de pruebas para las pasadas de V5.
   El procedimiento físico exige desconectar los discos de producción.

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

### V2 — v12 escribible en el kernel (todavía tras una feature)

Lo que tiene que hacer y cómo se acepta:

- **Mutaciones generales de inodo:** create, unlink, rename (incluido el
  reemplazo), mkdir y rmdir, symlink, link, truncate, chmod y chown. Todas
  autorizadas por DAC y con commit CoW atómico.
- **Durabilidad:** flush/FUA de NVMe y de virtio en el orden correcto. Para
  aceptarlo, se inyecta un corte en cada escritura y cada flush, en QEMU y
  sobre las dos ranuras de superbloque, y después del corte el volumen monta
  coherente.
- **Feature nueva `v12-root`,** desactivada por defecto. Sustituye a
  `v12-test-root` en el camino real y sigue sin abrir la raíz antigua.
- **Fsck y verificador v12:** el kernel y la herramienta de host coinciden
  inodo a inodo después de las pruebas de estrés.

### V3 — La distribución entera sobre v12, en QEMU

1. `migrate` con la política de V0 convierte el rootfs que genera `cargo xtask`.
2. Se añade `cargo xtask test --v12-root`, o un modo equivalente. Corre **todos
   los shards** de la suite normal sobre la raíz migrada, con el mismo listón
   que hoy: sólo se admite `voz` como inestable conocido.
3. Hay que pasar las pruebas de escritorio (WM, soso-web), `ask` con GPU
   desactivada, compilar en el guest (cargo) y SSH con la clave de pruebas.
4. Se compara el rendimiento de disco con v11 usando el TSC, no el PIT ni tok/s.

Se acepta cuando la suite queda verde en v12 dos veces seguidas y en v11 sigue
verde.

### V4 — Instalador, redimensionado, OTA y rescate

Es la fase con más trampas, porque el disco instalado lo tocan muchos
componentes.

- **Migración de particiones.** `--in-place` y `--recover` aceptan una
  partición GPT dada por número sobre un disco desmontado, desde el live o desde
  Linux. Comprueban el GUID de tipo y los límites de la partición. Se prueba en
  QEMU con la imagen de `test-install`.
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
- **`test-update` sobre v12.** Corre todas las fases, también la de vuelta
  atrás, y una fase nueva: «OTA a una release anterior a N rechazada».
- **Instalador y redimensionado.** Hay que decidir si `soso-install` crea v12
  directamente, que es el camino B, o se queda en v11 y migra luego. También
  hay que auditar `gptdisk` y el redimensionado con una p3 en v12, y que
  `test-install` cubra los dos formatos.
- **Copia de seguridad.** soso no monta USB de datos, así que la copia de p3 se
  hace **por SSH al host** (`dd` de la partición desmontada desde el live, o
  desde Linux) con SHA-256 a los dos lados. Hay que documentar cuánto ocupa, que
  pueden ser hasta 64 GiB.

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
   copia.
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
