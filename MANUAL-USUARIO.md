# Manual de usuario — soso

**soso** es un sistema operativo propio para x86_64: kernel en Rust, disco con
filesystem copy-on-write (sosofs), modelos de lenguaje en un segundo disco
(sosomfs), red real (ethernet, WiFi, SSH), reconocimiento de voz, un navegador
mínimo, instalación en NVMe y actualizaciones por red. Es **monousuario**: una
hasta **4 sesiones SSH simultáneas**, sin permisos ni cuentas múltiples.

Puedes usarlo en **QEMU** (desarrollo), en un **pendrive live** en hardware real
o **instalado en un disco NVMe** junto a Linux (dual-boot UEFI).

Este manual describe cómo arrancar el sistema, conectarte y usar la shell y los
comandos disponibles. Para compilar el proyecto desde el código fuente, consulta
el [`README.md`](README.md) (en inglés). Guía operativa de desarrollo:
[`docs/GUIA-OPERATIVA.md`](docs/GUIA-OPERATIVA.md). Estado y límites de soporte:
[`docs/ESTADO.md`](docs/ESTADO.md).

---

## ¿Qué incluye soso?

| Área | Comandos / programas | Para qué sirve |
|------|----------------------|----------------|
| Shell | **sosh** | Consola con pipes, redirecciones, WiFi, `ask`, `voz` |
| LLM | **ask**, **soso-llm** | Preguntar al modelo; inferencia directa o modo interactivo |
| Modelos | **soso-hf**, **ask-modelo** | Descargar GGUF desde Hugging Face; elegir modelo por defecto |
| Voz | **voz**, **soso-voz** | Dictado por micrófono o fichero WAV (Whisper) |
| Web | **soso-web** | Leer páginas HTTPS o HTML local (consola o pantalla gráfica) |
| Instalación | **soso-install** | Instalar soso en un disco NVMe desde el live, sin Linux |
| Actualización | **soso-update** | Bajar e instalar releases nuevas (programas + kernel) |
| Paquetes | **soso-pkg** | Instalar, actualizar y borrar aplicaciones en `/var/paquetes` (aparte del OTA) |
| Contenedores | **socker** | Lanzar programas con su propio árbol de ficheros como `/`, al estilo de Docker |
| Desarrollo | **soso-ed**, **soso-forja** | Editar fuentes en `/src/soso`; bucle remoto o plan local (`docs/SELF-HOSTING.md`) |
| Programación | **sal**, **sal-contar** (paquete opcional) | Compilar utilidades Sal sin red; contar bytes y saltos de línea |
| Utilidades | **cp**, **mv**, **grep**, **diff**, **find**, **wc**, **head**, **tail**, **stat** | Coreutils mínimas para editar y depurar en el guest |
| Red | **ip**, **ping**, **dns**, **wifi** (builtin) | Ver la IPv4; comprobar alcance ICMP; resolver un nombre; escanear y conectar redes WiFi Intel en placa real |
| Sistema | **uname**, **ps**, **halt**, **reboot**, **exit** | Versión y estado del equipo; ver procesos; apagar, reiniciar o salir de la shell |
| Diagnóstico | **notifybug**, **sosolog** (builtin) | En instalación: abrir una issue en GitHub con `/var/log`; en live: volcar log a `SOSOLOG.TXT` |

Al arrancar verás una línea como `soso 0.2.2 (6641119fd)` — versión del kernel
y build. `uname` muestra la versión del disco, el kernel en marcha y un
resumen del equipo. La versión también está en `/etc/soso-release`
(`soso-update estado` la muestra junto al estado del buzón de actualización).

---

## Requisitos

En la máquina anfitriona (Linux) necesitas:

| Herramienta | Para qué sirve |
|---|---|
| **rustup** | Compilar el kernel y el userspace (nightly fijado en `rust-toolchain.toml`) |
| **qemu-system-x86_64** | Emular la máquina (`sudo apt install qemu-system-x86`) |
| **OpenSSH client** | Conectarte por SSH (`ssh`) |
| **ssh-keygen** | Generar claves ed25519 (normalmente incluido con OpenSSH) |

---

## Arrancar soso

### En QEMU (desarrollo)

Desde el directorio del proyecto en Linux:

```sh
cargo xtask run
```

Este comando compila el kernel, genera la imagen del disco con el contenido de
`rootfs/`, y lanza QEMU. La consola del sistema aparece en la misma terminal.

### En hardware real (pendrive live)

1. Genera y graba el live USB (desde el repo, en Linux):

   ```sh
   cargo xtask flash-usb-live /dev/sdX --yes
   ```

   Sustituye `/dev/sdX` por tu pendrive (¡comprueba bien el dispositivo!).
   El empaquetado incluye `qwen27-iq3` (Qwen3.6-27B). Hace falta un pendrive de 32 GB o más.

2. Arranca la máquina desde el USB (menú UEFI / F12).

3. Espera el prompt `$` de **sosh** en pantalla o conéctate por SSH si hay red
   (DHCP en ethernet Realtek o WiFi Intel; ver [Red en hardware real](#2b-red-en-hardware-real-ethernet-realtek-y-wifi-intel)).

Para **instalar** soso en un NVMe del equipo, sigue la sección
[Instalar soso en un disco](#instalar-soso-en-un-disco-dual-boot-uefi). Para
**actualizar** una instalación existente, [soso-update](#soso-update--actualizar-soso-instalado).

Comandos relacionados (desarrollo en el repo):

| Comando | Descripción |
|---|---|
| `cargo xtask build` | Solo compila; genera `target/soso-bios.img` |
| `cargo xtask run` | Compila y arranca en QEMU |
| `cargo xtask gdb` | Arranca congelado en el boot; conectar con `gdb -ex 'target remote :1234'` |
| `cargo xtask test` | Batería automática de integración (FS, boot, TCP, SSH, apagado) |

**Salir de QEMU:** `Ctrl-A` seguido de `X`.

Al arrancar, el proceso `init` (PID 1) lanza automáticamente la shell de usuario
**sosh**. Verás el prompt `$` y el mensaje de bienvenida.

---

## Formas de acceso

soso ofrece tres interfaces:

### 1. Consola serie (terminal de QEMU)

Es la forma más directa. Al ejecutar `cargo xtask run`, interactúas con sosh en
la misma terminal donde corre QEMU.

En **placa real** (live USB, sin adaptador serie), la consola es el **framebuffer**
de la pantalla: el teclado integrado o USB alimenta la shell directamente.
Durante el arranque la pantalla muestra la versión, los marcadores `boot:` y el
resultado (IP, WiFi, GPU); el detalle de drivers, red y GPU va al log del kernel
(`dmesg`, `/var/log/kernel.log`, y en live también `SOSOLOG.TXT` si hay puerto
serie o tras persistir el log).

#### Teclado y UTF-8 en consola física

El mapa de teclado por defecto es **español (ISO-105)**: `ñ`, `ç`, `¡`, `¿`, tildes
con teclas muertas (`´` + vocal → `á`, etc.) y **AltGr** para `@`, `#`, `€`, `|`, `{`, `}`…

La consola gráfica decodifica **UTF-8** y pinta un carácter por celda (incluidos
acentos y `€`). El eco de **sosh** y el REPL de `ask` también aceptan UTF-8 en
entrada.

Si usas un teclado americano o QEMU con layout US, cambia en la kernel-shell
(`soso>`):

```
kbd us
```

Para volver al mapa español:

```
kbd es
```

Por SSH el terminal del anfitrión pinta los caracteres; el mapa del kernel solo
afecta al teclado conectado a la máquina soso.

### 2. SSH (acceso remoto cifrado)

Con soso en marcha, abre **otra terminal** en el anfitrión:

```sh
ssh -tt -i target/soso_test_key -p 2222 soso@localhost
```

- **Puerto:** 2222 (redirigido al puerto 22 interno de soso).
- **Usuario:** `soso` (el nombre es convencional; la autenticación es solo por clave).
- **Cifrado:** SSH-2 con intercambio híbrido post-cuántico `mlkem768x25519-sha256`
  (ML-KEM-768 + X25519), firmas de host `ssh-mldsa-65` y `ssh-ed25519`, y
  cifrado de canal chacha20-poly1305. Los clientes OpenSSH recientes lo negocian
  por defecto; ed25519 sigue disponible para login (`/etc/authorized_key`).

Al conectar verás el mensaje del día (`/etc/motd`) y luego la misma shell **sosh**
que en la consola serie. Para **cerrar la sesión** usa `exit` o cierra la terminal
del cliente; el sistema admite **hasta 4 sesiones SSH a la vez**. Con `ssh -tt`, **Ctrl-C** durante
un comando interrumpe ese comando (como en la consola serie), no cierra la sesión.

**Una orden suelta**, sin abrir la shell, como en cualquier servidor SSH:

```sh
ssh -i target/soso_test_key -p 2222 soso@localhost 'ls /bin; uname'
ssh -i target/soso_test_key -p 2222 soso@localhost cat /etc/motd > motd.txt
printf 'a\nb\n' | ssh -i target/soso_test_key -p 2222 soso@localhost wc -l
```

La orden la ejecuta `sosh -c`, así que vale lo mismo que en la shell (`;`, `&&`,
`|`, redirecciones). `ssh` sale con el código de la orden. Sin `-t` la salida
llega tal cual —sirve para copiar ficheros con `cat` a un fichero local— y lo
que mandes por la entrada estándar le llega a la orden hasta que el cliente la
cierre. Con `-t` es un terminal: Ctrl-C interrumpe la orden.

**Copiar ficheros con `scp` y `sftp`.** soso tiene el subsistema SFTP
(`/bin/sftp-server`), que es lo que usan `sftp` y el `scp` de OpenSSH 9 o
posterior:

```sh
scp -i target/soso_test_key -P 2222 modelo.gguf soso@localhost:/tmp/
scp -i target/soso_test_key -P 2222 soso@localhost:/etc/motd .
sftp -i target/soso_test_key -P 2222 soso@localhost
```

En `sftp` funcionan `ls`, `cd`, `put`, `get`, `mkdir`, `rm`, `rmdir` y
`rename`. Tres límites que vienen del sistema de ficheros de soso:

- Un fichero que se escribe se publica al cerrarlo, de una vez y entero, y se
  escribe seguido: no se puede escribir a saltos ni volver atrás en él.
- No hay permisos, dueños ni enlaces: `ls -l` muestra siempre `rw-r--r--`
  para los ficheros y `rwxr-xr-x` para los directorios, y `chmod`/`chown`
  no hacen nada.
- `scp -O` (el protocolo antiguo, anterior a SFTP) no está.

**Clave de acceso:** al construir la imagen, se inyecta una clave pública ed25519 en
`/etc/authorized_key` del disco:

- Si existe `~/.ssh/id_ed25519.pub`, se usa esa clave.
- Si no, se genera un par de prueba en `target/soso_test_key` (y su `.pub`).

Para usar tu propia clave SSH, asegúrate de tener `~/.ssh/id_ed25519.pub` antes de
compilar, o regenera la imagen con `cargo xtask mkfs`.

> **Nota:** la primera conexión puede avisar de una host key desconocida. La host key
> del servidor se guardan en `/etc/ssh_host_key` (ed25519) y `/etc/ssh_host_mldsa`
> (ML-DSA-65) dentro del disco y persisten entre reconstrucciones de la imagen si
> no borras el disco de datos. Las claves autorizadas van crudas y una detrás de
> otra, hasta 8 de cada tipo: `/etc/authorized_key` (ed25519, 32 bytes cada una) y
> `/etc/authorized_mldsa` (ML-DSA-65, 1952 bytes). Se leen al arrancar; para
> añadir una, `ssh --autorizar` (abajo).

**Entrar en otra máquina desde soso.** `ssh` es también una orden de soso:

```sh
ssh --crear-clave                    # una vez: la identidad de esta máquina
ssh ana@192.168.1.20                 # una shell
ssh -p 2222 ana@servidor 'ls /tmp'   # una orden; sale con su código
cat datos | ssh ana@servidor 'wc -c'
```

Entre dos soso todo es postcuántico: el intercambio de claves, la firma del
servidor (`ssh-mldsa-65`) y la tuya. Con un OpenSSH se usa lo mejor que los dos
entiendan, normalmente intercambio híbrido con ML-KEM y claves `ssh-ed25519`.

- **Tu clave.** `--crear-clave` guarda la secreta en `/etc/ssh_id` y las dos
  públicas en `/etc/ssh_id.pub`; `--ver-clave` las vuelve a enseñar. Lleva el
  `.pub` a la otra máquina. Si es un soso, `ssh --autorizar FICHERO` y reiniciar;
  si no, la línea `ssh-ed25519` va en su `~/.ssh/authorized_keys`. Sin clave
  autorizada pide contraseña, si el servidor la admite (soso no).
- **La clave del otro.** La primera vez enseña su huella y pregunta si es la
  suya; la apunta en `/etc/ssh_conocidos`. Si un día es otra, no entra. Cuando
  sepas por qué ha cambiado, `ssh --olvidar MAQUINA -p PUERTO`. En un guion,
  donde no hay quien conteste, `--aceptar-nueva` acepta una desconocida, nunca
  una que haya cambiado.
- **Dentro de una shell remota**, Ctrl-C y compañía son para el otro lado. Si se
  queda muda, `~.` al principio de una línea la corta.
- `-t` y `-T` fuerzan o quitan la terminal; `-i` usa otra identidad; `-v` dice con
  qué claves se ha entrado. Si falla la conexión y no la orden, sale con 255.

No hay reenvío de puertos, agente de claves ni `~/.ssh/config`. Las claves
secretas de OpenSSH no sirven aquí: cada soso tiene la suya.

### 2b. Red en hardware real (ethernet Realtek y WiFi Intel)

El **USB live** incluye ethernet **Realtek RTL8111/8168** (`rtl8169`, el mismo
chip que Linux cubre con `r8169`) y WiFi **Intel AX211** (`8086:7f70`) y
**AX200** (`8086:2723`) vía `iwlwifi`.
Enchufa un cable en el RJ45 o configura WiFi; tras DHCP, SSH escucha en el
**puerto 22** (no 2222 — ese es solo QEMU).

**Configuración WiFi** (elige una):

1. **Asistente al arrancar sosh** (USB live sin credenciales guardadas):

   Si no hay IPv4 (ni cable con DHCP) y el WiFi Intel está vivo pero sin enlace
   autorizado, **sosh** escanea, lista las redes numeradas y te pide:

   - el **número** de la red (Enter = omitir y seguir sin WiFi);
   - la **contraseña** si la red es WPA (no se muestra mientras escribes).

   Tras conectar, guarda SSID y clave como en un `wifi connect` manual. Puedes
   repetir el mismo flujo cuando quieras con **`wifi setup`**.

2. **Desde sosh a mano** (scan, estado o SSID en la línea de comandos):

```sh
wifi scan
wifi status
wifi setup                    # mismo asistente que al arrancar
wifi connect MiRed            # pide la contraseña sin eco (Enter = abierta)
wifi connect MiRed MiClaveWPA2  # aviso: la clave en la línea queda en el log
```

Si la conexión termina bien, soso guarda el SSID y la clave (red abierta: solo el SSID) en `SOSOWIFI.TXT` de la ESP (USB live) y en `/etc/wifi.conf`. El siguiente arranque conecta solo y pide DHCP; no hace falta volver a escribir la clave.

En el **USB live**, si `SOSOWIFI.TXT` existe pero está vacío o sin `ssid=`, el
kernel **no** usa un SSID de demostración de la imagen: o editas la ESP, o dejas
que sosh te pida la red al arrancar.

Tras autorizar el enlace, soso pide DHCP. SSH queda en el **puerto 22**.

`wifi status` distingue dos cosas que no son lo mismo:

- `asociada=true` — el enlace 802.11 está hecho.
- `autorizada=true` — además hay claves: en red abierta se da con la
  asociación, y en WPA2 sólo cuando termina el 4-way. **DHCP no arranca hasta
  aquí**, porque una red protegida a medias no transporta nada.

Si se queda en `asociada=true autorizada=false`, el fallo está en el 4-way y el
log dice dónde: `wifi-wpa: EAPOL descartada (…)` con el motivo (MIC incorrecto
suele ser la clave equivocada), o `wifi-wpa: timeout del 4-way`.

`wifi scan` marca cada red como `abierta` o `WPA` según lo que anuncia su
beacon (bit Privacy y RSN), y `wifi connect` sin clave se niega a entrar en una
red protegida: si la red pide WPA2, hay que darle la clave. Cuando el scan no
devuelve nada, el motivo se dice en claro y no todos son un error:

| Mensaje | Qué significa |
|---|---|
| `wifi: ninguna red` | El scan terminó bien y no había nada a la escucha |
| `wifi: scan sin fin (timeout)` | El firmware no cerró el scan |
| `wifi: scan abortado` | El firmware lo cortó |
| `wifi: sin canales escaneables` | El perfil regulatorio no deja ninguno |
| `wifi: sin perfil regulatorio (MCC); solo scan pasivo` | Sin regdominio no se emiten probes; solo se escucha |
| `wifi: resultado parcial` | Hay redes, pero el scan no acabó bien |

3. **En el pendrive, antes de arrancar:** edita `SOSOWIFI.TXT` en la ESP (partición 1
   FAT). El kernel se conecta solo al boot. No hace falta regenerar la imagen.
   Un `wifi connect` o el asistente al arrancar también lo actualiza.
4. **En rootfs:** `/etc/wifi.conf` (plantilla comentada en la imagen; un `wifi connect`
   correcto lo rellena).

```ini
ssid=MiRed
psk=MiClaveWPA2
```

**Varias redes:** cada línea `ssid=` abre una red nueva y el `psk=` que la sigue es suya (hasta **4**; las repetidas se ignoran):

```ini
ssid=Casa
psk=ClaveDeCasa
ssid=Oficina
psk=ClaveDeOficina
ssid=CafeAbierto
```

Al arrancar, soso escanea y prueba las redes guardadas en el orden en que aparecen en el scan; si ninguna se ve, intenta la primera de la lista. Cada `wifi connect` correcto sube esa red al primer puesto y descarta la más antigua si hay más de 4. `SOSOWIFI.TXT` y `/etc/wifi.conf` usan el mismo formato.

Firmware en `/lib/firmware/iwlwifi-so-a0-gf-a0-89.ucode` y `.pnvm` (AX211),
o `iwlwifi-cc-a0-77.ucode` (AX200, sin pnvm).

**SSH en placa** (IP de `ip`, o del log `net: dhcp …`):

```sh
ssh -i target/soso_test_key soso@<ip>
```

**Consola de emergencia (kernel-shell):**

```text
ip                 # IPv4, origen y DNS (o por qué no hay)
ip estatica 192.168.1.50/24 gw 192.168.1.1   # dirección fija (/etc/red.conf)
ip dhcp            # volver a DHCP
ping 192.168.68.1  # eco ICMP (opcional: `ping <host> n`)
wifi scan          # listar redes
wifi status        # estado del driver
wifi setup         # elegir red y contraseña (interactivo)
wifi connect Red   # red abierta
wifi connect Red clave  # WPA2-PSK
```

**Flashear live:**

```sh
cargo xtask flash-usb-live /dev/sdX --yes
```

**Prueba VFIO** (AX211 passthrough a QEMU):

```sh
sudo ./scripts/l6-wifi-vfio-test.sh
```

El cable con enlace tiene prioridad sobre la WiFi, salvo que elijas WiFi con
`wifi connect` (`ip medio auto` deshace esa elección). En WiFi no hay fallback
`10.0.2.x` (solo lease DHCP real).

### 3. Echo TCP (prueba de red)

Servicio de prueba en el puerto 7 interno (7777 en el anfitrión):

```sh
nc localhost 7777
```

Todo lo que escribas se devuelve tal cual (eco). Útil para comprobar que la red
funciona; no es una shell interactiva. La IP se obtiene por DHCP al arrancar; en
QEMU, si no hay servidor DHCP, se usa `10.0.2.15` como respaldo.

---

## La shell de usuario: sosh

**sosh** es la shell principal de soso. Cada línea que escribes se interpreta como
un comando.

### Prompt

```
$ 
```

### Comportamiento

- **Una línea = un comando, un pipeline o una cadena** (`|`, `;`, `&&`, `||`).
  Redirige con `<`, `>`, `>>`.
- **Guiones:** `sosh /ruta/al/fichero` ejecuta una orden por línea (sin prompt).
  Líneas vacías y las que empiezan por `#` (tras espacios) se ignoran; `exit`
  termina el guion con ese código.
- **Directorio de trabajo (cwd):** cada shell tiene un cwd (inicialmente `/`).
  Las rutas sin `/` inicial son relativas al cwd (p. ej. `echo x > f.txt` en
  `/tmp` crea `/tmp/f.txt` tras `cd /tmp`).
- **Variables de entorno:** `NOMBRE=valor cmd` la pone sólo para ese comando;
  `export NOMBRE=valor` (o `NOMBRE=valor` sola en la línea) la deja en la sesión
  y la heredan los comandos siguientes; `unset NOMBRE` la quita y `env` lista el
  entorno. El servidor de `ask` toma el entorno al arrancar: uno que ya esté en
  marcha no ve los cambios. sosh **no** expande `$NOMBRE` en los argumentos.
- Los comandos sin ruta se buscan en `/bin/`.
- También puedes invocar un ELF por ruta absoluta (por ejemplo `/bin/init test`).

### Editar la línea e histórico

| Tecla | Qué hace |
|---|---|
| **←** / **→** (o Ctrl-B / Ctrl-F) | Mueven el cursor por la línea; lo que escribas se inserta donde esté |
| **↑** / **↓** | Recorren el histórico; al bajar del todo vuelve lo que estabas escribiendo |
| **Inicio** / **Fin** (o Ctrl-A / Ctrl-E) | Al principio o al final de la línea |
| **Retroceso** / **Supr** | Borran el carácter antes del cursor / bajo el cursor |
| Ctrl-U / Ctrl-K | Borran desde el cursor hasta el principio / hasta el final |
| Ctrl-W | Borra la palabra anterior al cursor |
| Ctrl-D | Con la línea vacía cierra la shell; si no, borra bajo el cursor |

El histórico guarda las últimas 500 órdenes en `/var/sosh_historial` y lo
comparten todas las sesiones (consola, SSH y terminales del escritorio): una
orden escrita en una aparece con **↑** en las que se abran después. `history`
lo lista numerado. Si `/var` no se puede escribir, el histórico dura lo que la
sesión.

Mantener pulsada una tecla la repite (tras medio segundo, unas 30 veces por
segundo), también con teclado USB.

Límite: el cursor no salta de fila. En una línea más larga que el ancho del
terminal se puede escribir y borrar al final, pero moverse a la parte que quedó
en la fila de arriba no se pinta bien.
- **Ctrl-C** interrumpe el comando en primer plano (p. ej. un pipeline largo) y
  devuelve el prompt `$`; en la línea vacía muestra `^C` y sigue en sosh.
- **Ctrl-Z** para el comando en primer plano y devuelve el prompt
  (`sosh: [1] detenido  …`). `jobs` lista los trabajos parados, `fg [n]` reanuda
  uno en primer plano y `bg [n]` lo deja corriendo detrás (al terminar, sosh
  avisa con `[n] terminado` antes del siguiente prompt). **Ctrl-\** termina el
  comando en primer plano (SIGQUIT, código 131). A sosh no le afectan ni Ctrl-Z
  ni Ctrl-\.
- **Ctrl-D** en una línea vacía cierra la shell (equivalente a `exit`). En un
  programa que lee la consola (`cat`, `grep`, …) es fin de entrada.
- Si un comando falla, sosh muestra el código de salida; si murió por una
  señal, también su nombre: `[soso-llm salió con código 143 (SIGTERM)]`.

### Pipes y redirecciones

| Operador | Significado |
|---|---|
| `cmd1 \| cmd2` | La salida de `cmd1` es la entrada de `cmd2` |
| `cmd > fichero` | Redirige stdout (fd 1) a `fichero` (lo crea o trunca) |
| `cmd >> fichero` | Añade stdout al final de `fichero` |
| `cmd 2> fichero` | Redirige stderr (fd 2) |
| `cmd 2>&1` | Manda stderr al mismo sitio que stdout (también `1>&2`, `3>&1`, …) |
| `cmd 3> fichero` | Redirige el canal de registro (fd 3); bytes crudos, sin sello del kernel |
| `cmd 3>> fichero` | Añade registros al final |
| `cmd 3>&-` | Desactiva el canal de registro (los `write(3)` fallan silenciosamente con `logln!`) |
| `cmd < fichero` | Lee la entrada desde `fichero` |

`N>&M` se resuelve **después** de abrir el resto, así que `cmd 2>&1 >f` y
`cmd >f 2>&1` hacen lo mismo (en POSIX el orden de la línea manda).

En un pipeline, `< fichero` vale en cualquier paso (manda el fichero, no el
tubo) y `>`/`>>` sólo en el último: en un paso intermedio sosh lo dice en vez
de dejarlo sin efecto. Los builtins también aceptan redirección: `help > f`
vuelca la ayuda en el fichero y `pwd >> f` la añade.

Los mensajes de la propia shell (un `cd` que falla, un `&` rechazado, un error
de sintaxis) salen por **stderr**, como los de cualquier comando:
`cd /nope 2> errores.txt` los guarda en el fichero.

Ejemplos:

```sh
cd /tmp
pwd                         # /tmp
echo hola > saludo.txt      # crea /tmp/saludo.txt
cat saludo.txt
echo linea >> saludo.txt
cd ..
ls /tmp
cat /etc/motd | hexdump
ls | cat
log | grep askd              # trazas de ask (stdin del pipe)
cat < /etc/motd
cat > /tmp/nota.txt         # escribe hasta Ctrl-D en la consola
ls /no-existe 2>&1 | grep -i error
servidor 3>/tmp/servidor.log    # registros en fichero crudo
servidor 3>&-                   # sin registros
log                             # ver el ring global de registros
```

### Cadena y guiones

| Operador | Significado |
|---|---|
| `cmd1 ; cmd2` | Ejecuta `cmd2` después de `cmd1`, sin mirar el código de salida |
| `cmd1 && cmd2` | Ejecuta `cmd2` solo si `cmd1` terminó con código 0 |
| `cmd1 \|\| cmd2` | Ejecuta `cmd2` solo si `cmd1` terminó con código distinto de 0 |

Ejemplo de guion (`/tmp/ejemplo.sh`):

```sh
# ir a /tmp o salir
cd /tmp || exit 1
echo listo
```

Ejecución: `sosh /tmp/ejemplo.sh`. No hace falta shebang: el kernel solo
arranca ELF; el guion lo interpreta sosh al invocarlo así.

### Lo que sosh no sabe hacer, y lo dice

`sosh` no es bash. Lo que no está no se queda callado: se rechaza con un
mensaje que dice qué hacer en su lugar.

| Si escribes | sosh responde |
|---|---|
| `cmd &` | no sé ejecutar en segundo plano; cada comando termina antes del siguiente |
| `echo $HOME` | no expando variables; entrecomíllalo si es literal (las variables se ponen con `NOMBRE=valor cmd` o `export`, y `env` las lista) |

Antes algunos de estos caracteres se colaban como **argumentos del comando**,
que es peor que un error.

Si quieres un `*`, `$` o `&` tal cual, **entrecomíllalo**: `echo "seis;siete"`
imprime `seis;siete`. Y `ask` no se ve afectado — se resuelve antes de
interpretar la línea, así que una pregunta puede llevar `;`, `$` o `*`.

### Canal de registro (fd 3)

Todo proceso arranca con un cuarto descriptor, **fd 3**, pensado para eventos de
aplicación (no confundir con stderr, que es salida humana/diagnóstico interactivo).

Por defecto, cada `write(3, …)` es un **registro indivisible** que el kernel guarda
en un ring de 64 KiB con sello monotónico, pid y nombre del binario, por ejemplo:

```
[   12.345678] pid=7 /bin/sosh: usuario autenticado
```

El comando **`log`** vuelca ese ring. No mezcla con la consola, `dmesg` ni
`SOSOLOG.TXT`. El demonio de `ask` escribe ahí la carga del modelo y el
progreso de inferencia. En código userspace puedes usar la macro **`logln!`** de
`libsoso` (una línea por llamada).

El ring es de RAM, pero **ya no se pierde al reiniciar**: el kernel lo va
persistiendo en `/var/log/aplicaciones.log` (ver abajo).

Redirigir `3>fichero` escribe **bytes crudos** (sin sello), igual que stdout hacia
un fichero: el entorno decide dónde van los registros sin recompilar.

**Stdin y Ctrl-D.** `cat`, `hexdump` y `grep` leen stdin si no les pasas ficheros
(o si les pasas `-`). En un pipeline el escritor cierra y `read` devuelve 0. En la
consola, **Ctrl-D** hace lo mismo: el programa termina. El `-` sigue valiendo,
como en Unix.

### `grep`: busca subcadenas, no expresiones regulares

    grep [-inlrF] [-m N] PATRON [FICHERO...]

| Opción | Qué hace |
|---|---|
| `-i` | ignora mayúsculas y minúsculas (ASCII) |
| `-n` | pone el número de línea |
| `-l` | sólo los nombres de los ficheros que tienen algo |
| `-r` | baja por los subdirectorios de las rutas que le des |
| `-F` | busca el patrón tal cual, sin avisos |
| `-m N` | para después de N líneas por fichero |
| `--include=GLOB` | sólo mira los ficheros cuyo **nombre** casa |
| `--exclude=GLOB` | nunca mira los que casan (gana sobre `--include`) |
| `-a` | vuelca también los ficheros binarios |

Un fichero **binario** que coincide se anuncia en una línea
(`grep: ruta: binario coincide`) en vez de volcar sus bytes a la consola; `-a`
lo fuerza. Coincidir sigue contando: la salida es 0.

En los globs sólo valen `*` y `?`, y se comparan contra el **nombre** del
fichero, no contra la ruta: `--include=*.rs` encuentra `src/a.rs`. Si el filtro
no deja ningún fichero, la salida es 1 («no hay»), no un error.

El patrón es una **subcadena literal**. No hay expresiones regulares, y por eso
un patrón que sólo tiene sentido como tal —`fn \w+`, `.*`, `^fn`, `;$`— se
**rechaza** en vez de buscarse letra por letra y no encontrar nada: un «no hay
resultados» que en realidad significa «no sé buscar eso» es peor que un error.
Si de verdad quieres esos caracteres, `-F`.

El **código de salida** distingue las tres cosas:

| Código | Significa |
|---|---|
| 0 | hubo coincidencias |
| 1 | no hubo ninguna |
| 2 | no se pudo buscar: uso, patrón o fichero |

### Comandos integrados (builtins)

| Comando | Descripción |
|---|---|
| `help` | Muestra la ayuda |
| `cd <dir>` | Cambia el directorio de trabajo |
| `pwd` | Imprime el directorio de trabajo actual |
| `exit` | Cierra la shell (código de salida opcional, por defecto 0) |
| `ask [pregunta]` | Habla con el LLM. Ver [ask](#ask--preguntarle-al-modelo) |
| `voz [ask]` | Dictado por voz: transcribe e inserta en la línea (Enter confirma). Ver [voz](#voz--dictado) |
| `wifi scan` | Lista redes WiFi (Intel AX211/AX200) |
| `wifi status` | Estado del adaptador WiFi |
| `wifi setup` | Escanea, eliges red por número y contraseña (WPA sin eco); guarda credenciales |
| `wifi connect <ssid> [psk]` | Asocia a una red; sin `psk` pide la clave sin eco (Enter = abierta). Con clave en la línea funciona pero queda en el log |
| `jobs` | Lista los trabajos parados con Ctrl-Z o corriendo detrás con `bg` |
| `fg [n]` | Reanuda el trabajo `n` (por defecto el último) en primer plano |
| `bg [n]` | Reanuda el trabajo `n` detrás; la shell sigue aceptando órdenes |
| `history` | Lista el histórico de órdenes (ver [Editar la línea e histórico](#editar-la-línea-e-histórico)) |
| `export NOMBRE=valor` | Pone una variable en el entorno de la sesión (sin argumentos, lo lista) |
| `unset NOMBRE` | Quita una variable del entorno de la sesión |
| `env` | Lista el entorno que heredan los comandos |

Ejemplos:

```sh
help
pwd
cd /tmp
cd ..                       # sube al directorio padre
wifi scan
wifi setup
wifi connect MiRed MiClaveWPA2
exit
exit 1
```

**`ask` es la excepción al parseo de arriba.** Se resuelve *antes* de trocear la
línea, así que todo lo que va detrás es texto para el modelo: comillas, tildes,
`|`, `>` y `<` incluidos. El precio es que `ask` no admite pipes ni
redirecciones — que es justamente lo que permite que esos caracteres formen
parte de la pregunta.

### Salir del sistema

```sh
halt
reboot
```

`halt` apaga el ordenador. `reboot` lo reinicia. En QEMU, `halt` cierra la
máquina virtual; `reboot` también la cierra, porque el emulador arranca con
`-no-reboot` y no vuelve a encenderla. Para salir de QEMU sin apagar desde
soso: `Ctrl-A` y luego `X`.

También puedes usar `exit` en sosh: si la shell termina con código 0, `init`
se detiene y el kernel pasa a la **kernel-shell** de emergencia (prompt `soso>`).

---

## Comandos de /bin

Estos programas están disponibles desde sosh (o por ruta absoluta):

### ls — listar directorios

```sh
ls              # lista /
ls /etc         # lista un directorio concreto
ls /etc/motd    # muestra un fichero suelto
```

Salida: tipo (`d` directorio, `-` fichero), tamaño en bytes y nombre.

### cat — mostrar ficheros

```sh
cat /etc/motd
cat hola.txt /etc/motd    # varios ficheros seguidos
```

### echo — imprimir texto

```sh
echo hola mundo
```

### printf — imprimir con formato y secuencias de escape

```sh
printf 'hola\n'                          # sin salto final salvo que lo pidas
printf '%s tiene %s ficheros\n' /etc 12
printf '\e[1;31mrojo en negrita\e[0m\n'   # \e = ESC: colores del terminal
```

Escapes: `\n \t \r \a \b \\ \e`, octal (`\033`) y hexadecimal (`\x1b`).
Conversiones: `%s`, `%d`, `%c`, `%b` (argumento con escapes) y `%%`; anchura y
banderas se ignoran. Si sobran argumentos, el formato se repite.

### Colores y secuencias del terminal

La consola de la pantalla y la terminal del escritorio entienden las
secuencias de xterm que usan los programas habituales:

- Colores: los 16 ANSI (`30–37`, `90–97` y sus fondos), los 256 de xterm
  (`38;5;N`) y color real (`38;2;R;G;B`, que se aproxima al más cercano de los
  256). Negrita (`1`, que aclara el color), tenue (`2`), subrayado (`4`) e
  inverso (`7`).
- Cursor: moverlo (`H A B C D E F G d`), guardarlo y recuperarlo (`ESC 7`/`ESC
  8`, `CSI s`/`u`), esconderlo (`?25l`).
- Edición: borrar pantalla y línea (`J K`, con el color de fondo actual),
  borrar, insertar y quitar caracteres (`X @ P`) y líneas (`L M`), región de
  scroll (`r`) y pantalla alternativa (`?1049h`).
- Consultas: `ESC[6n` contesta con la posición del cursor.

Los títulos de ventana (`ESC ] … BEL`) se ignoran en vez de salir como texto.

### mkdir — crear directorios

```sh
mkdir /tmp
mkdir /tmp/a /tmp/b       # varios a la vez
```

### rm — borrar ficheros o directorios

```sh
rm /tmp/nota.txt
rm /tmp/vacio
rm -r /tmp/prueba
```

Sin `-r`, un directorio con contenido no se borra. `-r` y `-R` (o `--recursive`)
borran el directorio y todo lo que hay dentro, de dentro hacia fuera. No borra
`/`, ni una ruta que acabe siendo la raíz (por ejemplo `rm -r ..`).

### hexdump — volcado hexadecimal

```sh
hexdump /etc/motd
```

Muestra offset, bytes en hex y representación ASCII.

### ip — consultar la dirección IPv4

```sh
ip
```

Muestra la IPv4 (DHCP, fija o el respaldo de QEMU), la pasarela, la MAC, de dónde viene la dirección y los DNS que se usan:

```text
ip: 192.168.68.132/24 gw 192.168.68.1
  mac 8c:b8:7e:12:34:56  wifi
  dirección DHCP, quedan 41200 s de lease
  dns 192.168.68.1, 8.8.8.8
```

Cuando no hay dirección, la primera línea dice por qué:

| Salida | Significado |
|---|---|
| `ip: sin dirección (ethernet sin enlace)` | El cable no tiene portadora (desenchufado o switch apagado) |
| `ip: sin dirección (wifi sin enlace)` | La WiFi no está asociada |
| `ip: sin dirección (wifi asociada, sin claves)` | Asociada, pero el 4-way WPA2 no ha terminado |
| `ip: sin dirección (esperando DHCP)` | Hay enlace y el DHCP aún no ha contestado |
| `ip: sin adaptador de red` | Ninguna NIC |

Al desenchufar el cable, soso suelta la IPv4 en el momento (y pasa a WiFi si está autorizada); al volver a enchufarlo pide un lease nuevo.

Configuración desde el propio comando:

```sh
ip estatica 192.168.1.50/24 gw 192.168.1.1 dns 192.168.1.1   # dirección fija
ip estatica 10.0.0.5/16                                       # sin pasarela ni DNS
ip dhcp                                                       # vuelve a DHCP
ip medio auto                                                 # suelta la preferencia por WiFi
```

- `ip estatica` valida la orden (prefijo 1–32; la pasarela debe estar dentro de la red), la guarda en **`/etc/red.conf`** y la aplica. En el siguiente arranque se vuelve a usar sin pedir DHCP. Una dirección fija se mantiene aunque el cable se desenchufe.
- `/etc/red.conf` es texto plano: `modo=estatica`, `addr=192.168.1.50/24`, y opcionalmente `gw=` y `dns=`. `modo=dhcp` (o sin fichero) usa DHCP.
- `ip dhcp` escribe `modo=dhcp` y pide un lease nuevo.
- Si la lista de DNS está vacía, soso pregunta a `8.8.8.8` y `10.0.2.3`. Con DNS de DHCP o de `red.conf`, solo se usan esos.
- **Medio activo:** con cable con enlace y WiFi disponible, gana el cable. Un `wifi connect` explícito elige WiFi (`ip` lo muestra como `medio: wifi elegido con wifi connect`) y se mantiene hasta `ip medio auto`. Si se pierde la WiFi y el cable tiene enlace, la pila vuelve al cable.

En la kernel-shell de emergencia (`soso>`) el comando es el mismo.

Úsalo en placa para saber a qué IP conectar por SSH (`ssh -i target/soso_test_key soso@<ip>`).

#### Red lenta: `bajar` e `ip rafaga`

La última línea de `ip` dice cuánto puede mandar seguido el otro extremo:

```text
  ráfaga 64 → ventana TCP máx 65536 B
```

La **ráfaga** es cuántos paquetes caben en la cola de recepción de la tarjeta, y la ventana TCP que soso anuncia es ráfaga × 1460 B. Con ráfaga 1 la bajada no pasa de ~100 KB/s aunque la red sea rápida. Para medir:

```sh
bajar http://192.168.1.20:8000/grande.bin            # un GET y su velocidad
bajar http://192.168.1.20:8000/grande.bin --veces 3  # varias veces
```

Sirve cualquier fichero de varios MB por **HTTP** (no HTTPS: mediría el cifrado), p. ej. `python3 -m http.server 8000` en otro equipo de la red. Si sale lento con ráfaga 1 o 2, `bajar` lo dice. Para probar otra ráfaga sin reiniciar:

```sh
ip rafaga 16      # deja mandar 16 paquetes seguidos (ventana ~23 KB)
ip rafaga auto    # vuelve a la del driver
```

Normalmente no hace falta tocarla: cada driver declara la cola real de su tarjeta (virtio-net 64, WiFi Intel 45, e1000e y rtl8169 16), y si la tarjeta empieza a perder tramas en recepción (3 o más en un segundo, en el WiFi y el e1000e), soso parte la ráfaga por la mitad él solo; tras un minuto sin pérdidas la vuelve a doblar hasta la del driver. `ip` la marca entonces como distinta de la del driver.

`ip rafaga N` dura hasta el reinicio y desactiva ese ajuste automático; `ip rafaga auto` vuelve a la del driver y lo reactiva. Una ráfaga mayor que la cola real de la tarjeta puede perder paquetes: si `bajar` va peor o se corta, vuelve a `auto`. Cada cambio, y la ráfaga de la tarjeta al conectarse, queda en el registro del kernel (`net: …: ráfaga N → ventana TCP máx …`, `net: …: N tramas perdidas en recepción; ráfaga A → B`), también en `SOSOLOG.TXT` del USB live.

#### Medir la red y ver qué pasa: `redmon` y `scripts/medir-red.sh`

`bajar` también mide el otro sentido y, tras cada medida, dice lo que contó la tarjeta:

```sh
bajar --subir 192.168.1.20:8766 --mb 32     # manda 32 MiB a un puerto que los trague
```

```text
bajar: 16777422 B en 994 ms → 16483 KB/s
  tarjeta: rx 11656 tramas (media 1493 B), tx 981 tramas, perdidas 0, ráfaga 64
  wifi: rx bien 11650, cola llena 0, malas 0, envío con cola llena 0, sondeo máx 12 ms
```

`redmon` saca una línea por segundo con lo que pasa por la tarjeta; se deja corriendo en una sesión SSH mientras otra baja algo (`bajar`, `soso-pkg`):

```sh
redmon            # hasta Ctrl-C
redmon -n 60      # un minuto, y al final la media
```

```text
    t  rx KB/s  tramas  tx KB/s  tramas  perd  hueco  ráfaga   wifi: ok  cola  malas  txllena
    4    14263    9853       44     835     0 9427µs      45       9850     0      3        0
```

- **perd**: tramas que la tarjeta tiró por tener la cola llena. Si sube, la ráfaga es mayor que la cola (soso la rebaja solo).
- **hueco**: el mayor tiempo que pasó sin atender la pila de red en ese segundo. Con decenas de milisegundos, las tramas esperan en la tarjeta aunque la red vaya bien: el cuello es soso, no la WiFi.
- **wifi**: tramas buenas, tiradas con la cola de recepción llena, malas (truncadas, de otra red, sin cifrar) y envíos con la cola llena.

Desde un PC de la misma red, `scripts/medir-red.sh` (en el repositorio de soso) lo hace todo: sirve un fichero por HTTP y recibe la subida en los puertos 8765 y 8766 de ese PC, abre dos sesiones SSH (una con `redmon`, otra con `bajar` en los dos sentidos) y guarda un informe en `target/medir-red/`:

```sh
scripts/medir-red.sh 192.168.1.50                  # IP de soso; usuario soso, puerto 22
scripts/medir-red.sh 192.168.1.50 -i ~/.ssh/id_ed25519 -m 64 -t 180
scripts/medir-red.sh --qemu                         # contra cargo xtask run
```

Si soso no llega a esos puertos, abre el cortafuegos del PC (`sudo ufw allow 8765:8766/tcp`).

### ps — listar procesos

```sh
ps
```

Muestra los procesos del sistema: PID, proceso padre, estado y comando (ruta del ELF):

```text
  PID  PADRE  ESTADO     COMANDO
    1      0  listo      /bin/init
    2      1  tty        /bin/sosh
    7      2  corriendo  /bin/ps
```

Los hilos de usuario aparecen con `(hilo)` al final. Un proceso parado con Ctrl-Z
o `kill -STOP` sale como `parado`. En la kernel-shell de emergencia (`soso>`) el
comando es el mismo.

### kill — mandar una señal

```sh
kill 12              # SIGTERM al proceso 12
kill -9 12           # SIGKILL (también -KILL o -SIGKILL)
kill -s STOP 12      # lo para; `kill -CONT 12` lo reanuda
kill -TERM -12       # pid negativo: a todo el grupo 12
kill -l              # lista las señales
```

Señales: HUP, INT, QUIT, KILL, USR1, USR2, PIPE, ALRM, TERM, CHLD, CONT, STOP,
TSTP y WINCH, con los números de Linux. Por defecto terminan el proceso con
código 128 + número (SIGTERM → 143), salvo CHLD y WINCH, que se ignoran, y STOP
y TSTP, que lo paran. KILL y STOP no se pueden capturar. `/bin/init` (PID 1)
sólo responde a KILL.

Los programas pueden capturarlas, ignorarlas o bloquearlas (`libsoso::senal`).
Además de `kill` y el teclado, el sistema manda SIGCHLD al morir o pararse un
hijo, SIGPIPE al escribir en una tubería sin lector (no en sockets),
SIGWINCH al cambiar el tamaño de un terminal del escritorio y SIGALRM al vencer
una alarma.

### bateria — estado de la batería

```sh
bateria
```

```text
62 %  descargando, a batería
quedan 2 h 00 min de batería
potencia: 24.0 W
carga: 48.0 de 76.8 Wh
salud: 85 % de la capacidad de fábrica
voltaje: 16.00 V
```

Los datos salen de la placa (ACPI): el kernel ejecuta los métodos de batería
del firmware, que los leen del controlador embebido. La primera vez tras
arrancar tarda un poco más, porque carga las tablas ACPI. La «salud» compara la
capacidad actual con la de fábrica. En un sobremesa, o en una placa que no
declara la batería en ACPI, dice `sin batería`.

### uname — versión y estado del equipo

```sh
uname
```

`uname -a` muestra lo mismo. La primera línea es la versión del disco
(`/etc/soso-release`). El resto es el kernel que está corriendo, la
arquitectura, los procesadores, el tiempo encendido, la memoria, el espacio
libre del disco, de qué medio arrancó y la red:

```text
soso 0.3.16
build: 6641119fd
fecha: 2026-10-12
kernel: 0.3.16 6641119fd
arquitectura: x86_64
procesadores: 4
encendido: 3 min 12 s
memoria: 1800 MiB libres de 2048 MiB
disco: 900 MiB libres de 4096 MiB
arranque: virtio (prueba QEMU)
red: 10.0.2.15/24 ethernet
```

Si hay páginas de fichero que el kernel puede soltar, la línea de memoria
añade `(N MiB recuperables)`. Sin dirección todavía: `red: sin dirección
(ethernet)`. Sin adaptador: `red: sin adaptador`.

### ping — comprobar que una máquina responde

```sh
ping 10.0.2.2
ping -c 1 192.168.68.1
ping -c 3 -W 2 ejemplo.com
```

Envía ecos ICMP. En QEMU la pasarela es `10.0.2.2`. En placa, usa la pasarela que muestra `ip` (o el otro equipo de la LAN). `127.0.0.1` y la IPv4 propia contestan al momento.

```text
PING 10.0.2.2 (10.0.2.2)
ping: 10.0.2.2 seq=1 1 ms
--- 10.0.2.2 ---
1 enviados, 1 recibidos
```

`-c N` limita el número de ecos (por defecto 4). `-W seg` es la espera por eco (por defecto 1). Si un destino no es IPv4, soso intenta resolverlo por DNS. En la kernel-shell de emergencia: `ping <ip|host> [n]`.

En el otro sentido también: soso contesta a los `ping` que le llegan (la pila responde sola al echo request con la misma IPv4 que muestra `ip`), así que desde otro equipo de la LAN se puede comprobar el enlace con `ping 192.168.68.112`.

### dns — resolver un nombre

```sh
dns github.com
```

Pregunta a los DNS del DHCP (y a `8.8.8.8` si hace falta) y escribe la IPv4. Si no hay respuesta en el plazo, el código de salida es 1 y la línea trae el errno (`2` = ninguna respuesta, `107` = la interfaz no está configurada).

```text
github.com → 140.82.121.4
```

### tls — conexiones TLS con cifrado post-cuántico

```sh
tls www.cloudflare.com --pq
tls 10.0.2.2:4433
```

Abre una conexión TLS con el servidor y la pega a la entrada y la salida
estándar: lo que escribes sale cifrado y lo que contesta el servidor aparece en
claro. Al acabar la entrada (`^D`, o el final de un fichero o de un `ssh`)
sigue esperando la respuesta hasta que el servidor cierra. Antes de los datos,
por la salida de error, dice qué se negoció:

```text
$ ssh soso 'tls www.cloudflare.com --pq' < peticion.txt
tls: www.cloudflare.com: TLSv1_3 X25519MLKEM768 TLS13_AES_256_GCM_SHA384
HTTP/1.1 200 OK
...
```

El intercambio de claves es **híbrido post-cuántico** (`X25519MLKEM768`:
ML-KEM-768 junto con X25519) siempre que el servidor lo hable; si no, el
servidor elige uno clásico (`X25519`) y la línea lo muestra. Con `--pq` sólo se
ofrece el post-cuántico: un servidor que no lo hable da error en vez de una
conexión clásica. `-q` calla la línea de la negociación. El puerto, si falta,
es el 443. El certificado del servidor se comprueba siempre contra las
autoridades habituales de la web (Mozilla); para añadir las tuyas (una CA
interna, por ejemplo), ponlas en formato PEM en `/etc/tls/raices.pem`.

Código de salida: 0 si todo fue bien, 1 si la conexión o el certificado
fallaron (el motivo sale por la salida de error), 2 si la orden está mal
escrita.

**Desde cualquier programa.** `tls` es un cliente del servicio `soso-tls`, que
init arranca al encender y escucha sólo en `127.0.0.1:7443`. Cualquier programa
(Rust, Sal, C) puede usarlo sin llevar TLS propio:

1. Conecta por TCP a `127.0.0.1:7443`.
2. Manda una línea `HOST[:PUERTO]\n`, o `HOST[:PUERTO] pq\n` para exigir el
   intercambio post-cuántico.
3. Lee una línea: `OK VERSIÓN GRUPO SUITE` o `ERR MOTIVO`.
4. Tras el `OK`, lo que escribas sale cifrado hacia el servidor y lo que leas
   llega en claro. Cerrar sólo la escritura no corta la respuesta.

Las conexiones que lleguen de otra máquina a ese puerto se cierran sin
atenderlas. Cada conexión es un proceso `soso-tls --tunel` aparte; el registro
(`log`) apunta con quién se habló y qué se negoció.

### notifybug — informar un fallo a GitHub

En una **instalación en NVMe** los logs persistentes están en `/var/log/` (no en
la ESP del USB). `notifybug` vuelca la cola reciente de esos ficheros y crea
**una issue nueva** en el repositorio configurado (por defecto `demonodojo/soso`).

```sh
notifybug el wifi cae al hacer soso-update comprobar
notifybug --ver fallo de arranque    # muestra el informe sin enviar
```

Antes de leer, vuelca el ring de consola a disco (como el builtin `sosolog`).
Incluye `/etc/soso-release`, `/etc/soso-hw` si existe, y las colas recientes de
`kernel.log`, `aplicaciones.log` y `actualizaciones.log` (con rotación `.1` si
cabe). Requiere **red HTTPS** y un token en `/etc/notifybug.conf`:

```ini
repo=demonodojo/soso
token=ghp_…
```

El token es un PAT de GitHub con permiso **Issues (escritura)**. Ese fichero **no
viaja** en las actualizaciones OTA: lo configuras una vez en la máquina. Si
`token` está vacío, el comando explica qué falta y no llama a la red.

Cuando un programa de la terminal termina por page fault, excepción fatal o
panic de Rust, `sosh` recupera el prompt y lanza `notifybug` en segundo plano
con el nombre del programa y su código de salida. El informe incluye el
contexto guardado en los logs, como RIP/RSP, dirección del page fault y las
direcciones candidatas de retorno de la pila. Para que GitHub reciba la issue,
la red debe funcionar y `/etc/notifybug.conf` debe tener un token con permiso
de escritura de Issues. `notifybug` no se relanza automáticamente si es el
programa que falla.

En el **USB live** puedes usar `notifybug` igual (lee `/var/log` y, si aplica,
también vuelca a `SOSOLOG.TXT`); para sacar el pendrive sin red sigue valiendo
`cargo xtask sosolog` en el PC anfitrión.

### capa — lanzar un programa con capacidades extra

```sh
capa SystemUpdate -- /bin/soso-update aplicar --local /tmp/release
```

Las sesiones (también las SSH) no tienen capacidades del sistema. `capa`
pide al kernel las capacidades indicadas (separadas por comas) para **un**
programa. El kernel sólo las concede si ese binario exacto, comprobado por
su SHA-256, figura en la política que lleva compilada:

| Programa | Puede pedir | Quién lo pide |
|---|---|---|
| `soso-update` | `SystemUpdate` | tú, con `capa` |
| `soso-llm` | `Gpu`, `Telemetry` | `ask`, solo; el resto de órdenes, con `capa` |
| `soso-comp` | `Gpu`, `DisplayInput` | el escritorio, solo |
| `soso-voz` | `Audio`, `Gpu` | `voz` y `soso-voz dictar`, solos; `soso-voz probar`, con `capa` |
| `soso-hf` | `ModelStore` | tú, con `capa`, para importar o borrar modelos |
| `halt`, `reboot` | `Shutdown` | la shell, sola |

`SystemUpdate`, `ModelStore` y `Shutdown` sólo se conceden a root.

`soso-update` se admite además si lleva la firma de soso, aunque el kernel no
conozca ese binario: así se puede arreglar por el catálogo sin cambiar de
kernel. Si `capa` lo deniega, `soso-pkg actualizar soso-update` instala uno
firmado.

En un disco con SosoFS v12, `soso-llm` lanzado a mano sin `capa` no ve la GPU
y calcula en la CPU. Para usarla:

```sh
capa Gpu,Telemetry -- soso-llm serve --model qwen --port 8080 --token-file /etc/token
```

Si cambias uno de esos binarios por otro, pierde el permiso hasta la siguiente
actualización de soso: `ask` avisa y sigue en la CPU. En un disco con SosoFS
v11 todo esto no hace falta: las sesiones conservan los permisos.

Si no está permitido, el programa no llega a ejecutarse y verás
`capa: permiso denegado`. `SecurityAdmin` no se concede nunca. Los procesos
que lance ese programa no heredan las capacidades. Cada concesión y cada
denegación queda en el registro de auditoría y en el log del kernel. `capa`
devuelve el código de salida del programa.

### halt — apagar el sistema

```sh
halt
```

Corta la alimentación. Si la máquina sigue encendida, el firmware no publicó
el estado de apagado ACPI y el kernel se queda parado: en ese caso apaga con
el botón.

### reboot — reiniciar

```sh
reboot
```

Reinicia el ordenador. En QEMU la sesión se cierra (el emulador no rearranca).

### soso-llm — inferencia de modelos

```sh
soso-llm run tiny --prompt hola
soso-llm run tiny-moe --prompt @bos --max 4
```

Ejecuta inferencia greedy sobre modelos en `/models/<nombre>/`. Por defecto
incluye **tiny** (denso), **tiny-moe** (MoE estilo Mixtral), **tiny-mla** (MLA sintético, 1 capa) y **tiny-latent-moe** (LatentMoE, 1 capa). Ver sección
[Modelos LLM](#modelos-llm-soso-llm) para importar modelos y más detalle.

### voz — dictado

```sh
voz              # una toma de micrófono → texto en la línea; Enter para ejecutar
voz ask          # prefija «ask » al dictado
soso-voz dictar --wav /etc/voz-prueba.wav   # transcribe un WAV (PCM16 mono 16 kHz)
soso-voz probar  # graba un segundo y dice si llega sonido, sin transcribir
```

En un disco con SosoFS v12, `probar` se lanza con `capa Audio -- soso-voz probar`.

El reconocimiento corre en **`soso-voz vozd`** (`127.0.0.1:7421`), igual que `askd`
en `:7420`. Si no está en marcha, el cliente lo arranca **una vez** y espera
hasta 30 s a que abra el socket; si no lo abre, lo dice (`soso-voz: vozd no
abrió el socket`) en vez de quedarse esperando. El texto **nunca se
autoejecuta**: se inserta en la línea de sosh y confirmas con Enter.
Push-to-talk: **F4** en la consola serie.

Config en `/etc/voz.conf`:

| Clave | Significado |
|-------|-------------|
| `modelo` | Nombre en `/models` (p. ej. `whisper-tiny`) |
| `idioma` | Índice de idioma Whisper (3 = español) |
| `vad` | Umbral RMS para fin de frase (micrófono) |
| `gpu` | `auto` (GPU si hay pool VRAM), `on` o `off` |

El modelo ASR por defecto es **`whisper-tiny`** en `/models` (Whisper tiny real,
~150 MiB). Con GPU NVIDIA y pool VRAM activo, `vozd` calienta los pesos en VRAM
al arrancar y usa matvec en GPU para convoluciones, capas y logits; al terminar
cada transcripción imprime estadísticas (`matvec`, subidas, residentes).

Para regenerar el modelo en desarrollo: `cargo xtask fetch-whisper` y empaquetar
con `SOSO_ASR_DIR=target/whisper-tiny-model cargo xtask mkfs`.

Para QEMU con micrófono emulado: `SOSO_QEMU_AUDIO=1 cargo xtask run`.

### soso-gpu-prueba — batería de la GPU

Comprueba que cada camino de la GPU calcula bien y mide cuánto tarda. Hay que
pasarla en cada placa nueva y tras cada versión que toque el driver.

```text
soso-gpu-prueba             # todo (unos minutos)
soso-gpu-prueba --rapido    # sin las matrices grandes
soso-gpu-prueba --sin-3d    # sin el clear 3D
```

Comprueba:

- la información del dispositivo;
- la subida y la bajada por el CE;
- los matvec f32, Q8_0 y Q4_K, desde 8×256 hasta las formas de un modelo
  (17408×5120). El resultado se compara bit a bit con una referencia exacta;
- el clear 3D. Va el último, porque si cuelga GR se lleva también el compute.

Cada línea empieza por `PRUEBA <nombre> OK|FALLO|SALTA` o por `MEDIDA`, que da
los µs por lanzamiento y los MB/s. El código de salida es el número de pruebas
fallidas (100 si no hay GPU).

Desde el PC de desarrollo, `scripts/placa-gpu-prueba.sh [host] [-- args]` la
lanza por SSH. Guarda en `target/placa/gpu-<fecha>/` la salida, el log del
kernel de esa ventana y un resumen.

### soso-gfx-demo — prueba del motor 3D (H1)

Demostración de limpieza de pantalla con el motor 3D NVIDIA (`CLEAR_SURFACE` en VRAM)
y presentación en el framebuffer GOP vía `GPRES` (copia CE VRAM→shadow del GOP y
un volcado WC). Requiere GPU NVIDIA con GSP en fase `rm_compute` y `gfx3d=1` en
`GpuInfo` (campo interno `_pad[0]`).

```text
soso-gfx-demo --frames 120
```

Sin motor 3D imprime un mensaje y sale con código 1. En VFIO GB205 el log de serie debe
incluir `3D clear verificado (H1 GO)` tras el arranque.

### soso-wm — escritorio gráfico

```text
soso-wm                 # gestor de ventanas (terminales y clientes gráficos)
soso-wm --sin-comp      # igual, pero sin compositor ni GPU: pinta por el framebuffer de arranque
soso-wm --prueba        # autoprueba en RAM; debe imprimir `soso-wm: prueba OK`
soso-wm --prueba-web    # cliente gráfico mínimo; imprime `soso-wm: prueba-web OK`
soso-wm --fotograma     # un instante de escritorio y vuelve a la consola; imprime `soso-wm: fotograma OK`
soso-wm --prueba-layout # mosaico, arrastre y geometría flotante; imprime `soso-wm: prueba-layout OK`
```

En modo gráfico el teclado lo consume el WM. **Ctrl+C** (y el resto de combinaciones con Ctrl que no son atajos del escritorio, como Ctrl+D o Ctrl+Z) va a la ventana con foco: en una terminal interrumpe el programa en marcha sin cerrar el escritorio.
Salir: **Alt+Mayús+E** o **Salir del escritorio** en el menú (vuelta a consola); **Ctrl+Alt+Retroceso** (o **Ctrl+Alt+Supr**) si no responde. **Alt+Intro** abre una terminal.
Un programa a pantalla completa sin escritorio (p. ej. `soso-web --grafico`) sí se cierra con **Ctrl+C**.

Si el escritorio da problemas con la GPU (pantalla congelada o en negro, sólo en máquinas con NVIDIA), arráncalo con `soso-wm --sin-comp`: no lanza el compositor `soso-comp` ni se conecta a uno que ya esté en marcha, y pinta como en una máquina sin GPU. Ventanas, terminales y aplicaciones funcionan igual; sólo se pierde el dibujo acelerado.

El WM dibuja un **puntero** en pantalla. Entrada: ratón **PS/2** (aux), **USB HID** relativo
(p. ej. `usb-mouse` en QEMU) e informes **HID absolutos** (coordenadas de pantalla). En placa,
el **touchpad** interno entra por **HID-over-I2C** (`PNP0C50` tras el controlador ACPI
`AMDI0010`). En QEMU no hay ese bus; para probar el mismo parser absoluto usa
`SOSO_QEMU_USB_TABLET=1` (añade `usb-tablet` al xHCI).

Atajos habituales: **Alt+Intro** (terminal nueva), **Alt+Tab** (cambiar ventana),
**Alt+Q** (cerrar), **Alt+T** (flotante / mosaico), **Alt+W** (abrir **soso-web** en ventana),
**Alt+M** (salvapantallas del mono), **Alt+Mayús+E** (volver a consola).

**Copiar y pegar en la terminal:** arrastra con el botón izquierdo para seleccionar texto (doble clic: una palabra). Lo seleccionado se copia al soltar el botón; **Ctrl+Mayús+C** lo vuelve a copiar. **Ctrl+Mayús+V**, o el botón central del ratón, pega en la ventana con foco: en una terminal, como si lo teclearas; en una aplicación, le llega como teclas. Una línea larga partida en varias filas se copia de una pieza. El portapapeles dura mientras el escritorio está abierto. Ctrl+C sin Mayús sigue interrumpiendo el programa de la terminal.

**Pestañas:** una ventana puede tener varias pestañas. **Ctrl+Mayús+T** (o el botón «+») abre otra con la misma aplicación; **Ctrl+Tab / Ctrl+Mayús+Tab** y **Alt+1…9** cambian de pestaña; **Alt+Q** cierra la pestaña y **Alt+Mayús+Q** la ventana entera. Arrastra una pestaña para reordenarla; sácala de la barra para convertirla en ventana, y suéltala sobre la barra de otra ventana para unirla. **Alt+Mayús+D** saca la pestaña activa, **Alt+Mayús+H / L** la mueve a izquierda o derecha, y el clic derecho sobre una pestaña abre su menú (duplicar, sacar, cerrar otras, cerrar a la derecha, cerrar). 

**Encajar ventanas:** arrastra una ventana por su barra de título contra el borde
izquierdo o derecho de la pantalla y ocupará esa mitad; contra la barra superior, se
maximiza. Mientras el puntero está en la zona se ve un recuadro del color de acento
con el sitio donde quedará. Para soltarla, vuelve a arrastrarla: recupera el tamaño
que tenía.

**Salvapantallas:** con **Alt+M**, o tras **10 minutos** sin tocar teclado ni ratón,
el escritorio se oscurece y sale un mono de pixel art que lo cruza, saluda y la emprende
a martillazos con la pantalla: cada golpe deja una grieta. Cualquier tecla o
movimiento del ratón lo cierra y el escritorio vuelve intacto.

**La barra superior** tiene, de izquierda a derecha:

- **Aplicaciones** (o un clic en la rejilla): un panel con Terminal, Navegador y
  Archivos, y debajo **Fondo** (pasa al siguiente fondo de pantalla), **Modo
  claro/oscuro** y **Salir**. Un clic fuera del panel lo cierra.
- Accesos directos de un clic a **Terminal**, **Navegador** y **Archivos**.
- Las ventanas abiertas, con el icono de su aplicación; la que tiene el foco va
  resaltada. Un clic restaura o minimiza.
- El **modo de composición**, a la izquierda de la batería: **GPU** si la escena
  la compone `soso-comp` en la GPU, y **CPU** (en gris) si compone el propio
  gestor de ventanas, porque no hay compositor o porque no ha podido usar la GPU.
  Cambia solo: la barra se repinta en cuanto el gestor pasa de un modo a otro.
- La **batería**, en los portátiles: una pila con el nivel de carga y el
  porcentaje. El relleno se pone verde mientras carga y rojo por debajo del
  15 %; con el cargador enchufado sale un rayo. El detalle, con `bateria`.
- El **indicador de red**: el símbolo de red si vas por cable y barras de señal si
  vas por WiFi. Un punto ámbar quiere decir que hay enlace pero todavía no
  dirección (DHCP), y uno rojo, que no hay enlace.
- **Fecha y hora**, en hora peninsular (UTC+1 con horario de verano). Para otra
  zona, escribe en `/etc/hora.conf` el desfase sobre UTC, por ejemplo `+0`, `-5` o
  `+5:30`; añade `ue` si sigue el horario de verano europeo (`+1 ue` es lo
  predeterminado).

**Fondo de pantalla:** el comando `fondo` lo cambia y el escritorio lo recoge solo
en un segundo, sin reiniciarse:

```sh
fondo                    # lista los fondos y marca el puesto
fondo ocaso              # incluidos: aurora, ocaso, oceano, bosque, grafito
fondo /ruta/foto.png     # una imagen PNG o PPM (se recorta para cubrir la pantalla)
fondo siguiente          # el siguiente (incluidos e imágenes de /share/fondos)
fondo ninguno            # sin fondo: el degradado del tema
```

JPEG no está soportado todavía; conviértela antes a PNG.
**Ctrl+Alt+Retroceso** (o **Ctrl+Alt+Supr**) recupera la consola si el gestor deja de responder (PS/2 y teclado USB); el kernel mata al dueño de pantalla y repinta la consola de texto.

Si ni eso responde, entra por SSH y mira el registro del kernel: mientras la pantalla está en modo gráfico, cada 5 s se apunta una línea `diag-entrada:` con lo que llega del teclado y del ratón (interrupciones, bytes del i8042, informes USB, eventos que entran y salen de la cola) y qué ejecuta cada CPU (`grep diag-entrada /var/log/kernel.log`).

El escritorio además **se vigila solo**: mientras tiene la pantalla promete al kernel una señal de vida cada pocos milisegundos y, si pasa **5 s** sin darla (se quedó bloqueado con un cliente que no lee, o girando), el kernel mata **sólo su grupo de procesos** y vuelve la consola de texto con la shell intacta. Después se relanza `soso-wm` normalmente. Lo mismo vale para cualquier programa que tome la pantalla completa (`soso-web --grafico` sin gestor) si llama a la señal de vida.

Si el escritorio (o cualquier programa a pantalla completa) **falla y se cierra**, la consola de texto vuelve sola y el teclado responde otra vez; no hace falta ninguna tecla. Si `soso-wm` dice `la pantalla ya la tiene otro programa`, es que otro proceso está en modo gráfico: ciérralo (o pulsa **Ctrl+Alt+Retroceso**) y vuelve a lanzarlo.

Arranque recomendado para navegar en ventana:

```text
soso-wm --ejecutar soso-web --grafico --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html
sosh -c 'soso-web --grafico --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html'
# o: soso-web --grafico https://example.com
```

`soso-web --grafico` intenta primero una ventana en `127.0.0.1:7430` (SHM + `DANIO`);
si no hay gestor, usa pantalla completa (`SYS_FB_SET_MODE`). La ventana incluye barra
**<<** (atrás), campo de URL e **Ir**; clic en enlaces; flechas / espacio para scroll;
**f** adelante en el historial; **q** salir.

Sal en el escritorio admite operadores `% & | ^ << >>`, el tipo `Bytes` y
`syscall(...)` en programas compilados para soso (véase [PLAN-SAL.md](docs/PLAN-SAL.md)).

### soso-web — navegador mínimo

```sh
soso-pkg instalar /share/paquetes/soso-web/1.0.2   # si no viene precargado en la imagen
soso-web https://example.com          # modo lectura (texto en consola; vía sosh / paquetes/comandos)
soso-web --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html
soso-web --grafico https://example.com  # ventana WM o pantalla completa
```

Tras abrir una página, el prompt `[soso-web]` acepta:

| Comando | Acción |
|---------|--------|
| `<n>` | Seguir el enlace numerado `[n]` |
| `u <url>` | Ir a otra URL (HTTPS) |
| `b` | Atrás |
| `q` | Salir |

Modo lectura: parseo HTML tolerante, sin JavaScript, word-wrap configurable
(`--ancho N`, default 72). Modo gráfico: navegador de lectura — bloques HTML,
enlaces clicables, **CSS en `<style>`** con layout **flex**, **grid**, **float**,
**position** y **@media** por ancho (sin animaciones ni hojas externas), imágenes
**PNG** locales o HTTPS (hasta 8, 256 KiB, lado 512 px),
formularios **GET/POST** urlencoded (campos de texto y botón), hasta **4 pestañas**
(fila superior: nueva, cerrar, cambiar) y **marcadores** en `/etc/web-marcadores`
(estrella en la barra; lista interna `soso:bookmarks`). Sin JavaScript ni hojas
externas. El paquete `soso-web` trae DejaVu en
`share/fonts/DejaVuSans.ttf` (`--fuente` para otra ruta; fallback `/lib/fonts/…`
si existe). Con gestor activo el WM compone la ventana; sin gestor, pantalla completa.
Prueba sin red: `share/ejemplo/web-prueba.html` del paquete (CSS, PNG y formulario GET).

### ask — preguntarle al modelo

```sh
ask ¿por qué el cielo es azul?
ask                                # modo interactivo
```

Escribe la pregunta detrás y ya está: **el texto llega al modelo tal cual se
escribió**, con comillas, tildes, `|`, `>` o lo que lleve. Delante, `ask` le
pone un turno de sistema: es el agente de soso y puede usar las herramientas
del sistema (`ls`, `cat`, `grep`, `wifi`, `ip`, `soso-update`, `soso-web`, …).
Si hace falta un comando, te lo da escrito; no inventa la salida. Con
`plantilla=crudo` ese turno no se añade. Antes de la respuesta
verás qué modelo está contestando (`ask: modelo qwen27-iq3 (plantilla chat, GPU)`),
luego `ask: generando...` y, mientras calcula, una ristra de puntos. Cuando
empieza el texto, los puntos paran: la respuesta no se mezcla con el diagnóstico.
**Ctrl-C** corta esa respuesta y vuelve al prompt; el modelo sigue cargado.

Las trazas de carga (prefetch, VRAM, capas, tok/s) van al canal de registro
(fd 3). Míralas con `log`, `log | grep askd` o
`grep askd /var/log/aplicaciones.log`; no salen en la consola ni en
`SOSOLOG.TXT`. El diagnóstico detallado de `soso-llm run` sigue en su stdout.

Si arrancas desde el live USB con **Mixtral** y no hay pool de VRAM
(`GPU presente sin pool de VRAM` / `pool VRAM=no`) — GPU Ampere cuyo booter
no llegó a montar el pool, o sin GPU —, `ask` corre en CPU: cada token
puede tardar **minutos**. No está colgado: los puntos siguen saliendo.
Para una respuesta ahora, sin reflashear:

```sh
ask :modelo tiny
ask hola
```

(`tiny` viaja siempre en el live, detrás del modelo grande.) O `:max 8` si
quieres quedarte en Mixtral pero cortar la espera.

Sin texto, `ask` abre su propio prompt y el modelo se carga **una sola vez** para
toda la sesión, así que a partir de la segunda pregunta la respuesta empieza
mucho antes.

El modelo vive en un servicio de máquina (`soso-llm askd` en `127.0.0.1:7420`):
consola, SSH y reconexiones comparten la misma carga. Solo se recarga al cambiar
de modelo (`:modelo` / `ask-modelo`), si el planificador necesita RAM, o al
apagar. Salir de sosh o cortar SSH **no** descarga el modelo.

```
$ ask
ask: modelo tiny, máx 128 tokens
ask: escribe la pregunta; «salir» o Ctrl-D para terminar
?> ¿cuánto es 2 > 1?
...
?> salir
$
```

Dentro del prompt, las órdenes empiezan por `:` para no chocar con el texto libre:

| Orden | Efecto |
|---|---|
| `:modelos` | Lista los modelos y marca el que se está usando |
| `:modelo <nombre>` | Cambia de modelo (lo recarga) |
| `:max <n>` | Cambia el máximo de tokens por respuesta |
| `:eco <texto>` | Devuelve el texto tal cual llegó, sin pasar por el modelo |
| `salir`, `exit`, Ctrl-D | Volver a sosh |

`:eco` sirve fuera del prompt igual (`ask :eco a|b>c "x"`) y es la forma rápida de
comprobar que la shell no ha tocado nada.

`ask` no lleva flags —todo lo que va detrás es la pregunta—, así que su
configuración vive en **`/etc/llm.conf`**:

```
# modelo=tinyllama    (sin fijar: el primero de /models)
max=128
temp=0.7
top_p=0.9
```

**Lo normal es no fijar `modelo`.** `ask` coge entonces el primero de `/models`,
y el empaquetado del live pone ahí el modelo de verdad por delante de los
sintéticos: en el pendrive sale ese, y en las imágenes de prueba sale `tiny`.
Fíjalo solo si tienes varios y quieres elegir, y hazlo con `ask-modelo` en la
máquina donde estés — si lo dejas escrito en la imagen y ese modelo no viaja en
ella, `ask` avisa en cada respuesta y usa otro.

#### La plantilla de chat (y por qué no hay que tocarla)

Un modelo de chat no se entrenó con texto suelto sino con turnos marcados. A
TinyLlama hay que darle esto:

```
<|user|>
hola</s>
<|assistant|>
```

Si se le manda «hola» a secas no ve una conversación: ve un fragmento de texto y
lo continúa, y la respuesta sale con pinta de novela a medias. **Eso ya está
resuelto y no hay que configurar nada**: la plantilla viaja dentro del modelo (la
guardan `convert-gguf` y `soso-hf pull` al convertirlo) y `ask` la aplica sola.

La clave `plantilla=` de `/etc/llm.conf` está para los casos raros:

| Valor | Efecto |
|---|---|
| sin poner | la que trae el modelo — lo normal |
| `crudo` | ninguna; el texto va pelado (para comparar) |
| `<\|user\|>\n{prompt}{eos}\n<\|assistant\|>\n` | ésa, pisando la del modelo |

`{prompt}` es la pregunta y `{eos}` el token de fin **del modelo**: es un token,
no las letras `</s>`, y ahí está el detalle que hace que funcione. Los saltos de
línea se escriben `\n`.

Se ignora en los modelos sintéticos (`tiny`, `tiny-moe`…): su tokenizador es el
byte-level de reserva, donde `<|user|>` no es un token sino nueve bytes de ruido.

Y una expectativa honesta: la plantilla arregla el **formato** —el modelo
contesta como asistente en vez de continuar un texto— no lo que sabe. TinyLlama
son 1.1B cuantizados y en español se le nota; en inglés responde bastante mejor.

### ask-modelo — elegir el modelo de `ask`

```sh
ask-modelo                  # lista los modelos y marca el actual
ask-modelo tiny-moe         # lo fija en /etc/llm.conf
```

Escribe solo la clave `modelo=` y respeta el resto del fichero.

Aviso con los modelos sintéticos: `tiny-moe` tiene un vocabulario de 64 tokens y
el tokenizador de reserva es byte a byte, así que casi cualquier texto se le sale
de rango. `ask` lo dice en vez de fallar sin explicación; usa `tiny` (vocabulario
256) o un modelo importado de verdad.

### soso-install — instalar soso en un disco

```sh
soso-install               # lista discos, su uso, y pide en cuál instalar
soso-install list          # lo mismo, sin preguntar
soso-install nvme1 --yes   # instalar en ese disco (id o nombre)
soso-install status        # estado de la entrada de arranque UEFI
soso-install nvme1 --borrar-modelos   # reinstalar sin conservar los modelos
```

Solo tiene sentido arrancando desde el pendrive live. Ver
[Instalar soso en un disco](#instalar-soso-en-un-disco-dual-boot-uefi).

El disco instalado usa **SosoFS v12**: permisos por programa y actualizaciones
que se deshacen solas si no arrancan. El pendrive live también es v12; no
hace falta convertir nada después.

**Reinstalar** conserva los modelos y las redes WiFi. Todo lo demás se borra:
programas, ajustes, `/home` y claves SSH. Sirve también para recuperar un disco
cuya partición de arranque está dañada o que se quedó a medio convertir.

Tres cosas que puede rechazar, y por qué:

- **Una actualización a medias en el live** (sólo en pendrives grabados con la
  0.5.2 o anterior; los de ahora no se actualizan, se graba uno nuevo).
- **Falta de sitio delante de los modelos.** Si los que hay no dejan espacio para
  el sistema, lo dice y ofrece `--borrar-modelos`.
- **Un destino que no sea NVMe**, o el propio disco de arranque. Con otro
  sistema operativo dentro hace falta `--force`.

### soso-resize — ampliar el disco de sistema

La imagen live empaqueta sosofs **compacto** (solo contenido + margen). Al
instalar, el espacio sobrante del NVMe va a la partición de **modelos**; el
rootfs sigue pequeño hasta que lo amplíes:

```sh
soso-resize              # cuánto ocupa rootfs/modelos y cuánto se puede mover
soso-resize rootfs +8G   # roba 8 GiB del margen libre de modelos
```

En un disco o un pendrive con SosoFS v12 no hace falta ni funciona: la partición
del sistema nace con su tamaño definitivo.

Solo funciona en pendrive live o instalación GPT con raíz v11 (no en QEMU virtio sin tabla
GPT: ahí el rootfs ya crece solo al arrancar si `SOSO_ROOTFS_SIZE` es mayor que
el empaquetado).

### soso-pkg — paquetes de aplicación

Instala y actualiza programas. Por defecto, los paquetes viven aislados en
`/var/paquetes/<nombre>/`; un paquete puede declarar `destino=sistema` para
instalar sus ejecutables `bin/` también en `/bin`. En ese caso `soso-pkg`
conserva el fichero anterior y lo restaura al desinstalar. Los comandos de
paquete también se pueden ejecutar desde **sosh** mediante el mapa de
`/var/paquetes/comandos`.

Si el propio sistema trae una versión **más nueva** del programa (por ejemplo
tras una actualización del sistema), el paquete no la sustituye: se queda la del
sistema, y `soso-pkg borrar` tampoco repone la versión antigua. Con la misma
versión, o si alguna no se puede leer, manda el paquete.

```sh
soso-pkg listar                      # instalados: versión que tienes y la publicada
soso-pkg buscar [texto]              # en todos los repositorios configurados
soso-pkg instalar demo               # desde los repositorios configurados
soso-pkg instalar /ruta/al/paquete   # directorio con paquete.txt (+ paquete.pack o ficheros sueltos)
soso-pkg actualizar                  # todos los instalados con versión remota mayor
soso-pkg borrar demo
```

`listar` consulta los repositorios y pone en columnas la versión instalada y la
disponible de cada paquete, marcando los que tienen versión nueva:

```
$ soso-pkg listar
Consultando las versiones publicadas…
PAQUETE   INSTALADA    DISPONIBLE
sal       0.7.1        0.8.1  ← hay versión nueva
salvi     0.3.0        0.3.0
Hay una versión nueva de sal: soso-pkg actualizar sal
```

Sin red, la columna DISPONIBLE sale como `?` y lo instalado se lista igual.
`buscar` da una línea por paquete con su última versión y, si lo tienes, la
que está instalada (`[instalada 0.1.16]`).

En una terminal, `soso-pkg` enseña lo que está haciendo en una sola línea que
se va reescribiendo: el índice que consulta, lo bajado de cada paquete con
porcentaje y velocidad, y los ficheros que lleva instalados. Al acabar cada
descarga deja una línea con el tamaño, el tiempo y la velocidad media
(`sal 0.7.1: 38,1 MB en 5,3 s (7,1 MB/s)`). Si la salida va a un fichero o una
tubería, sólo salen esas líneas finales.

Un manifiesto `SOSOPKG v2` puede declarar dependencias con restricciones SemVer,
por ejemplo `dep=soso-pkg >=0.3.0`. Se admiten versiones exactas, `=`, `>`,
`>=`, `<`, `<=`, `^`, `~` y conjunciones separadas por comas. Al instalar desde
el índice, el gestor resuelve e instala primero las dependencias; no permite
borrar ni degradar una versión que deje dependientes instalados incompatibles.
Los manifiestos v1 siguen siendo válidos y representan paquetes sin dependencias.

Configuración remota en `/etc/paquetes.conf`: `url=` es el repositorio de soso
y cada `origen=` añade otro, en orden de prioridad. El compilador **Sal** y el
editor **salvi** se publican en sus propios repositorios:

```text
url=https://raw.githubusercontent.com/demonodojo/soso/main/rootfs/share/paquetes
origen=https://raw.githubusercontent.com/demonodojo/sal/main/paquetes
origen=https://raw.githubusercontent.com/demonodojo/salvi/main/paquetes
```

Sin ninguna línea `origen=` se usan los de Sal y salvi igualmente;
`origen=ninguno` deja sólo el de soso. Un `/etc/paquetes.conf` de antes de
salvi (con sólo el origen de Sal) cuenta como el de fábrica: `soso-pkg` 0.4.7
en adelante le suma el de salvi sin que tengas que editarlo. Si hay el mismo paquete en dos repositorios gana la versión
más alta (y, si empatan, el que va antes), y las dependencias pueden venir de
otro repositorio. Un repositorio que no responde no impide usar los demás:
`soso-pkg` avisa con `sigo sin el origen …`. Con más de un repositorio, `buscar`
dice de cuál sale cada paquete.

Para probar sin red: `soso-pkg instalar /share/paquetes-prueba/v1` (fixture en la
imagen de prueba). El navegador **soso-web** suele venir precargado en
`/var/paquetes/soso-web/`; también puedes instalarlo con
`soso-pkg instalar /share/paquetes/soso-web/1.0.2`. Sin `--forzar` solo se instala una versión **mayor**; para
reinstalar o bajar versión, añade `--forzar`. `--origen DIR` usa un índice y
paquetes locales en lugar de HTTPS; se puede repetir para combinar varios.

En una instalación existente cuyo `/etc/paquetes.conf` aún no tenga `url=`,
configura el repositorio una vez y actualiza el gestor y el editor:

```sh
echo 'url=https://raw.githubusercontent.com/demonodojo/soso/main/rootfs/share/paquetes' > /etc/paquetes.conf
soso-pkg instalar soso-pkg
/var/paquetes/soso-pkg/bin/soso-pkg listar
soso-pkg instalar soso-ed
soso-pkg instalar sal
```

`sal` necesita `soso-pkg` 0.4.0 o posterior para encontrarlo (es el primero
que lee el repositorio de Sal); con un gestor anterior, instala antes
`soso-pkg`. La dependencia `soso-pkg >=0.3.0` de `sal` se resuelve desde el
repositorio de soso.

La orden con ruta absoluta ejecuta el gestor nuevo una vez; este activa en
`/bin` y `/lib/sal` los paquetes del sistema que el gestor anterior instaló
bajo `/var/paquetes`. Después puedes usar `soso-pkg actualizar sal` cuando
quieras renovar el compilador y sus componentes.

**OpenCode en Sal (`opencode-sal`, D12):** agente compatible con `opencode.json` y
coordinador de automejora dentro de soso. En el host: `cargo xtask pkg-pack opencode-sal`
(usa `../opencode-sal/build.sh`). En el guest:

```sh
soso-pkg instalar /share/paquetes/opencode-sal/1.0.0
opencode --version
opencode run --format json "tu prompt"
soso-improve-sal campana /var/self-improvement/campana
```

**salvi — editor vi:** vi escrito en Sal (repositorio hermano `salvi`). No viene
en la imagen; se instala como paquete de aplicación en `/var/paquetes/salvi/`
y sosh lo encuentra por `/var/paquetes/comandos`:

```sh
soso-pkg instalar salvi
salvi nota.txt          # salvi +N fichero abre en la línea N
```

Modos normal, inserción, visual (`v`, `V`) y `:` (`:w`, `:q`, `:wq`, `:s/a/b/g`,
`:set nu`…). La tty de soso no informa del tamaño: usa 80×24 salvo que
`LINES`/`COLUMNS` digan otra cosa o se cambie con `:set lines=N columns=N`.
Ctrl-C mata el editor (salvi no captura señales): sal con `:q`. En el
host, `cargo xtask pkg-pack salvi` compila `../salvi` y publica el paquete.

### socker — contenedores

Desde **soso 0.4.0** puedes crear contenedores con `socker` y gestionar
varios servicios con [Socker Compose](#socker-compose-c12). Para probarlo,
usa el ejemplo incluido en `/share/socker`.

Cada contenedor tiene su propia raíz `/`. Su capa de escritura se guarda en
`/var/contenedores/<nombre>/rootfs`. Al borrar el contenedor se eliminan
esa capa y sus registros. Los volúmenes conservan sus datos y `/models`
se comparte con el sistema. La interfaz pública usa `run IMAGE [COMMAND...]`, `create`, `start`, `exec`,
`ps`, `stop` y `rm`. `run` siempre crea un contenedor nuevo; `--name` es
opcional. Para reutilizar un contenedor parado se usa `start`, sin recrear
su raíz ni sus datos.

```text
socker run --name demo soso-minimal echo hola # crea «demo» y ejecuta echo dentro
socker run --name shell-demo soso-minimal    # una sosh dentro; «exit» para volver
socker run -d --name servidor soso-minimal mi-prog # en segundo plano; imprime el pid
socker create --name preparado soso-minimal echo hola
socker start -a preparado                   # ejecuta el comando guardado
socker exec servidor -- cat /etc/socker  # orden dentro de un contenedor activo
socker ls                           # contenedores y si tienen algo en marcha
socker logs servidor                # salida de un contenedor lanzado con -d
socker logs -f servidor             # seguirla en vivo hasta que el contenedor pare
socker ps [demo]                    # procesos: todos (sin nombre) o solo los del contenedor
socker parar servidor               # SIGTERM al grupo (con --forzar, SIGKILL)
socker borrar demo                  # se niega si hay algo en marcha, salvo --forzar
socker imagen instalar /tmp/mi-img  # publica la imagen en /var/imagenes/mi-img
socker run --name demo-img mi-img echo hola # con capa compartida de solo lectura
```

Imágenes integradas de `run`/`create`: `soso-minimal` (la shell y las
coreutils copiadas de `/bin`) o `scratch` (árbol vacío, para llenarlo
tras `create` copiando a `/var/contenedores/<nombre>/rootfs`); se admite
`--env CLAVE=VALOR` (repetible) y `--workdir DIR`. `start` usa los
argumentos, entorno y directorio guardados al crear el contenedor. Dentro, `SOCKER=<nombre>` está en el entorno y
`/etc/socker` dice el nombre.

Imágenes (C2): `socker imagen instalar <árbol>` copia ese directorio a
`/var/imagenes/<nombre>` y `socker run <imagen>` pone ese
árbol **debajo** de la raíz escribible del contenedor «en solo lectura». La
imagen se comparte entre contenedores sin copiarla: lo que se escribe dentro
aterriza en la capa de escritura de cada contenedor (la primera escritura
sobre un fichero de la imagen hace una copia al escribir), y borrar un
fichero de la imagen solo lo oculta dentro de ese contenedor, sin tocar la
imagen. Con una imagen local, la capa de escritura nace vacía. `socker borrar` borra solo la capa de escritura, nunca la
imagen compartida.

Construcción con `Sockerfile`:

```text
socker build -t mi-app .                 # lee ./Sockerfile y publica /var/imagenes/mi-app
socker build -f contenedor.socker -t mi-app ./fuentes
socker run --name app mi-app            # usa CMD si no se indica un programa
```

El dialecto de soso acepta `FROM`, `COPY`, `RUN`, `ENV`, `WORKDIR` y `CMD`,
con un solo stage. `FROM` puede ser `minima`, `scratch` o una imagen existente.
`COPY` toma rutas relativas al contexto y no admite subir con `..`; su destino
debe ser absoluto. `RUN` ejecuta `/bin/sosh -c` durante la construcción y la
imagen guarda `ENV`, `WORKDIR` y `CMD` como valores por defecto. `CMD` acepta
una lista JSON de argumentos o shell form. Las instrucciones no soportadas
dan error; no es una implementación compatible con Docker ni OCI.

Si repites `socker build` con la misma etiqueta, los contenedores nuevos usan
el resultado nuevo y los existentes conservan los ficheros con los que se
crearon. Si nada cambió, la imagen queda igual. Soso guarda la versión actual,
la anterior y las que use algún contenedor. Las demás se borran al reconstruir.
No hay caché de pasos: cada construcción repite todos los `RUN`. Una imagen
instalada con `socker image install` o `pull` no se puede reemplazar así.

Volúmenes persistentes gestionados por socker (C11):

```text
socker volumen crear datos
socker create --name mi-contenedor -v datos:/datos soso-minimal programa /datos/archivo
socker start -a mi-contenedor
socker rm mi-contenedor
socker volumen ls
socker volumen borrar datos
```

El volumen se guarda en `/var/volumenes/<nombre>/datos`, separado del `rootfs`
del contenedor; conserva sus datos al borrar y volver a crear contenedores.
`--volumen nombre:/ruta` conecta el volumen y queda guardado en el manifiesto
del contenedor. No se puede borrar mientras algún contenedor lo tenga asociado.
La ruta de montaje debe ser absoluta, normalizada y distinta de `/`. Los
volúmenes comparten el espacio disponible del sistema; `--disco` limita la
capa escribible del contenedor, no configura una cuota por volumen.

#### Socker Compose (C12)

Guarda los servicios de un proyecto en `socker-compose.yml`. En soso tienes
un ejemplo en `/share/socker` con dos servicios y un `Sockerfile`. El primero
escucha en el puerto TCP 18500 durante diez minutos. El segundo resuelve el
nombre del primero, guarda la dirección en el volumen y termina. Por eso es
normal que `ps` muestre `registro` parado.

```text
cd /share/socker
socker compose config
socker compose up -d
socker compose ps
socker compose logs servidor
socker exec demo-servidor socker-prueba resuelve servidor
socker run --name lector-demo -v demo-datos:/datos soso-minimal cat /datos/direcciones
socker rm lector-demo
socker compose down
```

El ejemplo usa este `socker-compose.yml`.

```yaml
name: demo
services:
  servidor:
    build: .
    ports:
      - "18580:18500/tcp"
  registro:
    image: minima
    depends_on: [servidor]
    volumes:
      - datos:/datos
    command: socker-prueba resuelve servidor >> /datos/direcciones
volumes:
  datos: {}
```

| Orden | Efecto |
|---|---|
| `socker compose config` | Valida el YAML y muestra el orden de arranque, los nombres, los puertos y los volúmenes. |
| `socker compose config --profiles` | Enumera los perfiles declarados. Usa `--profile NOMBRE` antes de la orden para activar uno. |
| `socker compose pull` | Descarga e instala las imágenes OCI ausentes que admite Soso. Conserva las etiquetas locales. |
| `socker compose build [servicio]` | Construye las imágenes, también las que ya existen. Los contenedores creados siguen con la versión anterior hasta el siguiente `up`. |
| `socker compose up -d --build` | Reconstruye las imágenes y recrea los servicios cuya imagen cambió. |
| `socker compose up` | Prepara imágenes y volúmenes y arranca los servicios en segundo plano. Acepta también `up -d`. Si repites la orden, arranca los que estén parados y recrea los que cambiaron. |
| `socker compose up -d --force-recreate [servicio]` | Recrea los contenedores aunque no hayan cambiado. Si indicas servicios, no toca sus dependencias. |
| `socker compose up -d --remove-orphans` | Borra además los contenedores del proyecto cuyo servicio ya no está en el fichero. También vale con `down`. No borra los servicios de un perfil inactivo. |
| `socker compose up --wait --wait-timeout 30` | Espera hasta 30 segundos tras el arranque a que las réplicas estén activas o sanas. |
| `socker compose up -d --scale worker=3` | Ajusta el número de réplicas. Al reducirlo conserva los volúmenes. |
| `socker compose create` y `start` | Crea sin ejecutar y arranca los contenedores ya creados, respectivamente. |
| `socker compose wait job` | Espera a todas las réplicas y devuelve el primer código distinto de cero. |
| `socker compose run --rm job` | Inicia las dependencias y ejecuta una instancia temporal. Con `--no-deps` omite las dependencias. Sin `--rm` conserva la instancia parada para su inspección y borrado con `socker rm`. |
| `socker compose exec --index 2 worker ls` | Ejecuta una orden en la segunda réplica. |
| `socker compose top` y `port api 8080` | Muestra los procesos o consulta el puerto publicado. |
| `socker compose kill -s TERM api` | Envía una señal al grupo del servicio. TERM y KILL cancelan los reintentos. |
| `socker compose rm job` | Elimina las réplicas paradas. |
| `socker compose ps` | Muestra el estado de cada servicio. |
| `socker compose logs` | Muestra stdout y stderr por separado. Usa `logs -f --index 2 worker` para seguir una réplica. |
| `socker compose stop` | Para los servicios en orden inverso y conserva los contenedores. |
| `socker compose restart` | Para y vuelve a arrancar el proyecto. |
| `socker compose down` | Para los servicios y borra sus contenedores, incluidos los logs y los ficheros de la capa escribible. Conserva imágenes y volúmenes. Con `down -v` borra además los volúmenes propios sin referencias. |

Puedes elegir otro fichero con `socker compose -f /tmp/app.yml config`.
El nombre del proyecto sale de `name` o del directorio del fichero. Para
cambiarlo usa `-p` y mantén ese nombre en las demás órdenes. Por defecto
los contenedores y volúmenes se llaman `proyecto-servicio` y
`proyecto-volumen`. Usa `container_name` para fijar el nombre del contenedor.
Tras cambiar el YAML, `.env` o un `env_file`, ejecuta `socker compose up -d`.
Compose para, borra y vuelve a crear sólo los servicios cuya configuración
cambió. Los volúmenes se conservan, pero se pierde lo escrito en la capa del
contenedor, así que guarda en volúmenes los datos que quieras conservar.
`start` y `restart` no recrean y fallan si la configuración cambió. `up` también
recrea un servicio si has reconstruido su imagen.
Al quitar un servicio, usa `--remove-orphans` para borrar su contenedor.
Ejecuta `down` antes de mover el fichero, porque su ruta identifica el proyecto.

Compose admite un subconjunto de YAML con mapas en bloque, listas con
guiones o entre corchetes, comillas y comentarios. Usa espacios para sangrar.

- Cada servicio necesita `image` (nombre local o `minima`) o `build`. El
  contexto de `build` se resuelve desde el directorio del YAML. También puedes
  indicar un mapa con `context` y `dockerfile` relativo al contexto. Si indicas
  ambos campos `image` y `build`, `image` da nombre al resultado. Las imágenes
  se reutilizan por nombre y origen. Para incorporar cambios del contexto usa
  `socker compose build` o `up --build`.
- `command` admite texto ejecutado por `sosh -c` o una lista de argumentos,
  por ejemplo `["/bin/echo", "hola mundo"]`. Si lo omites se usa el comando
  de la imagen. `environment` admite un mapa o una lista de `CLAVE=VALOR`.
  `working_dir` debe existir dentro del contenedor. Los límites opcionales
  son `mem_mib`, `cpu_pct` y `disco_mib`.
- `depends_on: [servidor]` fija el orden de lanzamiento. Para esperar a que
  el servicio esté listo, usa `condition: service_healthy` como en el ejemplo
  siguiente. Si la dependencia queda en `unhealthy`, falla el arranque y
  Compose para los servicios que inició en esa llamada.
- Cada proyecto tiene su propia red `default`. Usa el nombre del servicio
  (`servidor`) o del contenedor (`demo-servidor`) desde un servicio de la
  misma red. Si declaras `networks`, cada servicio se conecta a las redes de
  su lista. El acceso directo por IP y la resolución local de nombres de
  un servicio privado requieren al menos una red común. Para recibir tráfico
  desde fuera, publica `HOST:CONTENEDOR` en `ports`, con sufijo opcional
  `/tcp` o `/udp`. Para usar `network_mode: compartida`, omite `networks`
  y `ports`.
- Declara cada volumen en el mapa superior `volumes`. Con `datos: {}` Compose
  crea `demo-datos` en este ejemplo. Para conectar un volumen existente por
  su nombre exacto, escribe `external: true` en una línea sangrada debajo de
  su nombre.

#### Archivos y montajes de Compose

Puedes combinar varios ficheros con `-f base.yml -f local.yml`. Las rutas relativas parten del primer fichero. Las listas `entrypoint` y `command` sustituyen sus valores anteriores. Para ejecutar una tarea antes de otro servicio, usa `depends_on` con `condition: service_completed_successfully`. La tarea debe tener `restart: "no"` y todas sus réplicas deben terminar correctamente en 60 segundos.

En SosoFS clásico, el administrador puede exportar un directorio ya existente de solo lectura y conceder archivos individuales a un servicio. Guarda este ejemplo en `/var/socker-projects/demo/compose.yaml`. Crea antes el directorio exportado y el archivo `token` junto al YAML.

```yaml
services:
  app:
    image: minima
    command: [ls, /datos]
    volumes: [/var/socker-bind/demo:/datos:ro]
    secrets: [token]
secrets:
  token:
    file: ./token
```

El servicio recibe `/run/secrets/token`. Para `configs` el destino predeterminado es `/NOMBRE`. Sólo se acepta el modo 0444. Los archivos permanecen en el host. La aplicación puede leerlos, por lo que debe evitar imprimirlos. El sistema clásico requiere un host de confianza. Mientras un servicio usa un archivo, el host puede cambiar su contenido, pero no borrarlo ni renombrarlo. En la raíz experimental v12 no están disponibles, porque las versiones publicadas aún no arrancan contenedores sobre ella.

#### Reinicio, salud y variables en Compose

Puedes guardar `MENSAJE=disponible` en un fichero `.env` junto al YAML.
Compose sustituye `${MENSAJE}` en los valores y elementos de listas.
El entorno desde el que ejecutas Compose tiene prioridad sobre `.env`.
Si falta la variable, la orden falla. Usa `${MENSAJE:-listo}` para dar un
valor por defecto si falta o está vacía. Las comillas simples conservan el
texto literal y `$$` escribe un dólar. Para que un valor llegue al proceso,
inclúyelo en `environment` o en su comando.

```yaml
name: ejemplo
services:
  api:
    image: minima
    command: [socker-prueba, redext-escucha, 300]
    restart: always
    networks: [interna]
    environment:
      TEXTO: ${MENSAJE:-listo}
    healthcheck:
      test: [CMD, socker-prueba, env, TEXTO]
      interval: 5s
      timeout: 2s
      start_period: 1s
      retries: 3
  cliente:
    image: minima
    command: [socker-prueba, resuelve, api]
    networks: [interna]
    depends_on:
      api:
        condition: service_healthy
networks:
  interna: {}
```

Con `restart: always`, al terminar el grupo de procesos del servicio se
vuelve a ejecutar su comando. Si termina repetidamente, el intervalo de
reintento aumenta hasta 30 segundos. Sin esa opción, o con `restart: no`,
el servicio queda parado. Con `always`, si usas `socker parar ejemplo-api`,
el supervisor vuelve a arrancarlo. Para cancelar la supervisión usa
`socker compose stop` o `socker compose down`. Tras reiniciar Soso, `socker compose recover` recupera las instancias elegibles de otro arranque según `always` y `unless-stopped`. La recuperación automática requiere autorización al compilar el sistema. Consulta el [plan de Compose](docs/PLAN-DOCKER-COMPOSE.md).

`socker compose ps` muestra `starting` hasta que la sonda devuelve cero
(`healthy`) o acumula los fallos seguidos indicados en `retries`
(`unhealthy`). Una sonda posterior que tenga éxito recupera `healthy`.
El estado de salud por sí solo no reinicia el proceso. En este ejemplo la
sonda comprueba que se puede leer `TEXTO` dentro del servicio. Adapta la
orden a lo que necesita tu aplicación.

Usa `[CMD, programa, argumento]` para ejecutar directamente o
`[CMD-SHELL, "orden"]` o texto para usar `sosh -c`. Las duraciones admiten
enteros con `ms`, `s`, `m` o `h`, hasta 24 horas. Por defecto, la sonda
se repite a los 30 segundos, tiene 30 segundos de plazo y admite tres
fallos consecutivos. `start_period` permite ignorar los fallos iniciales.

#### Ejecutar una orden en un contenedor activo

`socker exec nombre [--] programa [argumentos]` usa el entorno, el directorio
de trabajo, las capas, los volúmenes, los límites y la red del proceso
principal. Comparte su espacio de PID y devuelve el código de la orden.
Si el contenedor está parado, la orden falla. Por ejemplo, con el proyecto
anterior en marcha puedes ejecutar `socker exec ejemplo-api socker-prueba env TEXTO`.

#### Límites y red de los contenedores

Límites (C1): `--mem MiB` pone un tope de memoria al contenedor — al
superarlo, los `sbrk`/`mmap` devuelven `ENOMEM` y **no** tumba el sistema.
`--cpu PCT` (1-100) deja al contenedor como mucho ese porcentaje de la CPU:
con dos contenedores compitiendo, el limitado rinde al menos un 30 % menos
que el libre. Quedan guardados en el manifiesto y se aplican en `run`.

IP propia (C5): `--ip A.B.C.D` da al contenedor su propia dirección IPv4
en la subred del host (p. ej. `--ip 10.0.2.16` en QEMU). Sus servidores
escuchan en ella aunque pidan `0.0.0.0`, así que **dos contenedores pueden
usar el mismo puerto hacia fuera a la vez** si tienen IPs distintas, y
otro contenedor (o el host) los alcanza por esa dirección. Dentro,
`netinfo` enseña la IP propia. Queda en el manifiesto (`ip=`) y se
conserva al usar `start`. La configuración de red predeterminada de
`run` y `create` es `--red propia`; `--red compartida` usa la IP del sistema.

Los contenedores con `--ip` o `--red propia` se pueden alcanzar por su
nombre desde soso. Por ejemplo, después de lanzar `servidor`, puedes conectar
a `servidor:8080` desde el sistema o desde otro contenedor. Al salir el
último proceso del contenedor, se liberan el nombre y la dirección.
Un segundo contenedor que solicite esa dirección mientras está en uso
recibe un error de dirección ocupada.

Con `--red propia`, el contenedor recibe una subred IPv4 virtual. `netinfo`
muestra su dirección y la puerta de enlace. El tráfico TCP y UDP de salida
usa la dirección del sistema. Para recibir tráfico desde la LAN, publica los
puertos TCP o UDP que necesites. Este ejemplo publica el puerto TCP 8080 del
contenedor como 8081 en la dirección del sistema.

```sh
socker run -d --name servidor --red propia -p 8081:8080 soso-minimal mi-prog
```

Puedes repetir `--publicar` con puertos distintos en ambos extremos. La
configuración se guarda para los siguientes `socker start servidor`.
Para UDP, usa `--publicar-udp HOST:CONT`; el proceso debe ligar el puerto
interno indicado. Las respuestas vuelven al último cliente que haya mandado
un datagrama a esa publicación.
`--red compartida` vuelve a la red del sistema y elimina las publicaciones
guardadas. Elige entre `--red propia` y `--ip` al configurar el contenedor.

Cuota de disco (C4): `--disco MiB` limita lo que ocupa la **capa de
escritura** del contenedor (la imagen de solo lectura no cuenta). Al
llenarla, las escrituras dentro del contenedor reciben `ENOSPC` («sin
eespacio») en vez de seguir creciendo, y el sistema sigue vivo. Sin
`--disco` no hay límite, como en el host. Queda en el manifiesto
(`disco_mib=`) y se conserva al arrancar de nuevo el contenedor.

Vista de PIDs: dentro del contenedor, el primer proceso es el **PID 1** y
sus hijos reciben 2, 3, … (`ps` y `getpid` muestran esos números). Un `kill`
a un PID del host desde dentro devuelve `ESRCH` («no existe»). `socker parar`
mata el **grupo** del contenedor, no solo su proceso principal, así que no
quedan hijos vivos al parar un lanzador con trabajos lanzados. Si ejecutas
otra orden en primer plano mientras el contenedor sigue en segundo plano,
`socker parar` sigue actuando sobre el grupo en segundo plano.

Un programa que no esté **dentro** del contenedor no se encuentra aunque exista
en el sistema: `socker run soso-minimal soso-llm` dice «no existe dentro de» y sale
con 127. Los errores del propio `socker` salen con **125**; el resto de códigos
son los del programa de dentro.

La NIC, la pantalla, la GPU y `/models` se comparten con el sistema.
Cada contenedor tiene su propio bucle local `127.0.0.1`. Dos contenedores
pueden escuchar en el mismo puerto de sus respectivos bucles locales. La salida de `-d` se
ve con `socker logs` al terminar el programa, en vivo con
`socker logs -f` (también `--seguir`).
El plan está en `docs/PLAN-CONTENEDORES.md`.

### soso-update — actualizar soso instalado

Comprueba y aplica releases publicadas en GitHub (`demonodojo/soso`):

```sh
soso-update estado              # medio de arranque, versión rootfs, kernel y buzón ESP
soso-update comprobar           # compara con la última release
soso-update aplicar             # descarga e instala (rootfs + kernel)
soso-update revertir            # vuelve a la versión anterior (reinicia después)
```

Opciones útiles: `--detalle` (o `-v`: origen, builds, perfil y la lista de
ficheros que cambian), `--traza` (cada paso de red, para diagnosticar una
descarga que se para), `--forzar` (reinstala aunque la versión no suba), `--sin-kernel`
(solo `/bin`, `/etc`, `/lib`), `--local /ruta` (artefactos locales, sin red),
`--channel dev|stable|<etiqueta>`.

El cliente `soso-update` también está disponible como paquete de sistema. En
una instalación existente puedes incorporarlo al gestor con
`soso-pkg instalar soso-update` y actualizarlo después con
`soso-pkg actualizar soso-update`. Esto actualiza el cliente; las releases del
sistema siguen aplicando kernel y rootfs mediante la transacción OTA recuperable.

`comprobar` y `aplicar` miran antes si el catálogo tiene un `soso-update` más
nuevo y te preguntan si quieres instalarlo; si aceptas, sigue la versión nueva
con la misma orden. Sin nadie que conteste (un guion, o una orden suelta por
SSH) sólo avisan; `--cliente-nuevo` lo acepta sin preguntar. Con `--local` no se
mira, salvo que indiques un catálogo con `--catalogo DIR`.

Sin `--forzar`, `aplicar` sólo instala una versión mayor, la misma release
cuando algo instalado no coincide con ella (la repone) o la misma versión
republicada con una fecha posterior a la tuya. Si la release es más antigua, o
es otro build de tu misma versión sin fecha posterior, `comprobar` te avisa de
que `aplicar` no la instalará, y `aplicar` se detiene sin tocar nada.

**De dónde baja.** `comprobar` lo dice en la primera línea, con el motivo. El
orden es, de más fuerte a menos:

1. `--local DIR` — ni red ni canal.
2. `--channel X` en la orden.
3. `url=` de `/etc/actualiza.conf` — tu espejo.
4. `channel=` de `/etc/actualiza.conf`.
5. `stable`.

Que `--channel` gane al `url=` del fichero es a propósito: pedir un canal a mano
y que te sirvan otro sitio sin avisar es peor sorpresa que ignorar el espejo en
esa ejecución. En el fichero se admiten espacios (`channel = dev`) y `#` para
comentarios.

**Qué se comprueba antes de bajar nada.** La release declara para qué sirve
—arquitectura, perfil de drivers, ABI, formato del sistema de ficheros y qué
versión mínima de arranque exige— y `soso-update` la rechaza si no encaja con tu
máquina; en particular, si no trae el driver del disco desde el que arrancas.
Una release antigua, sin esa declaración, también se rechaza.

**Qué no viaja en una release:** tus claves (`ssh_host_key`, `ssh_host_mldsa`,
`authorized_key`, `authorized_mldsa`),
tu configuración de `/etc`, los logs de `/var/log`, las cachés y el estado de una
actualización a medias. Se preservan; la actualización no los toca.

**Cómo se instala ahora.** `soso-update aplicar` ya **no escribe** `/bin` ni
`/lib`: prepara la actualización y la deja lista. La instala el propio arranque
siguiente, antes de cargar nada más, y mientras tanto puedes seguir usando la
versión de siempre. Por eso el comando termina diciendo «reinicia para instalar».

Antes de preparar nada guarda una **vuelta atrás verificada** de la versión que
tienes. Si no puede guardarla entera, **no actualiza**: prefiere no tocar el
sistema a dejarte sin camino de regreso. `soso-update estado` te dice a qué
versión puedes volver y si esa copia está comprobada.

Si el arranque nuevo no llega a funcionar, el siguiente encendido **deshace la
actualización solo** y vuelve a dejarte la anterior: programas, ficheros
retirados y número de versión. No hay que pedir nada ni acertar con ninguna
tecla. Y si lo que falla es la propia vuelta atrás —una copia que ya no cuadra
con su hash—, el arranque se planta y lo dice en vez de dejarte media versión
puesta: entonces toca el USB live.

**Qué está probado y dónde.** Todo lo de esta sección se comprueba en cada
`cargo xtask test-update`, con las averías provocadas a mano: una actualización
cuyo `/bin/init` no arranca, una copia de seguridad corrompida, un corte de
corriente justo entre las dos anotaciones de la confirmación, y una cadena de
tres versiones con vuelta a la del medio. Lo que **todavía no** está probado en
una máquina de verdad es la descarga larga por WiFi y el menú de arranque de una
placa concreta; eso va aparte.

**Volver a mano, aunque ya funcione.** `soso-update revertir` te enseña de qué
versión a cuál vas, **relee la copia guardada para comprobarla** antes de
prometer nada y te deja cancelar: si dices que no, no se escribe nada. Cuando
aceptas, no toca el sistema en caliente —sustituir programas por debajo de los
que están corriendo es justo lo que no hay que hacer—; lo apunta y **la vuelta
atrás la hace el arranque siguiente**, kernel y rootfs juntos.

**Si ni siquiera arranca.** En el menú de arranque del firmware (el de F12, F8 o
Esc según la placa) hay una segunda entrada, **«soso — recuperar versión
anterior»**. Arrancar por ahí pide la vuelta atrás sin necesitar init, ni sosh,
ni red: el shim anota la petición en la ESP y ese mismo arranque restaura la
pareja anterior, después de comprobar la copia entera. Si no consta ninguna
copia guardada, lo dice en pantalla y sigue arrancando con normalidad en vez de
intentar nada a ciegas.

**Si tu soso es de antes.** Una instalación hecha con un USB antiguo se
actualiza, pero **sin vuelta atrás**: le faltan en la ESP los huecos donde se
apunta la decisión. `soso-update transicion` te dice qué tiene y qué le falta, y
distingue lo que impide la vuelta atrás de lo que sólo conviene. Si falta lo
importante, `aplicar` no actualiza y lo dice antes de descargar nada.

Para arreglarlo no hace falta reinstalar ni perder modelos, datos ni
configuración: arranca el **USB live nuevo**, mira el número de tu disco con
`soso-install` y lanza `soso-update transicion --disco <n>`. Reinicia con el USB
puesto: el arranque siguiente crea los huecos que falten, pone al día el
cargador y registra la entrada «soso — recuperar versión anterior». Después
quita el USB y arranca normal; a partir de ahí las actualizaciones ya son
recuperables. Tiene que ser desde el live porque es el que trae el código nuevo.

**Si una máquina ya no arranca.** Desde el USB live, `soso-update recuperar`
recorre los demás discos y te dice de cuáles puede recuperar algo: qué versión
tienen, a cuál pueden volver y si esa copia está **comprobada** (la relee
entera, no se fía del registro). Con `--pedir` deja apuntada la vuelta atrás en
ese disco y la hace su propio arranque siguiente; quita el USB y enciende
normal. Si lo que está roto es el kernel de esa máquina y no llega a arrancar,
esto todavía no basta — está anotado como pendiente.

El cliente de rescate del USB live se conserva en la imagen base; no depende de
que esté instalado el paquete `soso-update` del sistema averiado.

**Pasar el disco a SosoFS v12 (experimental).** `soso-update convertir
--experimental` deja pedida la conversión del disco del sistema. Reinicia con
`reboot`: el arranque siguiente la hace, sin USB, y vuelve a reiniciar solo; no
apagues la máquina mientras lo pone en pantalla. Los datos, los modelos y la
configuración se conservan. Si se corta la luz o v12 no llega a la shell, el
arranque siguiente devuelve el disco a v11 como estaba antes de convertir, y lo
que se hubiera escrito en v12 durante esa prueba se pierde. `soso-update estado`
dice en qué punto está y `soso-update convertir --cancelar` retira la petición
si aún no has reiniciado.

No la uses todavía en una máquina que necesites: cuando v12 arranca bien **ya no
se puede volver a v11**, y por ahora sólo se ha probado en QEMU, sin una GPU
NVIDIA real. Con v12, algunas órdenes piden permiso con `capa` (GPU, modelos,
audio y actualizaciones); cada apartado lo indica. `socker` todavía no lanza
contenedores en v12 en las versiones publicadas. Hace falta además soso instalado en un NVMe. En las instalaciones
antiguas la partición del sistema no está alineada a 4 KiB: la máquina la alinea
primero y reinicia una vez más. Para eso necesita tanto espacio libre como datos
haya en el sistema (los modelos no cuentan); si no lo hay, lo dice en
`soso-update estado` y no cambia nada. Si se corta la luz mientras alinea, el
sistema sigue como estaba y puedes volver a pedirla.

Después de estrenar v12, el arranque siguiente prepara la partición de arranque
para las actualizaciones y reinicia una vez más por su cuenta. Las copias de
versiones anteriores de v11 quedan en `/var/lib/soso-update-v11`; ya no sirven
para volver atrás y se pueden borrar. A partir de ahí
se actualiza como siempre, pero por SSH hay que pedir el permiso en cada orden:

```
capa SystemUpdate -- soso-update comprobar
capa SystemUpdate -- soso-update aplicar
reboot
```

La máquina reinicia sola un par de veces mientras instala. Si la versión nueva
no llega a funcionar, vuelve a la anterior por sí misma al volver a encenderla.

Para volver a mano a la versión anterior, aunque la actual funcione:

```
capa SystemUpdate -- soso-update revertir
reboot
```

Comprueba antes la copia guardada y te deja cancelar. La vuelta se instala como
una actualización más: se prueba al arrancar y, si esa versión ya no funciona,
sigues en la que tenías. Repetir `revertir` después te devuelve a la más nueva.
Sólo se guarda una versión anterior. Los programas que instalaste o actualizaste
después se conservan, salvo los que trajo esa misma actualización: ésos vuelven
a como estaban y la orden te dice cuáles.

En v12 sólo se instala un kernel firmado por soso. Y antes de dar por buena una
versión nueva, el arranque de prueba comprueba que con ella se podría volver a
actualizar; si no, se deshace.

**Mientras hay una actualización armada.** Desde que `aplicar` guarda la copia
de vuelta atrás y hasta que reinicias, los programas y bibliotecas del sistema
(`/bin`, `/lib` y la parte de `/etc` que trae la release) **no se pueden
escribir**: si algo los cambiara por debajo, volver atrás no te devolvería a un
estado que existió, te machacaría ese cambio. Intentarlo dice «hay una
actualización en curso; esa ruta no se toca hasta reiniciar». Leerlos, ejecutarlos
y usar el ordenador normal sigue igual, y tus ficheros, tu configuración
(`/etc/wifi.conf`, `/etc/llm.conf`…), `/var` y `/tmp` siguen siendo tuyos. Un
segundo `soso-update aplicar` te lo dice en vez de ponerse a armar encima.

**Si se corta a mitad.** La descarga va a un área de preparación dentro del
disco (`/var/lib/soso-update/`), no directamente a `/bin` y `/lib`: mientras
baja, tu sistema sigue siendo el de siempre. Si se corta la red o reinicias,
vuelve a lanzar `soso-update aplicar` y **sólo bajará lo que faltaba** — lo ya
descargado se conserva verificado. Si entretanto se publica otra release, lo
guardado no se reutiliza y se empieza de nuevo, porque los datos de una no
sirven para la otra.

Antes de bajar nada comprueba que hay sitio para preparar la actualización **y
para poder deshacerla**; si no lo hay, lo dice y no empieza.

**Confianza.** Las releases todavía **no van firmadas**: la integridad la dan los
hashes del manifiesto y el HTTPS contra el origen, lo que detecta corrupción pero
no protege de quien controle ese origen. Poner un `url=` en
`/etc/actualiza.conf` es, por tanto, una decisión de confianza.

**Solo se descarga lo que cambia.** `aplicar` compara cada fichero instalado con
el hash del manifiesto y pide por HTTP `Range` únicamente los tramos del pack que
cubren los ficheros distintos, agrupando los que están cerca para no repetir
handshakes TLS. El kernel se salta entero si el que ya tienes es el que pide el
manifiesto. Una actualización que solo toca un par de programas baja unos pocos
MB en vez del pack completo:

```
$ soso-update comprobar
Buscando actualizaciones en github.com/demonodojo/soso…
Instalada:  soso 0.3.60 (4 dic 2026)
Disponible: soso 0.3.62 (5 dic 2026)
Comparando tu sistema con la versión publicada (2846 ficheros)…
Hay una versión nueva.
Hay que descargar 69,7 MB:
  · el kernel (5,8 MB)
  · 64 ficheros del sistema que han cambiado (63,9 MB)
  (sólo lo que cambia: la versión entera ocupa 733,6 MB)
Para instalarla: soso-update aplicar
  Descarga ahora; la instalación se hace al reiniciar, y si el arranque
  nuevo falla la máquina vuelve sola a 0.3.60.
  Qué ficheros cambian: soso-update comprobar --detalle
```

`comprobar` no descarga nada: solo trae el manifiesto y te dice el tamaño real
de la actualización antes de lanzarla.

Si el manifiesto se rechaza, tanto `comprobar` como `aplicar` muestran el motivo
antes del mensaje de error: el campo y la línea ilegibles, una ruta no permitida,
un hash mal formado o el fichero que supera el límite del cliente, con su tamaño
y el máximo admitido. Conserva esas líneas junto con el origen y la versión
instalada para diagnosticarlo. Con `--local` se lee el manifiesto completo,
también cuando supera los 256 KiB.

Tras `aplicar`, **reinicia** para que el cargador aplique el kernel nuevo.
Si el arranque falla, el siguiente reinicio restaura el kernel anterior: la
copia queda en `SOSOKRN.BIN` y el estado en `SOSOKRN.MET`, en la partición de
arranque. `SOSOKRN.BIN` tiene que seguir midiendo 64 MiB. El cargador ya no lo
recorta, y si una versión anterior lo dejó corto el kernel lo repone al
arrancar. No hace falta el USB live.

**Rootfs:** la actualización es por fichero (solo baja lo que cambia). Si
`aplicar` se interrumpe, el progreso queda en `/etc/actualiza.estado` para
reintentar. De los ficheros que la versión nueva reemplaza o retira **sí** queda
copia verificada (el punto de vuelta atrás, en `/var/lib/soso-update/`), que es
lo que hace posible `revertir` y la entrada de rescate.

La versión del sistema está en `/etc/soso-release`; el kernel la muestra al
arrancar (`soso 0.2.2 (build)`).

Ver también [Instalar soso en un disco](#instalar-soso-en-un-disco-dual-boot-uefi)
(sección «Actualizaciones de kernel»).

### soso-hf — descargar modelos desde Hugging Face

```sh
soso-hf search tinyllama
soso-hf list org/repo
soso-hf pull org/repo --file modelo.Q4_K_M.gguf --name mi-modelo
soso-hf import /var/modelo.gguf --name mi-modelo   # un GGUF que ya está en soso
soso-hf rm mi-modelo                               # sólo con SosoFS v12
```

`pull` descarga el GGUF por HTTPS, lo convierte al formato `.som` e importa el
modelo en `/models/` sin reiniciar. Requiere red y espacio en el disco de modelos.

`rm` borra el modelo para siempre y deja su espacio libre para el siguiente. Si
algún programa lo está usando, no lo borra: `ask` mantiene cargado el último
modelo que usó, así que cambia antes a otro con `ask :modelo`.

En un disco con SosoFS v12, `pull`, `import` y `rm` necesitan permiso:

```sh
capa ModelStore -- soso-hf pull org/repo --file modelo.Q4_K_M.gguf
```

Detalle en [Descargar desde Hugging Face (guest)](#descargar-desde-hugging-face-guest).

---

### Sal — programar utilidades

Las imágenes preparadas con `cargo xtask sal-build` incluyen **sal** y
**sal-contar**. En instalaciones existentes, actualiza primero `soso-pkg` y
después instala o actualiza el paquete `sal`; contiene el compilador, backend
LLVM y SDK juntos. Puedes compilar y ejecutar programas dentro de soso sin red:

```sh
cd /tmp
echo "fn main() -> Int" > hola.sal
echo "    42" >> hola.sal
sal build hola.sal -o /tmp/hola
/tmp/hola
sal run hola.sal
```

El ejemplo devuelve `42`; la shell muestra ese código. Edita `hola.sal` con
`soso-ed` y repite `sal build` o `sal run` para recompilarlo. En el editor, usa
las flechas para moverte, `Ctrl-S` para guardar y `Ctrl-Q` para salir; el área
de texto se ajusta a las filas de la terminal y se desplaza al mover el cursor.
Para pasar argumentos,
usa `sal run programa.sal -- "dos palabras"`. Los ejemplos están en
`/usr/share/sal/` y el SDK en `/lib/sal/`.

```sh
echo hola > nota.txt
sal-contar nota.txt
```

Muestra `bytes=5 lineas=1`. El segundo total cuenta saltos de línea LF; una
última línea sin salto no lo incrementa. Acepta texto UTF-8 sin NUL. Un archivo
inexistente, ilegible o inválido devuelve error; sin el argumento de ruta
muestra la sintaxis. Esta versión usa CPU; GPU, TPU e instrumentación producen
un diagnóstico de opción no soportada.

Construcción desde Linux y seguimiento del port: [PLAN-SAL.md](docs/PLAN-SAL.md).

## Estructura del disco

Tras el arranque, el filesystem **sosofs** expone al menos:

```
/
├── bin/          # Programas del sistema (init, sosh, soso-llm, soso-update, soso-pkg, …)
├── etc/
│   ├── soso-release    # Versión instalada (version/build/fecha)
│   ├── actualiza.conf  # URL de releases para soso-update
│   ├── llm.conf        # Modelo y límites de `ask` (ver ask-modelo)
│   ├── voz.conf        # Modelo ASR, idioma, VAD
│   ├── wifi.conf       # hasta 4 redes WiFi (alternativa a SOSOWIFI.TXT en ESP)
│   ├── red.conf        # dirección fija (la crea `ip estatica`)
│   ├── notifybug.conf  # repo y token PAT para notifybug (local, no OTA)
│   ├── motd            # Mensaje de bienvenida
│   ├── authorized_key      # Clave pública ed25519 autorizada (32 bytes)
│   ├── authorized_mldsa    # Opcional: clave pública ML-DSA-65 (1952 bytes)
│   ├── ssh_host_key        # Semilla host key ed25519 (32 bytes)
│   └── ssh_host_mldsa      # Semilla host key ML-DSA-65 (32 bytes)
├── lib/
│   ├── firmware/       # Firmware WiFi, NVIDIA GSP, …
│   └── fonts/          # TTF del sistema (legacy; el paquete soso-web trae la suya)
├── models/       # Modelos LLM y ASR (disco sosomfs, solo lectura)
│   ├── tiny/             # Modelo sintético denso (4 capas)
│   ├── tiny-moe/         # Modelo MoE sintético (4 expertos, top-2)
│   ├── whisper-tiny/     # ASR Whisper (live con fetch-whisper)
│   └── …                 # Modelos importados (soso-hf, mkfs, …)
├── share/socker/        # Ejemplo de Socker Compose y Sockerfile
├── var/
│   ├── contenedores/     # Contenedores y logs de Socker
│   ├── imagenes/         # Imágenes locales
│   ├── volumenes/        # Volúmenes persistentes de Socker
│   ├── paquetes/         # Apps instaladas (p. ej. soso-web) + comandos para sosh
│   ├── log/              # Logs persistentes en instalación (kernel, apps, OTA)
│   └── actualiza-prueba/ # Solo en imágenes de prueba (E2E actualización)
└── hola.txt      # Fichero de ejemplo
```

El mensaje de bienvenida (`/etc/motd`) se muestra al conectar por SSH.

Los cambios que hagas con `mkdir`, redirecciones (`>`, `>>`) o escritura desde
userspace se persisten en el disco virtual entre arranques (sosofs copy-on-write).
Los ficheros bajo `/models/` viven en un disco aparte y no se modifican desde sosh.

---

## Dispositivos USB: enchufar y desenchufar

Teclados, ratones, hubs y pendrives se pueden enchufar y desenchufar con soso
en marcha. soso mira el bus cada cuarto de segundo; un dispositivo nuevo queda
listo en menos de un segundo. El registro del kernel apunta cada cambio
(`grep usb: /var/log/kernel.log`):

```
usb: teclado conectado 046d:c31c en puerto 3
usb: pendrive montado en /media/usb0 (Fat32, etiqueta «DATOS»)
usb: desmontado /media/usb0
```

### Pendrives de datos

Un pendrive con **FAT12, FAT16 o FAT32** (lo normal de fábrica hasta 32 GB, con
o sin tabla de particiones MBR/GPT) se monta solo en `/media/usb0`; el siguiente
en `/media/usb1`, y así. Se lee y se escribe con los comandos de siempre:

```sh
ls /media/usb0
cp /media/usb0/foto.jpg /tmp/
echo hola > /media/usb0/nota.txt
mkdir /media/usb0/copias
mv /media/usb0/nota.txt /media/usb0/copias/
```

Los nombres largos y con tildes funcionan, y no se distinguen mayúsculas de
minúsculas (`cat /media/usb0/LEEME.TXT` y `cat /media/usb0/leeme.txt` abren el
mismo fichero), como en Windows.

**Se puede sacar sin desmontar.** Cada operación que escribe deja el pendrive
en orden antes de terminar, así que basta con que no haya una copia a medias.
Un programa que tuviera un fichero abierto en él recibe un error de E/S.

Lo que no se puede (todavía):

- **exFAT y NTFS** no se montan (muchos pendrives de 64 GB o más vienen en
  exFAT). El registro lo dice: `usb: el pendrive (disco 2) es exFAT; soso sólo
  monta FAT12/16/32`. Formatéalo en FAT32 desde otro sistema.
- `mv` entre el pendrive y el disco de soso no funciona: usa `cp` y luego `rm`.
- Ficheros de más de 4 GiB (límite de FAT).

### El pendrive del live

Con una raíz SosoFS v12 (el pendrive live y los discos instalados con él)
`/media` todavía no está disponible.

Si arrancaste desde el **pendrive live**, ése no se monta en `/media`: es el
disco del sistema. Si se sale, lo que se lea o escriba en el sistema falla
hasta que vuelva a entrar; al volver, soso comprueba que es el mismo pendrive y
sigue. Uno distinto se trata como pendrive de datos. En un soso **instalado**
(arrancado desde el disco interno), un pendrive enchufado desde el principio
también es de datos y se monta.

---

## Kernel-shell de emergencia

Si la shell de usuario no está disponible (por ejemplo, tras un `exit 0` de sosh),
el kernel ofrece una consola de diagnóstico con prompt:

```
soso>
```

Comandos principales:

| Comando | Descripción |
|---|---|
| `help` | Lista todos los comandos |
| `dmesg` | Log del kernel (incluye trazas de arranque que ya no se pintan en pantalla); paginado (espacio/enter = más, `q` = salir); el FB solo muestra ~40 líneas |
| `dmesg save` | Persistir el log ahora: `/var/log/kernel.log` y, en live, `SOSOLOG.TXT` (también se hace solo cada ~2 s) |
| `logfs` | Estado de los logs de `/var/log`: bytes escritos, perdidos y fallos por flujo |
| `ls [ruta]` | Listar directorio (por defecto `/`) |
| `cat <ruta>` | Mostrar un fichero (`cat -` lee stdin, para pipelines) |
| `stat <ruta>` | Metadatos de un fichero o directorio |
| `write <ruta> <texto>` | Crear o sobrescribir un fichero |
| `mkdir <ruta>` | Crear un directorio |
| `rm <ruta>` | Borrar un fichero o directorio vacío |
| `df` | Espacio libre en el disco |
| `spawn <elf> [args]` | Lanzar un programa ELF manualmente |
| `ps` | Listar procesos |
| `uptime` | Tiempo desde el arranque |
| `mem` | Memoria física libre |
| `kbd` | Estado del teclado; `kbd es` / `kbd us` cambia el mapa |
| `halt` | Apagar |
| `reboot` | Reiniciar |

La kernel-shell también incluye comandos de bajo nivel para depuración (`hwscan`,
`blk`, `blkread`, `blkwrite`, `pf`, `panic`). Están pensados para desarrollo,
no para uso habitual.

### Autodescubrimiento de drivers (`hwscan`)

El comando **`hwscan`** enumera dispositivos PCI y muestra qué driver los
atendería y si está compilado en el kernel actual. Una línea por dispositivo:

```
drv: bb:dd.f VVVV:DDDD nombre-driver compilado|ausente clase cc:ss:pi texto
drv: bb:dd.f VVVV:DDDD sin-driver   desconocido        clase cc:ss:pi texto
```

Los tres estados:

| Estado | Significa |
| --- | --- |
| `compilado` | Hay driver y está en este kernel |
| `ausente` | soso conoce el driver, pero esta imagen no lo lleva |
| `desconocido` | Ningún driver reclama el dispositivo |

Al final del informe, cada controlador de red (clase PCI `02`) que nadie
reclama sale destacado:

```
hwscan: RED SIN DRIVER 00:1f.6 8086:15fc (ethernet)
```

Ese `VVVV:DDDD` es lo que hace falta para decidir si basta con ampliar la lista
de IDs de un driver existente o si hay que portar uno nuevo.

El informe se imprime por serie **en cada arranque del pendrive live**, y se
guarda además en **`SOSODRV.TXT`** en la ESP (junto a `SOSOLOG.TXT`). En un
**disco instalado** (NVMe), soso guarda el inventario en **`/etc/soso-hw`** al
escanear (también en el live, y el clon lo lleva al disco); en arranques
siguientes **no repite** el informe ni reescribe `SOSODRV.TXT` mientras no
aparezcan dispositivos PCI nuevos ni cambie el número de CPUs (quitar el
pendrive o un disco extra no cuenta como cambio). Si cambias tarjeta,
GPU o CPU, o quieres forzar un nuevo escaneo:

```sh
echo force > /etc/soso-hw
halt
```

También puedes usar `hwscan` en la kernel-shell (`soso>`). Desde el PC de
desarrollo, con el pendrive puesto:

```sh
cargo xtask sosolog --drv           # informe hwscan del último arranque
cargo xtask sosolog --drv /dev/sdX  # ESP concreta
```

Y para recalcular el perfil de drivers a partir de él:

```sh
cargo xtask fit-drivers /ruta/a/SOSODRV.TXT
# o actualizar solo la ESP del pendrive:
cargo xtask fit-drivers target/SOSODRV.TXT --esp /dev/sdX
```

### Logs persistentes en disco (`/var/log`)

Con sosofs montado, el kernel guarda tres registros dentro del sistema de
ficheros, así que **sobreviven al reinicio** y se leen con las herramientas de
siempre (`cat`, `grep`, `tail`) desde la consola o por SSH:

| Fichero | Contenido |
|---|---|
| `/var/log/kernel.log` | La consola del kernel: lo mismo que `dmesg`, desde el primer mensaje del arranque |
| `/var/log/aplicaciones.log` | Los registros de fd 3 (`askd`, actualizaciones, …), con sello de tiempo, pid y binario |
| `/var/log/actualizaciones.log` | Qué le hace el kernel a los huecos de actualización de la ESP |

```sh
tail /var/log/kernel.log
log | grep askd
grep askd /var/log/aplicaciones.log
sosolog                       # persistir ahora, sin esperar
```

Cada arranque empieza con una cabecera que lo identifica, para poder separar en
un fichero acumulado lo que pasó en cada uno:

```
=== soso 0.2.2 arranque 5056f5e969534eb3 flujo kernel.log monotónico 58021ms fecha 2026-09-16T12:03:58Z ===
```

La fecha sólo aparece si el reloj de la máquina es utilizable; sin RTC válido se
omite en vez de inventarla. El volcado es diferido (cada ~2 s, por lotes) y
también ocurre al apagar con `halt`. Cada fichero crece hasta 1 MiB y conserva
tres rotaciones (`kernel.log.1`, `.2`, `.3`), unos 4 MiB por registro.

Dos límites que conviene conocer:

- Si el kernel falla **antes de montar sosofs**, esos mensajes sólo están en la
  consola. Para esos casos está el USB live y su `SOSOLOG.TXT`.
- Un corte brusco puede perder la cola que aún no se había volcado. Si el disco
  se llena o da error, el registro se suspende y se reintenta más tarde: los
  logs nunca impiden que la máquina arranque. El comando `logfs` de la
  kernel-shell dice el estado de cada flujo, cuánto se ha escrito y cuánto se ha
  perdido.

### Trazas persistentes en USB live (`SOSOLOG.TXT`)

Esto es **del USB live**. Una instalación en disco no tiene `SOSOLOG.TXT`: el
instalador lo retira de la ESP del destino y su log va a `/var/log` (arriba). La
ESP del disco instalado queda sólo para arrancar y para recuperar
actualizaciones. Puedes comprobar en qué modo estás con `logfs` en la
kernel-shell, que dice la identidad y si la ESP conserva el log.

En arranque live, el kernel vuelca automáticamente el log de consola (ring de
~256 KiB) al fichero **`SOSOLOG.TXT`** en la **ESP** (partición 1 FAT del
pendrive). No hace falta teclado: el volcado empieza en cuanto se detecta el
disco live y se repite cada ~2 s si hay trazas nuevas (también en panic).

Tras probar soso en placa, vuelve a Linux y lee el log. La ESP **no se monta sola**
(Linux oculta las particiones EFI); usa la utilidad, que monta, muestra y desmonta.
Pide `sudo` solo para mount/umount: no lances `sudo cargo` (root no tiene rustup).

```sh
cargo xtask sosolog              # auto-detecta el USB live
cargo xtask sosolog /dev/sdX     # disco entero → partición 1
cargo xtask sosolog /dev/sdX1    # ESP concreta
cargo xtask sosolog --drv        # SOSODRV.TXT (informe hwscan) en vez del log
cargo xtask sosolog | less
```

Regenera la imagen live tras actualizar el kernel:
`cargo xtask package-usb-live` (incluye el fichero pre-creado en la ESP).

**Actualización rápida (desarrollo):** si el pendrive ya está flasheado y solo
cambiaste kernel o rootfs, no hace falta reescribir los modelos (p3):

```sh
cargo xtask flash-usb-live /dev/sdX --yes --skip-models
cargo xtask flash-usb-live /dev/sdX --yes --only kernel
cargo xtask flash-usb-live /dev/sdX --yes --only rootfs
```

`--skip-models` actualiza ESP (p1) y rootfs (p2) sin tocar sosomfs. Preserva
`SOSOWIFI.TXT` si ya lo tenías en la ESP.

### Identidad de lo flasheado (`SOSOHASH.TXT`)

`package-usb-live` deja en la ESP un **`SOSOHASH.TXT`** con la versión, el
commit, el perfil de drivers y el sha256 de kernel, ESP, rootfs y modelos. Es
lo que permite decir de qué árbol salió un arranque: la versión anunciada en el
log (`soso 0.2.2 (abc-dirty)`) no distingue dos árboles con cambios locales
distintos.

Cópialo junto a `SOSOLOG.TXT` al recoger un arranque y pásalo al importarlo:

```sh
cargo xtask hw-matrix parse-logs --id ga107-igpu \
    --sosolog SOSOLOG.txt --sosodrv SOSODRV.txt --sosohash SOSOHASH.TXT
```

### Buzón de instalación (`SOSOBOOT.TXT`)

Tercer fichero pre-creado en la ESP del pendrive, de 4 KiB. Es por donde
`soso-install` le pide al shim UEFI que registre la entrada de arranque del
disco recién instalado, y por donde el shim contesta. Se lee desde soso con
`soso-install status`, y desde Linux montando la ESP:

- `INSTALL <guid-de-la-ESP-destino>` — petición pendiente; se atiende en el
  siguiente arranque del USB.
- `DONE Boot0007 soso` — entrada creada y puesta la primera en `BootOrder`.
- `ERROR …` — el shim no pudo (firmware que rechaza `SetVariable`, o la ESP
  destino no aparece). El arranque del USB continúa igual: esto nunca lo
  bloquea.

---

## Suite de pruebas

Para verificar que las 14 syscalls del sistema funcionan desde userspace:

```sh
/bin/init test
```

(o desde sosh: `init test`). Imprime una batería de comprobaciones con resultado
`OK` / `FALLO` por cada prueba.

---

## Autenticación SSH

soso **solo acepta autenticación por clave pública ed25519**. No hay contraseñas.

1. La clave autorizada vive en `/etc/authorized_key` (32 bytes crudos, no texto OpenSSH).
2. Se inyecta al crear la imagen del disco (`mkfs-soso`).
3. Si el fichero no existe, **todas** las conexiones SSH son rechazadas.

Para autorizar tu clave:

1. Ten una clave ed25519 en el anfitrión (`ssh-keygen -t ed25519`).
2. Asegúrate de que `~/.ssh/id_ed25519.pub` exista antes de `cargo xtask run`.
3. O regenera la imagen: `cargo xtask mkfs`.

Con la clave de test generada automáticamente:

```sh
ssh -tt -i target/soso_test_key -p 2222 soso@localhost
```

---

## Limitaciones conocidas

soso es un sistema con alcance deliberadamente reducido en algunas áreas:

| Área | Limitación |
|---|---|
| Usuarios | Monousuario; hasta 4 sesiones SSH simultáneas |
| Shell | Variables de entorno sin expansión de `$`; cwd, pipes, redirecciones e histórico |
| Procesos | `spawn`, no `fork`; scheduler round-robin preemptivo |
| Señales | Sin `SA_RESTART` (una espera interrumpida vuelve con `EINTR`) ni pila alternativa; los fallos de CPU no se entregan como SIGSEGV; un trabajo con `bg` que lea de la consola compite con la shell por la entrada |
| Red | DHCP automático al arrancar o dirección fija (`/etc/red.conf`); fallback a `10.0.2.15` en QEMU; hasta 4 redes WiFi guardadas; sin IPv6 |
| SSH | Sin SFTP, port forwarding ni múltiples sesiones |
| Web | Sin JavaScript ni CSS avanzado; modo gráfico básico |
| Ficheros | Sin permisos Unix, hardlinks ni snapshots |
| USB | Pendrives FAT12/16/32 en `/media/usbN`; sin exFAT ni NTFS |
| Comandos | Conjunto acotado de coreutils y utilidades propias |
| Pantalla | Consola de texto sobre el framebuffer del firmware; sin cambio de resolución |

Un page fault en userspace mata al proceso afectado, no al kernel. Si sosh muere con
error, `init` la relanza automáticamente.

---

## Solución de problemas

### La consola se ve girada 90°

Algunos portátiles y consolas de mano llevan el panel montado de lado: el
firmware entrega un framebuffer vertical (por ejemplo 800×1280) y el texto sale
tumbado. soso lo detecta por la forma de la pantalla y rota la consola sin que
tengas que hacer nada.

Si el sentido sale al revés, se fija al compilar:

```sh
SOSO_FB_ROT=90 cargo xtask build      # 0 | 90 | 180 | 270 | auto
```

La línea `fb: rot=…` del arranque dice qué rotación se aplicó y con qué tamaño
de consola queda.

### «Permission denied» al conectar por SSH

- Comprueba que usas la clave correcta (`-i target/soso_test_key` o tu `id_ed25519`).
- Regenera la imagen si cambiaste de clave: `cargo xtask mkfs` y vuelve a arrancar.
- Verifica en la consola serie que aparezca `ssh: auth por clave pública ed25519`.

### «Connection refused» o «Connection reset» en el puerto 2222

- soso debe estar en marcha (`cargo xtask run`).
- Espera a ver el mensaje `sosh — escribe 'help' para la ayuda` antes de conectar.
- Si falló un arranque anterior, el puerto puede quedar ocupado: `pkill qemu-system-x86`
  y vuelve a lanzar `cargo xtask run`.
- Tras cerrar la sesión con `exit` puedes reconectar; si falla, espera un segundo o reinicia QEMU.

### La consola no responde

- QEMU usa `-serial mon:stdio`. Escribe en la misma terminal donde lanzaste `run`.
- Para salir: `Ctrl-A X` (no `Ctrl-C`).

### Caracteres raros o teclado «americano» en pantalla

- En placa, el mapa por defecto es **es** (ISO español). Si las teclas no coinciden
  con lo impreso, prueba `kbd us` en la kernel-shell (`soso>`) o `kbd es` si tenías
  el mapa US.
- Si ves dos símbolos basura por cada letra acentuada, recompila el kernel reciente
  (la consola GOP decodifica UTF-8 desde una sola celda por carácter).
- Por SSH, el layout lo gestiona tu terminal; esto solo aplica al teclado físico
  conectado a soso.

### «no existe» al acceder a un fichero

- Comprueba el cwd con `pwd`; las rutas sin `/` son relativas a ese directorio.
- Usa rutas absolutas si dudas (`/etc/motd`).
- Lista el contenido con `ls` o `ls /` para ver qué hay en el disco.

### La redirección `> fichero` falla o el fichero está vacío

- `>` **crea o trunca** el fichero antes de lanzar el comando; si no aparece,
  comprueba que el directorio padre exista (`mkdir /tmp` si hace falta) y lee
  el mensaje de sosh.
- El contenido lo escribe el programa hijo: `echo` sin argumentos escribe solo
  el salto de línea. Verifica con `cat fichero` o `ls`.

### Verificar el sistema de extremo a extremo

```sh
cargo xtask test
```

Ejecuta pruebas de integridad del FS, arranque, echo TCP, inferencia LLM (`soso-llm`), sesión SSH y apagado limpio.

---

## Modelos LLM (`soso-llm`)

soso incluye un segundo disco virtual (`virtio-blk1`) con el filesystem de modelos **sosomfs**. Los modelos aparecen bajo `/models/<nombre>/` con esta estructura:

```
/models/tiny/manifest.som    # arquitectura (capas, hidden, vocab, GQA, RoPE…)
/models/tiny/index.som       # tabla tensor → shard + offset + shape + dtype
/models/tiny/tokenizer.som   # vocabulario (solo modelos importados de GGUF)
/models/tiny/shards/*.tensor # pesos empaquetados (F32 o Q8_0, con CRC32C)
/models/tiny-moe/            # Modelo MoE sintético (Mixtral-style, 4 expertos top-2)
/models/tiny-mla/            # Modelo MLA sintético (1 capa, atención comprimida)
```

El manifest v3 añade campos MoE: `num_experts`, `num_experts_per_tok`, `moe_ffn_dim`.
Los tensores de expertos siguen la convención `L{i}.E{e}.ffn_{gate,up,down}`; el
router es `L{i}.ffn_gate_inp`. Solo se cargan en RAM los expertos activos por token
(streaming estilo AirLLM).

### Modelo de prueba incluido

Al arrancar con `cargo xtask run`, se generan los modelos sintéticos **tiny** (4 capas,
denso, hidden 128), **tiny-moe** (2 capas, 4 expertos, top-2), **tiny-mla** (1 capa MLA) y **tiny-latent-moe** (1 capa LatentMoE). Puedes ejecutar
inferencia desde **sosh**:

```sh
soso-llm run tiny --prompt hola
soso-llm run tiny-moe --prompt @bos --max 4
soso-llm run tiny-mla --prompt test --max 2
soso-llm run tiny-mla --prompt test --gpu-soft --max 2
soso-llm run tiny-latent-moe --prompt @bos --max 2
```

El offload GPU (sin `--cpu`) admite pesos **F32, Q8_0, Q4_K y MXFP4**. Q4_K y Q8_0
se suben a VRAM **tal como están en disco** y el dispositivo los multiplica sin
expandirlos: 8× menos memoria de vídeo y 8× menos tráfico por el bus que
descuantizarlos antes, así que caben 8× más capas en la tarjeta. En Mixtral los
expertos `Lxx.Eyy.ffn_*` también van a ese pool (los que quepan); el FFN denso
`ffn_gate` igual. MXFP4 sí se descuantiza al subir. Con `--gpu-soft` ejercitas
esa fontanería sin silicio NVIDIA.

La salida muestra el texto generado con decode greedy. El modelo tiny usa un
tokenizer byte-level; los modelos importados de GGUF usan su propio
vocabulario (`tokenizer.som`). Para **tiny-moe** (vocab 64) usa `@bos` como
prompt o tokens con id &lt; 64.

### Modelos MoE (Mixtral-style)

Los modelos con `num_experts > 0` en el manifest (v3) usan un router por capa
(`ffn_gate_inp`) que elige los expertos activos por token (top-k). Solo esos
expertos se cargan en memoria — el resto permanece en disco hasta que el
router los necesite. Esto permite inferir modelos MoE mucho mayores que la
RAM disponible (técnica inspirada en AirLLM).

Ejemplo con Mixtral convertido desde GGUF:

```sh
# En el host
cargo xtask convert-gguf mixtral-8x7b.Q4_K_M.gguf target/mixtral --name mixtral
SOSO_MODELS_DIR=target/mixtral cargo xtask run

# En el guest
soso-llm run mixtral --prompt "Once upon a time" --max 16
```

Los expertos siguen la convención `L{i}.E{e}.ffn_{gate,up,down}` en el índice
del modelo; el convertidor trocea automáticamente los tensores 3D `ffn_*_exps`
del GGUF.

### Modelo demo del live: Qwen3.6-27B

El USB live empaqueta por defecto **Qwen3.6-27B UD-IQ3_XXS**
(`qwen27-iq3`), el modelo denso de la automejora. `ask` y
`soso-llm run qwen27-iq3` lo usan igual que el resto. Hace falta un pendrive
de 32 GB o más. Con `SOSO_LIVE_AUTO_MODEL=1` la elección pasa a depender del
tamaño del stick.

### Modelos Qwen3.8 (atención híbrida)

Qwen3.8-27B (en pendrives de 32 GB+ con escalera automática) mezcla **Gated
DeltaNet** (la mayoría de las capas, estado fijo) con **atención completa
con puerta** cada cuatro capas. `ask` y `soso-llm run qwen3.8-27b` lo usan
igual que el resto: no hay flags extra.

### Descargar desde Hugging Face (host)

En la máquina anfitriona puedes bajar un GGUF del Hub, convertirlo a `.som` y
dejar listo el arranque con QEMU:

```sh
# buscar modelos GGUF en el Hub (por defecto solo repos con tag gguf)
cargo xtask fetch-hf search tinyllama
cargo xtask fetch-hf search llama --limit 10 --all

# listar ficheros .gguf de un repo
cargo xtask fetch-hf list TinyLlama/TinyLlama-1.1B-Chat-v1.0

# elige Q4_K_M automáticamente si existe
cargo xtask fetch-hf TinyLlama/TinyLlama-1.1B-Chat-v1.0

# repos gated: export HF_TOKEN=hf_…
cargo xtask fetch-hf org/repo --file modelo.Q4_K_M.gguf --name mi-modelo --run
```

Cache en `target/hf-cache/`; modelos convertidos en `target/hf-models/<nombre>/`.
Al terminar imprime `SOSO_MODELS_DIR=… SOSO_MODELS_SIZE=… cargo xtask run`.

### Descargar desde Hugging Face (guest)

Con red en QEMU o en soso live puedes instalar un modelo **directamente en
`/models/`** (partición sosomfs). No hace falta reconstruir la imagen de
modelos en el host ni usar `/var/models/` como almacén intermedio.

```sh
# token opcional para repos privados o gated
echo hf_… > /etc/hf_token

soso-hf search tinyllama
soso-hf list TinyLlama/TinyLlama-1.1B-Chat-v1.0
soso-hf pull TinyLlama/TinyLlama-1.1B-Chat-v1.0
soso-hf pull org/repo --file mixtral.Q4_K_M.gguf --name mixtral
soso-llm run tinyllama --prompt hola
```

`soso-hf pull` descarga el GGUF, lo convierte a `.som` e importa el modelo de
forma atómica. Si el Hub admite HTTP Range, la conversión no guarda una copia
completa del GGUF en disco; si no, usa un área temporal en la propia partición
de modelos. Al terminar, el modelo aparece en `/models/<nombre>/` y `soso-llm`
(o `ask`) lo listan sin reiniciar.

`soso-llm` busca modelos en `/models/`; `/var/models/` queda solo como respaldo
legacy si copias ficheros a mano en sosofs.

### Importar un modelo GGUF

En la máquina anfitriona, convierte un fichero GGUF de arquitectura llama al
layout `.som`. Se soportan tensores **F32, F16, Q8_0 y Q4_K** (los Q4_K_M
descargables funcionan tal cual; sus tensores Q6_K se convierten a Q8_0),
GQA, SwiGLU con `ffn_gate`, **MoE Mixtral** (`llama.expert_count > 0`: trocea
`ffn_*_exps` en shards por experto) y el vocabulario del tokenizer. Verificado con
TinyLlama-1.1B-Chat Q4_K_M:

```sh
cargo xtask convert-gguf ruta/al/modelo.gguf target/mi-modelo --name mi-modelo
```

Arquitectura **deepseek2** (MLA): el convertidor acepta GGUF con
`general.architecture = deepseek2`. Smoke en host tras convertir:

```sh
cargo test -p gguf2som --features std convierte_deepseek2_mla_sintetico
cargo run --release -p soso-llm-core --features std --example hostrun -- \
  target/mi-modelo "a" 1
```

El servidor de desarrollo `serve_host` admite `--kv-cache-dir DIRECTORIO` y
`--kv-cache-max-mib N` para conservar un prefijo entre reinicios en CPU. Crea
antes el directorio privado para una sola identidad (`chmod 700`) y mantén
inmutables los archivos del modelo mientras esté arrancado. La opción está
desactivada por defecto; la caché contiene datos de las conversaciones y solo
debe usarse con clientes que compartan esa identidad. Guarda hasta 64
instantáneas, con un límite total predeterminado de 256 MiB. Cuando se llena,
conserva las existentes y no guarda nuevas; si no se puede usar una instantánea,
la petición se recalcula. Las arquitecturas sin soporte siguen su camino habitual; la opción
requiere CPU y no se puede habilitar con CUDA activa.

Después arranca con la variable `SOSO_MODELS_DIR` apuntando al modelo
convertido (la imagen de modelos se reconstruye automáticamente):

```sh
SOSO_MODELS_DIR=target/mi-modelo cargo xtask run
```

El modelo estará en `/models/mi-modelo/`:

```sh
soso-llm run mi-modelo --prompt "hola"
```

Sin la variable, `cargo xtask run` vuelve a empaquetar el modelo tiny.

### Inferencia distribuida (pipeline por capas)

Puedes repartir un modelo **por capas** entre varias máquinas soso enlazadas por
red. El **head** orquesta la inferencia en topología **en estrella**: se conecta
por TCP a todos los nodos remotos, ejecuta embedding y sus capas locales, y
reenvía activaciones entre etapas. Cada nodo mantiene su KV cache y solo pagina
en RAM los pesos de su rango.

Protocolo **v4**: el **head muestrea** (temperatura, top-p, borrador PLD y
gramática de tool calls como en local). Handshake: `Hello` → `Hello`+`Caps` →
`Assign` → `Ack` → `Begin` → `Ack`. Los `Step`/`StepReply` llevan **bloques**
de activaciones (con `prefix_hash` del contexto); `Truncate` alinea el KV tras
borrador rechazado o prefijo reutilizado. Mensajes `Caps`/`Assign` para reparto
y nodos `--auto`. En consola el nodo imprime `nodo escuchando`.

**Configuración:** manual (`--pipeline`, `--splits`) o **`auto`** (sondeo TCP
del /24 con `--cluster-port`, reparto `--splits auto` por RAM). Tolerancia a
fallos: timeouts, keepalive, nodos persistentes, head `--standby`, journal de
activaciones en el head para reconstruir un nodo.

**API HTTP y askd:** el head puede quedar residente con enlaces abiertos. En
`serve`, pasa `--cluster auto` o `ip:puerto,...` junto con `--splits` y opcional
`--wire f16` / `--cluster-port` (default 9900). El ask integrado en `serve`
reutiliza esa sesión. En askd autónomo, `/etc/llm.conf` admite `cluster=` y
`splits=` (misma semántica que `--pipeline` / `--splits` del CLI).

#### Dos nodos (compat v1)

En el **nodo remoto** (tail):

```sh
soso-llm node tiny --listen 9900 --layers 2:4
# alias: soso-llm worker tiny --listen 9900 --split 2
```

En el **head**:

```sh
soso-llm run tiny --remote 10.0.2.15:9900 --split 2 --prompt test --max 8 --seed 42
```

#### Tres o más nodos (estrella)

Arranca los nodos remotos **de tail a head** (todos en `--listen` antes del
`run`). Ejemplo con tiny (4 capas, reparto 2+1+1):

```sh
# Tail (capas 3..4, logits)
soso-llm node tiny --listen 9902 --layers 3:4

# Intermedio (capas 2..3)
soso-llm node tiny --listen 9901 --layers 2:3

# Head (capas 0..2 local + orquestación)
soso-llm run tiny --pipeline 10.0.2.16:9901,10.0.2.15:9902 --splits 2,3 \
  --prompt test --max 8 --seed 42

# Head de reserva (failover automático)
soso-llm run tiny --pipeline 10.0.2.16:9901,10.0.2.15:9902 --splits 2,3 \
  --standby --prompt test --max 8 --seed 42
```

| Flag | Efecto |
|---|---|
| `--pipeline <ip:puerto>,...` | Nodos remotos en orden de pipeline (solo en `run`) |
| `--splits <n1,n2,...>` | Fronteras de capa; head ejecuta `[0,n1)`, remotos los tramos siguientes |
| `--remote` / `--split` | Atajo de 2 nodos (equivale a `--pipeline` con un solo remoto) |
| `--listen <puerto>` | Puerto TCP del nodo (en `node`/`worker`) |
| `--layers <start>:<end>` | Rango de capas del nodo |
| `--step-timeout-ms <ms>` | Timeout por paso de inferencia (default 120000) |
| `--handshake-timeout-ms <ms>` | Timeout de conexión/handshake (default 60000) |
| `--accept-timeout-ms <ms>` | Timeout de `accept` en nodos (default 60000) |
| `--ping-interval-ms <ms>` | Intervalo de `PING` keepalive (default 5000) |
| `--ping-idle-ms <ms>` | Máx. silencio del peer antes de abortar (default 15000) |
| `--standby` | Head en espera: toma el cluster cuando los nodos quedan libres |
| `--standby-retry-ms <ms>` | Pausa entre intentos de takeover (default 3000) |
| `--pipeline auto` | Descubre nodos en escucha en el /24 local |
| `--splits auto` | Reparte capas según `Caps` (RAM/workers) |
| `--wire f16` | Activaciones en f16 en el cable (menos ancho de banda) |
| `--auto` | Nodo sin rango fijo: espera `Assign` del head |
| `--cluster-port <puerto>` | Puerto para `--pipeline auto` (default 9900) |

#### Tolerancia a fallos (v4)

- **Nodos colgados:** el head aborta la sesión si un remoto no responde dentro
  de `--step-timeout-ms` y envía error al resto.
- **Keepalive activo:** durante esperas idle (handshake, nodo esperando `Step`),
  ambos lados envían `PING` cada `--ping-interval-ms`; si no hay respuesta en
  `--ping-idle-ms`, la sesión se aborta (p. ej. head caído detectado en ~15 s).
- **Nodos persistentes:** tras caída del head, timeout o error de sesión, cada
  `soso-llm node` vuelve a `listen` automáticamente (resetea KV cache).
- **Failover automático del head:** arranca un head de reserva con `--standby`;
  reintenta conectar y orquestar cuando los nodos quedan libres. Varios hosts
  con `--standby` compiten: el primero en completar handshake gana la sesión.
- **Failover manual:** también puedes lanzar de nuevo `soso-llm run --pipeline ...`
  sin `--standby` cuando los nodos ya re-escuchan.

Gates de prueba en QEMU (desde el host de desarrollo; matan QEMU previo si
quedó huérfano):

```sh
cargo xtask test-distributed-llm        # 2 nodos (multicast, inferencia run)
cargo xtask test-distributed-llm-3      # 3 nodos en estrella
cargo xtask test-distributed-llm-auto   # nodo --auto + head con --splits auto
cargo xtask test-distributed-llm-serve  # serve --cluster + HTTP (/health, /v1/models, chat)
```

Los gates `-3`, `-auto` y el de 2 nodos enlazan las VMs por red multicast
(`224.0.0.1:9009`) con IP estática por MAC. El gate `-serve` usa slirp en
worker y head (SSH/API reenviados al host): el worker expone el nodo en el
puerto del host **9901** y el head arranca `serve --cluster 10.0.2.2:9901`.
El `tiny` de la imagen de pruebas incluye un `tokenizer.som` mínimo (familia
qwen2) generado por `mkmodel-soso` para poder probar `POST /v1/chat/completions`.
Para contratos HTTP más amplios sigue existiendo `cargo xtask test-llm-api`.

### Memoria, CPU y modelos grandes

QEMU arranca por defecto con 2 GiB y 1 CPU; ambos son configurables:

```sh
SOSO_QEMU_MEM=16G SOSO_QEMU_SMP=4 cargo xtask run
```

Los pesos se leen **sin copia** directamente del mmap del modelo (páginas de
2 MiB bajo demanda). El KV cache usa **f16** por defecto, o **int8** (KIVI-lite)
si el planificador detecta poca RAM. El kernel **reclama** páginas de pesos bajo
presión (marca de agua ~4 MiB): un modelo puede ser más grande que la RAM y
degradar a velocidad de disco en lugar de morir por OOM.
`soso-llm` incluye un **planificador de recursos** que lee la memoria libre
(`SYS_MEMINFO`), reparte capas entre CPU/GPU/nodo remoto según latencia medida
y replanifica cada pocos tokens. Además aplica streaming estilo **LayerKV /
FlexGen** (pocas capas de pesos residentes + prefetch de la siguiente). En
modelos **MoE**, los expertos se cargan bajo demanda (solo los activos por
token) con cache LRU de expertos calientes entre tokens. Si hay VRAM, el
planificador pinnea primero el tronco (atención + router) y deja un pool
compartido para esos expertos — no reserva los 8 de Mixtral por capa, porque
solo se activan 2. También aplica ventana
**StreamingLLM** / **H2O** en el KV (sink + tokens de mayor atención + recientes)
y, con contextos largos, atención sparse por bloques (**Quest-lite**). Al
arrancar y al terminar verás:

```text
soso-llm: planificador — presupuesto pesos … KiB, modelo … KiB, capas CPU/GPU/remoto …
soso-llm: GPU MoE — N expertos caben en VRAM, offload en M capas
soso-llm: streaming — working-set N capas, ventana KV T tokens …, KV f16|int8 H2O=… sparse=…
soso-llm: memoria — libre … KiB, reclaimable … KiB
soso-llm: plan memoria — trunk … KiB (pin N capas, anillo …), expert cache … KiB …
soso-llm: pesos — tronco … KiB, expertos … KiB, siempre-residente … KiB
…
soso-llm: planificador — replanes N, latencia media CPU/GPU/remoto … ms
soso-llm: hot path — matvec … ms/capa, attn … ms/capa
soso-llm: streaming — prefetch …, staging wait … ms, liberaciones shard …, ventanas KV …
soso-llm: tronco — N hits, M misses, … KiB leídos
soso-llm: MoE cache — N resident, M JIT, K fríos
soso-llm: MoE especulativo — N aciertos, M fallos
soso-llm: prompt-lookup — N aceptados en M intentos (n≈…, draft≤…)
```

Presets de memoria (split **tronco antes que caché MoE**, estilo kimi-k3-in-c):

```text
soso-llm run mixtral --prompt hola --mem-tight      # máximo pin de tronco
soso-llm run mixtral --prompt hola --mem-balanced   # reparto 85/15
soso-llm run mixtral --prompt hola --mem-max-pin    # pin agresivo
soso-llm run mixtral --prompt hola --trunk-frac 90 --ring-slots 2
```

En host, `convert-gguf modelo.gguf salida/ --pack-trunk` empaqueta attn+FFN por capa
en `Lxx.trunk.tensor` (menos mmap/faults por token). Simular caché MoE offline:
`SOSO_MOE_TRACE=1 SOSO_PLANNER=1 hostrun …` y `python3 tools/sim-moe-cache.py trace.bin`.

El runtime aplica **double-buffer estilo AirLLM**: `kick` de la capa N+1 mientras
calcula N, y un hilo de staging en userspace solapa el page-fault de shards con
matvec/attn. En MoE, además prefetcha los expertos del token anterior antes del
router (hint especulativo). En greedy, **Prompt Lookup** reutiliza continuaciones del
propio contexto (sin modelo draft) y **autotunea** el n-gramo / longitud de draft
según la tasa de aceptación.
El prefill hace prefetch del embed del siguiente token mientras calcula.

La ventana de mapeo de usuario llega a ~416 GiB; la imagen de modelos se
dimensiona con `SOSO_MODELS_SIZE` (por defecto 8G) si el árbol `.som` no cabe
en el disco de modelos.

`soso-llm run` genera en **streaming** (imprime cada token según sale) y
acepta muestreo además del greedy por defecto:

```sh
soso-llm run tinyllama --prompt Once upon a time --max 32 --temp 0.8 --top-p 0.9 --seed 7
```

| Flag | Efecto |
|---|---|
| `--max <n>` | Tokens nuevos como máximo (16 por defecto) |
| `--temp <t>` | Temperatura; 0 = greedy (por defecto) |
| `--top-p <p>` | Muestreo nucleus (0.9 por defecto) |
| `--seed <s>` | Semilla determinista del muestreo |
| `--gpu-soft` | Dispositivo de cómputo **software** del kernel (ver abajo) |
| `--chat` | Aplica la plantilla de chat del modelo (lo que hace `ask` siempre) |

El prompt admite varias palabras (hasta el siguiente flag); sosh no
interpreta comillas.

**`--chat` es opt-in aquí a propósito.** `soso-llm run` es la herramienta de
diagnóstico, y lo que la hace útil es poder lanzar el mismo prompt con y sin
plantilla sobre el mismo modelo:

```sh
soso-llm run tinyllama --prompt What is the capital of France? --max 24 --chat
```

Sin `--chat` un modelo de chat continúa el texto en vez de responder. `ask` no
tiene el flag porque siempre la aplica.

### GPU NVIDIA nativa (cuando hay dGPU en QEMU)

Si arrancas soso con la GPU pasada por VFIO (`SOSO_QEMU_GPU=vfio:…`), el bring-up
GSP puede dejar el compute listo (`rm_compute`). Entonces `soso-llm run` usa la
GPU sola, sin flags extra: los matvec salen con `on_gpu=1` y el resumen final
cuenta trabajo en silicio. En la RTX 5070 Ti Mobile (GB205) esto ya funciona para
modelos pequeños (`tiny` con `--max 4`). Si el GSP no llega a compute, `soso-llm`
sigue en CPU sin que tengas que hacer nada.

Cuando la tarjeta está pero no hay dónde poner los pesos —el bring-up arrancó el
GSP y no llegó a canal ni motor de copia, que es hoy el caso de las Ampere— lo
dice y se va a CPU sin más:

```
soso-llm: GPU presente sin pool de VRAM (fase=booted o **fallo**) — inferencia en CPU
```

Y el arranque lo canta antes de que preguntes: `gpu: NVIDIA detectada (…, pool
VRAM=no)`. Si en su lugar ves `offload GPU desactivado — <razón>`, ahí sí falló
algo del camino de la GPU con el dispositivo listo, y la razón dice dónde.

### `--gpu-soft`: el camino de la GPU sin GPU

Con `--gpu-soft`, soso enciende un dispositivo de cómputo de mentira que calcula
en la CPU del kernel, y `soso-llm` manda los matvec por las mismas syscalls que
usaría con una GPU de verdad. **No acelera nada** —es más lento que el backend de
CPU normal, porque los datos van y vienen por syscalls— y sirve para dos cosas:

- comprobar en cualquier máquina que la fontanería del offload funciona (reservar
  búferes, subir pesos, lanzar, leer el resultado);
- ver el resumen que imprime al final: matvec lanzados, **subidas de pesos** y
  matrices residentes. Si las subidas fueran tantas como los matvec, los pesos se
  estarían resubiendo en cada token;
- y la línea de **subidas**, que dice cuántas fueron *en crudo* (bloques
  cuantizados sin expandir) y cuántos ciclos se han ido en descuantizar y en la
  propia subida. Si con un modelo Q4_K ninguna va en crudo, se está pagando 8× de
  memoria de vídeo sin necesidad. Con una GPU de verdad aparece además una línea
  con las subidas que fueron por **DMA** (el motor de copia leyendo directamente de
  donde está el modelo, sin que la CPU toque un byte) y las que cayeron al camino
  lento: ahí lo que se quiere ver es cero por rebote.

```sh
soso-llm run tiny --prompt test --gpu-soft --max 4
```

```
soso-llm: dispositivo de cómputo «soft (CPU del kernel, pruebas)» (fase ), VRAM libre 268435456 bytes
soso-llm: generado (6 tokens, 5450 ms, 1.10 tok/s)
soso-llm: dispositivo «soft (CPU del kernel, pruebas)» — 144 matvec, 24 subidas de pesos, 24 matrices residentes, 0 sin sitio (a CPU), último on_gpu=0
soso-llm: subidas — 0 de 24 en crudo (sin expandir a f32), 0 Mciclos descuantizando, 21 Mciclos en gpu_map
```

(`0 de 24 en crudo` porque el modelo `tiny` es F32: no hay nada que expandir. Con
`tiny-q4k` o un modelo importado en Q4_K las 24 van en crudo.)

`on_gpu=0` dice la verdad: **lo calculó la CPU**. Ese bit sólo vale 1 cuando el
resultado viene del silicio de una GPU. El dispositivo se apaga al terminar el
comando. El aviso «el silicio no calculó nada — el GSP se quedó…» **no** sale
aquí: en `--gpu-soft` no hay GSP, y `on_gpu=0` es el resultado esperado.

Con una GPU NVIDIA de verdad, si `on_gpu` sigue a 0, sí aparece ese aviso con la
**fase** del bring-up (`booted`, `fallo`, `rm_ce`, `rm_compute`…), que es lo que
convierte un `on_gpu=0` en un diagnóstico sin tener que leer el log de serie.

Para generar modelos sintéticos de prueba de cualquier tamaño:

```sh
cargo run --release -p mkmodel-soso -- target/big-model \
  --hidden 2048 --ffn 5632 --layers 10 --vocab 32000 --heads 32 --kv-heads 8
```

Opciones adicionales de arquitectura y MoE:

| Flag | Valores | Uso |
|------|---------|-----|
| `--moe` | flag | Modelo MoE (router + expertos) |
| `--experts N` | entero | Número de expertos routed |
| `--experts-per-tok K` | entero | Top-K del router |
| `--moe-ffn D` | entero | Dimensión FFN por experto (o espacio latente con `--ffn-kind latent-moe`) |
| `--shared-experts S` | entero | Expertos compartidos `Lxx.Syy.*` por capa |
| `--attn` | `gqa` (default), `mla`, `kda` | Atención GQA, MLA (tensores `attn_q_down/up`, …) o KDA sintético |
| `--ffn-kind` | `dense`, `moe`, `latent-moe` | FFN denso, MoE Mixtral o LatentMoE (`ffn_latent_in/out`, expertos `[latent,latent]`) |
| `--pack-trunk` | flag | Empaqueta attn+FFN por capa en `Lxx.trunk.tensor` (solo F32) |

Ejemplos:

```sh
# MLA sintético (1 capa, smoke tests)
cargo run --release -p mkmodel-soso -- target/tiny-mla --attn mla --name tiny-mla --layers 1 --hidden 128

# LatentMoE (--moe obligatorio)
cargo run --release -p mkmodel-soso -- target/tiny-latent-moe --moe --ffn-kind latent-moe --layers 1

# MoE con expertos compartidos
cargo run --release -p mkmodel-soso -- target/tiny-moe-sh --moe --shared-experts 2
```

Tests host de arquitecturas extendidas (requieren `--features std`):

```sh
cargo test -p soso-llm-core --features std --test arch_ext
```

Con `--quant q8_0` o `--quant q4_k` los tensores 2D salen cuantizados (los `norm`
se quedan en F32, como en un modelo real), que es lo que hace falta para probar el
camino de pesos cuantizados. Ese modo necesita cada tensor entero en RAM, así que es
para modelos de prueba, no para los de decenas de GB:

```sh
cargo run --release -p mkmodel-soso -- /tmp/tiny-q8 --name tiny --quant q8_0
SOSO_MODELS_DIR=/tmp/tiny-q8 cargo xtask mkfs && cargo xtask build
```

**Q4_K exige `hidden` y `ffn` múltiplos de 256** (el superbloque del formato), y el
generador lo rechaza si no lo son en vez de producir un modelo que falla al
inferir:

```sh
cargo run --release -p mkmodel-soso -- /tmp/tiny-q4k --name tiny --quant q4_k \
  --hidden 256 --ffn 512
```

Cuantizaciones GGUF distintas de F32/F16/Q8_0 (Q4_K…) aún no están
soportadas. Nota: dentro de QEMU sin KVM la velocidad la limita la emulación
TCG, no soso.

---

## Instalar soso en un disco (dual-boot UEFI)

Si tienes un **segundo disco NVMe vacío** (o con una instalación previa de soso)
y la máquina arranca en **UEFI**, puedes instalar soso ahí y elegir entre Linux
y soso al encender. Lo normal es hacerlo **desde el propio soso live, sin pasar
por Linux en ningún momento**.

### Requisitos

| Requisito | Detalle |
|-----------|---------|
| Firmware | UEFI (no BIOS/Legacy en esta versión) |
| Disco destino | NVMe entero, vacío o con soso. **Nunca el disco de Linux** |
| Origen | Pendrive live generado con `cargo xtask package-usb-live` |

**Actualizaciones de kernel:** `SOSOKRN.BIN`, en la partición de arranque, es
el hueco de 64 MiB donde se deja el kernel nuevo y la copia del anterior. Si
falta o no mide eso, el kernel lo repone al arrancar. No hace falta el USB live.

soso solo sabe escribir en discos NVMe (`raw_disk::writable`) y el kernel
rechaza cualquier escritura sobre el disco desde el que arrancó. El disco de
Linux no se toca: ni su tabla de particiones, ni su ESP, ni GRUB.

### Opción A — desde soso live, sin Linux (recomendada)

```sh
# 1. Arranca desde el pendrive live. Sin argumentos, el instalador lista
#    los discos, en qué se están usando, y te pide en cuál instalar:
soso-install
# id  nombre      tamaño  uso
#  0  usb         32.0 GiB  pendrive live (origen)  [no se toca]
#       p1  ESP             26 MiB  boot
#       p2  linux          128 MiB
#       p3  linux         8192 MiB
#  2  nvme0      931 GiB    Linux (ESP, linux, swap)  [ocupado — --force para borrar]
#       p1  ESP            512 MiB
#       p2  linux         900000 MiB
#       p3  swap           16384 MiB
#  3  nvme1        4.0 GiB  vacío  [se puede instalar]
# Elige en qué disco instalar soso.
# disco destino (id o nombre, q cancela): nvme1

# También puedes pasar el disco a mano:
soso-install nvme1 --yes
# o el id: soso-install 3 --yes

# 2. Reinicia SIN quitar el pendrive: el shim UEFI registra la entrada
#    de arranque «soso» en la NVRAM de la placa.

# 3. Apaga, quita el USB y arranca: «soso» está en el menú de la placa (F12),
#    y puedes dejarlo como predeterminado en la BIOS.
```

Qué hace `soso-install`:

1. **Comprueba el destino y enseña el plan.** Rechaza el disco de arranque, cualquier disco que
   no sea NVMe y todo disco con particiones de otro sistema (swap, LVM,
   Windows, raíces Linux con GUID propio); las lista y dice para qué se usa
   cada uno antes de negarse. Para sobrescribirlo de todos modos hace falta
   `--force` **y** teclear el nombre del disco. Antes de tocar nada enseña qué se
   borra, qué se conserva y cómo quedan las particiones. En un disco que ya
   tiene soso v12 siempre pide teclear su nombre, también con `--yes`.
2. **Reparte el disco**: arranque (512 MiB), sistema (un cuarto del disco, hasta
   64 GiB) y modelos. Si ya había modelos, su partición se queda donde está.
3. **Instala el sistema** archivo a archivo en SosoFS v12, copia los modelos del
   live si el disco no tenía, y vuelve a leerlo todo para comprobarlo. Lo último
   que escribe es lo que hace válido el sistema: si se corta la luz antes, el
   disco no arranca, pero basta con repetir la instalación. Los modelos no se
   tocan en ningún momento.
4. **Anota la petición de arranque** en `SOSOBOOT.TXT` de la ESP del pendrive.
   El kernel no puede tocar la NVRAM (ya no hay Runtime Services UEFI cuando
   corre soso), así que lo hace el shim en el siguiente arranque del USB.

`soso-install status` enseña el estado de esa petición: `INSTALL <guid>`
mientras está pendiente y `DONE Boot0007 soso` cuando el shim la ha atendido.

Copiar el pendrive a un disco desde Linux (`install-disk`, `install-soso.sh`) ya
no sirve: el live arranca de una raíz v12 propia, y una copia no tiene ni claves
ni arranque de instalación. Los dos lo avisan y no escriben nada.

### Grabar el pendrive live

```sh
# En la máquina de desarrollo:
cargo xtask flash-usb-live /dev/sdX --yes   # mide el stick y empaqueta qwen27-iq3

# Escalera automática (solo con SOSO_LIVE_AUTO_MODEL=1; Gemma 4 va en Q4_0 de QAT):
#   8 GB  → qwen3-4b-instruct-2507
#  16 GB  → gemma-4-12b
#  32 GB+ → qwen3.8-27b
# La primera vez descarga desde Hugging Face (puede tardar horas en modelos grandes).
# Sin descargas: el mayor ya materializado que quepa en el stick:
# sudo env SOSO_LIVE_OFFLINE=1 cargo xtask flash-usb-live /dev/sdX --yes

# Sin pendrive conectado (qwen27-iq3) o simular capacidad:
cargo xtask package-usb-live
SOSO_LIVE_CAPACITY=64G cargo xtask package-usb-live

# En placa: ask  o  soso-llm run <modelo> --prompt "hola" --max 32
# (<modelo> = el empaquetado: qwen27-iq3 por defecto; con escalera, tinyllama, mistral-7b, gemma-4-12b o qwen3.8-27b)

# Override manual:
# SOSO_MODELS_DIR=target/mi-modelo cargo xtask flash-usb-live /dev/sdX --yes

# Tras el primer flash: actualizar solo kernel/rootfs (sin reescribir modelos):
# cargo xtask flash-usb-live /dev/sdX --yes --skip-models

```

### Si tu firmware ignora la entrada nueva

Algunas placas rehacen el orden de arranque por su cuenta. La entrada sigue
existiendo: elige el disco en el menú de arranque (F12) o súbela en la BIOS.
Y si prefieres arrancar soso desde el GRUB de Linux, con el USB conectado:

```sh
sudo /media/$USER/SOSOINSTALL/install-soso.sh --grub-only /dev/nvme1n1
```

soso no puede hacer esto por sí mismo: `grub.cfg` vive en la partición ext4 de
Linux y soso no escribe ext4 — que es justo lo que no debe tocar.

### Arranque

Reinicia. Elige **soso** (o Linux) en el menú de la placa. Dentro de soso:
consola serie, pantalla, o SSH (`ssh -i target/soso_test_key soso@<ip>`).

### Desinstalar

Borra la entrada desde la BIOS de la placa (o el disco entero). Si añadiste la
entrada de GRUB:

```sh
sudo rm /etc/grub.d/41_soso
sudo update-grub
```

Linux no se modifica en ningún caso.

---

## Resumen rápido

```sh
# --- QEMU (desarrollo) ---
cargo xtask run
ssh -tt -i target/soso_test_key -p 2222 soso@localhost

# --- Dentro de sosh ---
uname                        # versión, memoria, disco, red
soso-update estado          # medio de arranque, versión rootfs, kernel, buzón
pwd
cd /tmp
echo hola > nota.txt
cat nota.txt
sal-contar nota.txt          # si está incluido el paquete Sal
ls /
ls /models

# Socker Compose en soso 0.4.0
cd /share/socker
socker compose config
socker compose up -d
socker compose ps
socker exec demo-servidor socker-prueba resuelve servidor
socker compose down
cd /tmp

# LLM
ask ¿cuánto es 2 > 1?       # texto literal al modelo (askd en :7420)
ask                         # modo interactivo
ask-modelo                  # ver/cambiar modelo de ask
soso-llm run tiny --prompt hola

# Modelos desde la red (requiere HTTPS)
soso-hf search llama
soso-hf pull org/repo --name mi-modelo

# Voz y web
voz                         # dictado → línea (Enter confirma)
soso-web --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html
soso-web https://example.com

# Red (placa real)
ip                          # IPv4 para SSH
ping -c 1 192.168.68.1      # pasarela (la de `ip`)
wifi scan
wifi setup                  # o el asistente al abrir sosh sin credenciales
wifi connect MiRed MiClaveWPA2

# Instalación / actualización (live o NVMe instalado)
soso-install                  # elige disco; list para solo mirar
soso-update comprobar
soso-update aplicar           # reiniciar después
notifybug describe el fallo   # issue en GitHub (token en /etc/notifybug.conf)

cat /etc/motd
mkdir prueba
rm -r prueba
reboot                      # reinicia; en QEMU cierra la sesión
halt

# Salir de QEMU
# Ctrl-A X
```

**Pendrive live:** grabar con `cargo xtask flash-usb-live /dev/sdX --yes` (desde
Linux, en el repo). Log del último arranque: `cargo xtask sosolog`.
