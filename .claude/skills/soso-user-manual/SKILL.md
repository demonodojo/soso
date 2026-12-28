---
name: soso-user-manual
description: >-
  Maintain MANUAL-USUARIO.md with soso end-user documentation. Use when adding
  or changing user-visible commands, SSH access, shell behavior, filesystem
  layout, or when the user asks for user-facing docs or a manual update.
---

# soso — Manual de usuario

Documentación para **usuarios finales** (no desarrolladores). Lenguaje claro en **español**.

## Relación con planes y subplanes

Cuando una actualización del manual pertenece a un plan, seguir
[Identificación y seguimiento de planes](../soso-architecture/references/planes.md)
y enlazar la entrega con su ID. Documentar como disponible solo el comando o
comportamiento implementado y comprobado; los comandos propuestos de una ficha
pendiente permanecen en el plan. Registrar el cierre documental sin cerrar la
implementación ni las pruebas que falten. El seguimiento del desarrollo vive
en el plan, su catálogo y sus informes, no en el manual de usuario.

## Archivo canónico

- **Ruta:** [`MANUAL-USUARIO.md`](../../../MANUAL-USUARIO.md) (raíz del repo)
- **No duplicar** en README ni en otras skills: enlazar a este fichero.
- **Desarrollo / operativa:** [`docs/GUIA-OPERATIVA.md`](../../../docs/GUIA-OPERATIVA.md)
- **Estado, versión, límites OTA:** [`docs/ESTADO.md`](../../../docs/ESTADO.md)

## Cuándo actualizar (obligatorio)

Actualiza `MANUAL-USUARIO.md` en la **misma tarea** que cambia la funcionalidad visible:

| Cambio en código | Acción en el manual |
|------------------|---------------------|
| Nuevo comando en `/bin` o builtin de sosh | Documentar con sintaxis y ejemplos |
| Cambio de puertos, SSH o auth | Actualizar sección de acceso |
| Nuevo fichero en rootfs visible al usuario | Actualizar estructura del disco |
| Cambio de cwd, rutas relativas o redirecciones | Actualizar sosh y ejemplos |
| Modelos LLM o `soso-llm` | Sección `/models`, planificador/streaming, conversión GGUF |
| OTA / kernel / ESP | `SOSOKRN.MET`, límites rootfs, reflasheo live antiguo |
| Etapa de `/loop` que cambie strings o UX de `soso-llm` | Actualizar en **esa misma etapa** (no aplazar) |
| Solo refactor interno sin cambio de UX | No tocar el manual |
| Cambio solo de kernel-shell de depuración | Solo si afecta comandos que el usuario final usa |

## Workflow

1. **Identificar** qué ve o usa el usuario: sosh, SSH, comandos de `/bin`, mensajes (motd).
2. **Editar** la sección correspondiente del manual; no incluir detalle de implementación (syscalls, structs del kernel, etc.).
3. **Verificar** que los ejemplos de terminal coinciden con el comportamiento real en QEMU.
4. **Revisar** el resumen rápido al final si añades comandos nuevos.

## Estilo

- Segunda persona o imperativo («Ejecuta», «Conecta»).
- Tablas para comandos, puertos y opciones de `cargo xtask`.
- Bloques de código con comandos completos (sin `...`).
- Sin jerga de desarrollo (CoW, ring 3, sunset, etc.) salvo en la introducción breve.
- Mencionar limitaciones conocidas cuando afecten al usuario (monousuario, etc.).
- Flash/install desde Linux: **`cargo xtask flash-usb-live` / `install-disk`** (sudo solo para el disco), nunca `sudo cargo`.

## Comandos documentados hoy

Referencia rápida — ampliar el manual si cambian:

- **Panorama:** tabla «¿Qué incluye soso?» al inicio (sosh, ask, voz, web, install, update, …)
- **`ask`:** modelo residente en `soso-llm askd` (`127.0.0.1:7420`); persiste entre SSH
- **`voz` / `soso-voz`:** dictado vía `vozd` (`127.0.0.1:7421`); F4 push-to-talk; `/etc/voz.conf`
- **`soso-web`:** HTTPS o `--local`; `--grafico` con framebuffer
- **`soso-update`:** `estado`, `comprobar`, `aplicar`, `revertir`; `/etc/actualiza.conf`, `/etc/soso-release`; kernel con backup `SOSOKRN.BIN` + meta `SOSOKRN.MET`; rootfs sin rollback automático (`/etc/actualiza.estado` para reintentar)
- **`soso-install`:** sin args elige disco; `list`, `<id|nombre> --yes`, `--borrar-modelos`, `status`; instala v12 y conserva modelos y WiFi; buzón `SOSOBOOT.TXT`
- **`soso-hf`:** `search`, `list`, `pull` (modelos en `/models/` desde el guest)
- **Arranque:** QEMU `cargo xtask run`; live `flash-usb-live`; salida `Ctrl-A X`
- **Log USB live:** usuario `cargo xtask sosolog` / `--drv`; el agente monta p1 con `udisksctl` (skill **soso-live**), no `sudo cargo`
- **SSH:** `ssh -tt -i target/soso_test_key -p 2222 soso@localhost` (QEMU); puerto 22 en placa
- **Shell:** sosh (`help`, `exit`, `cd`, `pwd`, `wifi`, `ask`, `voz`, pipes, redirecciones, `;`/`&&`/`||`, `2>&1`, comodines en el último componente). Rechaza `&` y `$` con un mensaje. Ctrl-D en línea vacía = `exit`; en `cat`/`grep`/`hexdump` sobre la consola = fin de entrada. Guion: `sosh ruta.sh` (sin shebang). WiFi: `wifi scan|status|setup|connect …`; sin credenciales en live, asistente al arrancar sosh
- **Coreutils:** `uname`, `ls`, `cat`, `echo`, `mkdir`, `rm`, `hexdump`, `grep`, `ip`, `ps`, `ping`, `halt`, `reboot`, `notifybug`. `uname` muestra versión, kernel, CPUs, tiempo encendido, memoria, disco, arranque y red (`-a` es lo mismo). `rm [-r|-R|--recursive] <ruta>...` borra ficheros y directorios vacíos; con `-r` también el contenido, de dentro hacia fuera. No borra `/` ni una ruta que sea la raíz (`rm -r ..`). El `rm` de la kernel-shell no es recursivo. `cat`/`grep`/`hexdump` leen stdin sin argumentos (`log | grep askd`); `-` sigue valiendo. `grep` es subcadena (0/1/2), con `-i/-n/-l/-r/-F/-m`, `--include`/`--exclude` y `-a` para binarios. **`notifybug`**: issue en GitHub con colas de `/var/log` (`/etc/notifybug.conf`, `--ver`)
- **LLM:** `soso-llm run …`; modelos en `/models/`; live escala modelo según tamaño del stick
- **Red:** `ip` (IPv4); `ping` (ICMP); echo TCP `nc localhost 7777`; live: Realtek 8168 o WiFi AX211/AX200
- **Sal (paquete opcional):** `sal build fuente.sal -o programa`, `sal run fuente.sal -- argumentos`, `sal-contar archivo`; uso en el manual y construcción/estado en `docs/PLAN-SAL.md`.

## Skills compartidas

El directorio real es `.claude/skills/`; `.cursor/skills` y `.agents/skills` son
**enlaces simbólicos** a él. Se edita una vez y vale para los tres.

| Skill | Cuándo |
|-------|--------|
| `soso-dev` | build, QEMU, `check`, tests, `sosolog`, hw-matrix |
| `soso-architecture` | kernel, FS, syscalls, LLM |
| `soso-gpu` | nouveau/GSP, VFIO |
| `soso-wifi` | iwlwifi, `SOSOWIFI.TXT` |
| `soso-live` | USB live, ESP, install, OTA (`SOSOKRN.MET`) |
