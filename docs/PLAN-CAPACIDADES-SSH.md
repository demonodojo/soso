# Plan: «sudo de capacidades» para sesiones SSH (propuesta)

Estado: diseño aceptado, en implementación (2026-12-22). Decisiones: política
**compilada en el kernel** (opción A) y **petición explícita + auditoría**, sin
confirmación interactiva. Relacionado: SEC35/SEC36 en
`container-security-roadmap.md`, bloqueo de A2 en `PLAN-SOSOFS-V12-ROG.md`.

## Problema

Sobre una raíz v12, el kernel crea las sesiones SSH con
`Credentials::ordinary(0,0)`: uid 0 sin ninguna capacidad. Es deliberado
(«UID 0 no implica permiso raw ni administración del host»). Pero deja sin
camino legítimo a cualquier operación administrativa lanzada por SSH. El
primer caso real es `soso-update`, que necesita `SystemUpdate` para leer y
escribir las ranuras OTA (`SOSOTXN.BIN`, `SOSONXT.*`). Por eso el ciclo
A2 no puede pasar.

No se quiere volver a dar todas las capacidades a SSH. SEC36 pide
«operaciones privilegiadas acotadas y auditadas; ningún sudo general
todopoderoso por defecto».

## Principio: el ancla de confianza no la puede reescribir la sesión

En sosofs, uid 0 no tiene bypass (`permits()` no hace excepción con root),
pero es dueño de todo lo que es de root: **una sesión SSH puede escribir en
`/etc`, `/bin` y `/lib`**. Por tanto, ninguna política que viva en la raíz
puede autorizar a la propia sesión. Ni un `/etc/sudoers`, ni una lista de
digests en `/etc`: la sesión se la reescribiría y la aprovecharía en el
siguiente arranque. El ancla tiene que estar donde la sesión no llega.

## Mecanismo propuesto

1. **Petición explícita:** un builtin o programa `capa` (nombre provisional):
   `capa SystemUpdate -- /bin/soso-update aplicar --local /tmp/r`.
   Llega al kernel como un spawn que pide un conjunto de capacidades.
   Ninguna capacidad se obtiene sin pedirla.
2. **Decisión en el kernel**, por cada petición:
   - el llamante es una sesión SSH autenticada de la raíz candidata, sin
     contenedor, o un descendiente directo suyo;
   - el **snapshot ELF exacto** que se va a ejecutar tiene un digest que la
     política autoriza para esas capacidades. Se reutiliza la verificación
     que ya existe para `soso-wm`: la ruta, uid 0 o el nombre no bastan, no
     hay intérprete y las DSO se verifican;
   - se piden sólo capacidades permitidas para ese binario, y nunca
     `SecurityAdmin`.
3. **Concesión mínima:** `Credentials::delegate` ya hace lo que falta:
   sustituye en lugar de acumular, no es heredable y no incluye
   `SecurityAdmin`. Los hijos del binario elevado no heredan nada.
4. **Auditoría:** cada concesión y cada denegación queda en
   `SECURITY_AUDIT` (hoy sólo registra denegaciones), con el pid, el digest
   y la máscara.

## Dónde vive la política (el ancla): elegida A

| Opción | Cómo se cambia | Pros | Contras |
|---|---|---|---|
| **A. Compilada en el kernel** | Nuevo kernel (vía OTA o instalación) | Lo más simple; es el patrón de `soso-wm` | Ata cada binario elevado a su kernel. Hoy `soso-update` se actualiza aparte por el catálogo |
| **B. En la ESP, leída en el arranque** | Sólo con acceso físico o con la propia OTA | Se puede cambiar sin recompilar; la sesión no puede escribir la ESP | Hay que definir el formato y la integridad, y la ESP no está firmada |
| **C. Ligada a la release certificada** | Con cada release (pareja kernel+rootfs) | Los binarios elevados se actualizan con la OTA de forma coherente | Depende de que la identidad de la release esté autenticada de verdad. Hoy el digest se obtiene del API de GitHub, no de una firma |
| **D. Segundo factor por petición** | La sesión firma la petición con una clave de administración que no está en la máquina | Ni siquiera un root comprometido se eleva solo | Lo más complejo: protocolo, agente SSH y una clave pública que también necesita ancla (A o B) |

Propuesta: empezar por **A** con una tabla mínima (`soso-update` →
`SystemUpdate`), que desbloquea A2 y reutiliza piezas existentes. Dejar el
formato preparado para pasar a **B** o **C** cuando las releases vayan
firmadas. **D** queda como endurecimiento posterior.

## Uso en A2

La prueba ejecutaría `capa SystemUpdate -- /bin/soso-update …` por SSH. El
kernel de prueba sigue limitando cada escritura A2 a su feature y al disco
fixture. La OTA de producción sigue deshabilitada mientras el plan no diga
lo contrario.

## Fases

1. **K1:** syscall o variante de spawn con capacidades pedidas; verificación
   de política y de snapshot ELF; concesión no heredable; auditoría de
   concesiones. Tests host de `Credentials` y de la tabla de política.
2. **K2:** el comando `capa` en userspace (sosh o binario aparte) y
   documentación en `MANUAL-USUARIO.md`.
3. **K3:** pruebas QEMU: concesión válida; rechazo por digest distinto, por
   capacidad no permitida, por pedir `SecurityAdmin` y por contenedor;
   ausencia de herencia en los hijos; registro en la auditoría.
4. **K4:** A2 usa `capa` para `comprobar` y `aplicar`; se repite
   `test-install-v12-a2`.

## Estado de implementación (2026-12-22)

- **K1 hecha:** `SYS_CAP_REQUEST` (141, aditiva, sin subir `ABI_VERSION`);
  `kernel/src/task/elevacion.rs` con la tabla compilada (el digest de
  `rootfs/bin/soso-update` lo fija xtask en `SOSO_CAPA_SOSO_UPDATE_SHA256`);
  la petición se consume en el siguiente spawn del mismo proceso, bajo
  `PROCS`, y se concede con `Credentials::delegate`, que no es heredable.
  Si se deniega, el spawn falla. Se auditan concesiones (errno 0) y
  denegaciones.
- **K2 hecha:** `/bin/capa` (coreutils), `soso_abi::cap_mascara` con tests de
  host, y la entrada en `MANUAL-USUARIO.md`.
- **K3 parcial:** el ciclo A2 comprueba en QEMU que la sesión SSH sin
  `capa` sigue rechazada, y que `capa` deniega un binario fuera de la
  política y `SecurityAdmin`. Faltan pruebas propias de contenedor, de no
  herencia y de lectura de la auditoría.
- **K4 hecha:** A2 pasa sus `comprobar`/`aplicar` por `capa` y
  `test-install-v12-a2` termina en local con KVM, incluidos los ciclos
  reales `confirm` y `rollback`. Los fallos que estaban ocultos tras el
  bloqueo de permisos se detallan en `PLAN-SOSOFS-V12-ROG.md`.
- **GPU (2026-12-23):** entradas para `soso-llm` y `soso-comp`. Pedir lo que el
  hijo hereda de todos modos (raíz v11) no es una elevación y no se consulta la
  política. La petición se gasta en el spawn siguiente aunque falle; antes, si el
  binario no existía, se la quedaba la orden posterior.
- **Modelos, audio y apagado (2026-12-24):** entradas para `soso-hf`
  (`ModelStore`), `soso-voz` (`Audio`, `Gpu`), `halt` y `reboot` (`Shutdown`).
  La shell pide `Shutdown` sólo al lanzar esos dos. `SystemUpdate`,
  `ModelStore` y `Shutdown` se deniegan si quien pide no es uid 0.
- **Firma (2026-12-24):** atar `soso-update` a su kernel por digest impedía
  arreglarlo por el catálogo. Ahora el kernel lo admite por digest o por firma
  (`crates/soso-firma`: Ed25519 y ML-DSA-65, valen sólo las dos juntas), con
  nombre, capacidades y versión dentro de lo firmado, y nunca más de lo que
  `FIRMADOS` permite. Las claves públicas van compiladas en el kernel; quien
  pudiera instalar cualquier kernel podría cambiarlas, así que `arm_a2` exige
  que el siguiente también venga firmado y sea de la versión anunciada. No
  protege de quien tenga la máquina delante: eso es Secure Boot.
- **Contenedores (2026-12-25):** entrada para `socker` (`ContainerAdmin`, sólo
  uid 0), únicamente en kernels con `v12-containers`. La shell lo pide al
  lanzarlo; si se deniega, lo lanza sin él para que `ls` y `logs` sirvan.
- **Excepción para PID 1:** init tampoco tiene capacidades en v12, y es quien
  acredita la prueba. En la build `v12-test-ota-guest-write` se le admite
  únicamente `SYS_TXN_CONFIRM` (sin argumentos), en vez de darle
  `SystemUpdate`, que además permitiría escribir la ESP y armar.
  **Decidido (2026-12-22):** en producción se mantiene igual, init sólo puede
  pedir la confirmación. Aún no está implementado fuera de la build de prueba:
  al activar la OTA nativa habrá que abrir la excepción
  (`pid1_trial_confirmation`) y sustituir la exigencia del disco fixture de
  QEMU por comprobaciones válidas en un disco real, no sólo quitarla.

## Preguntas abiertas

- Ancla A/B/C/D (arriba).
- ¿`capa` como builtin de sosh o como binario? Un binario puede verificarse
  por digest, pero no es necesario: quien decide es el kernel.
- ¿Hace falta confirmación interactiva (escribir algo) además de pedirlo
  explícitamente, o basta con la petición explícita más la auditoría?
