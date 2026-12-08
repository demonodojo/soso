---
name: soso-wifi
description: >-
  soso WiFi Intel (iwlwifi/lxdde) — AX211/AX200, firmware TLV, WPA2 EAPOL,
  VFIO and hostcheck. Use when modifying lxdde/ports/iwlwifi, kernel/lxdde/wifi.rs,
  net/wifi_wpa.rs, wificonf, SOSOWIFI.TXT, scripts l6-wifi-* / l6-iwl-* /
  l6-rog-red-*, or diagnosing scan/assoc/ALIVE and ROG link drops (GPU/update).
---

# soso — WiFi Intel (iwlwifi)

## Plan aplicable y seguimiento

Para implementar o retomar una entrega, leer
[Identificación y seguimiento de planes](../soso-architecture/references/planes.md).
Localizarla en `docs/WIFI-OPERATIVA.md` o el plan señalado por el usuario y
correlacionar el diagnóstico por chip, firmware y build. Si habilita una tarea
de automejora, enlazar el bloqueo con su ID Txx sin cambiar al plan del archivo
abierto en el IDE. Registrar por separado hostcheck, ALIVE, scan, asociación y
tráfico real; pasar una etapa no completa las siguientes. Persistir el próximo
paso y actualizar plan/matriz con sus respectivas evidencias.

Driver **first-party** en `lxdde/ports/iwlwifi/` (no es un port de mac80211
completo). Transporte PCIe + firmware TLV + MVM scan/assoc/TX mínimos.
Supplicant WPA2 en kernel Rust (`kernel/src/net/wifi_wpa.rs`).

## Chips

| PCI ID | Chip | Context-info | Firmware | PNVM |
|--------|------|--------------|----------|------|
| `8086:7f70`, `51f0`, `54f0` | AX211 | gen3 | `iwlwifi-so-a0-gf-a0-{89,77}.ucode` | `iwlwifi-so-a0-gf-a0.pnvm` |
| `8086:2723` | AX200 | gen2 | `iwlwifi-cc-a0-{77,74,73,72,66}.ucode` | no |
| `8086:24fd` | 8265 (familia 8000) | no (FH/ICT) | `iwlwifi-8265-36.ucode` | no |

`iwl->family` (8000 / 22000 / AX210); `gen3` solo si familia AX210. El live
perfil `live-usb` ya incluye `SOSO_LXDDE_MODE=nouveau,iwlwifi`.

Firmware en `rootfs/lib/firmware/`. `lx_request_firmware` prueba alternativas
en silencio; el fallo lo canta el llamante (`iwl_ax211: firmware no encontrado`).

## Archivos

| Path | Rol |
|------|-----|
| `iwl_ax211.c` | probe PCI, carga ucode/pnvm, arranque gen2/gen3/8000 |
| `iwl_fw.c` | parser TLV (`SEC_RT` lmac/umac, paging, pnvm) |
| `iwl_trans.c` | context-info, colas MTR/MCR/RX, espera ALIVE |
| `iwl_trans_8000.c` | carga FH + ICT (8265); plan comprobable en host |
| `iwl_mvm.c` | scan UMAC, assoc, TX |
| `iwl_mvm_data.c` | 802.11 ↔ Ethernet (RX/TX), puro y comprobable en host |
| `iwlwifi_lx.c` | exports C → Rust (`lx_iwlwifi_*`) |
| `lxdde/shim/src/{iwlwifi,skbuff,netdev,cfg80211,mac80211}_lx.c` | shims mínimos |
| `crates/soso-wpa2/` | máquina WPA2-PSK/CCMP `no_std`, con su banco de host |
| `kernel/src/net/wifi_wpa.rs` | supplicant: 4-way, `mantener`, reconexión |
| `kernel/src/lxdde/wifi.rs` | sondeo, MSI-X (`arm_irqs`), soft path, huecos >500 ms |
| `iwl_trans.c` | `iwl_trans_irq_top` / `enable_runtime_ints` (CSR_INT ack sin drenar) |
| `docs/PLAN-IRQ-PENDIENTES.md` | I1 MSI iwlwifi (y resto de IRQs pendientes) |
| `kernel/src/lxdde/timer.rs` | `sleep_ms`: bombeo `net`/`wifi` en BSP |
| `kernel/src/task/mod.rs` | yield forzado si `mantener` >100 ms |
| `kernel/src/drivers/wificonf.rs` | lee `SOSOWIFI.TXT` (ESP, 8.3) |
| `tools/iwl-hostcheck/main.c` | parser TLV contra blobs reales |
| `tools/iwl-hostcheck/rx_datapath_test.c` | descriptores RX por generación + datos + anillo TX |
| `tools/iwl-hostcheck/ring_soak_test.c` | anillos RX/TX + salud (TX/RX/SW_ERR) |
| `tools/iwl-hostcheck/fw_errlog_test.c` | punteros ALIVE + volcado error LMAC sintético |
| `scripts/l6-wifi-capture-4way.sh` | captura un 4-way real (hwsim + hostapd) como fixture |
| `scripts/l6-rog-red-watch.sh` | ping/SSH cada 5 s al ROG (cruzar con SOSOLOG) |
| `scripts/l6-rog-red-hw-run.sh` | checklist placa + copia opcional de `kernel.log` |

## Pila en soso

1. `lxdde` probe → firmware ALIVE (`UCODE_ALIVE_NTFY`). **«ALIVE degradado» no vale.**
2. Tras ready: `wifi::arm_irqs()` (MSI-X o INTx). Top-half = `lx_iwlwifi_irq_top`
   (ack `CSR_INT`); soft path = `wifi::poll` + `net::poll`. El sondeo periódico
   sigue como red de seguridad. Log: `wifi: MSI-X vector=…`.
3. Syscalls `wifi_scan=56`, `wifi_status=57`, `wifi_connect=58` (`psk_len=0` = abierta).
4. Autoconnect al arranque si `modes.iwlwifi` y ALIVE: `wifi_wpa::autoconnect()`.
5. Credenciales: `SOSOWIFI.TXT` en la ESP (`ssid=` / `psk=`) o `/etc/wifi.conf`.
6. Tras asociación: DHCP **sin** fallback 10.0.2.x. Backend `NicDev::LxWifi`
   (prioridad si ya está asociado; si no, ethernet primero).
7. SSH en placa: puerto **22** (no 2222).

sosh / kshell: `wifi scan|status|connect <ssid> [psk]`.

## Comandos

```bash
cargo xtask lx-build iwlwifi
./scripts/l6-iwl-fw-hostcheck.sh          # parser SEC_RT vs ucode del rootfs (~1 s)
# Si /tmp está lleno: TMPDIR=target/iwl-hostcheck ./scripts/l6-iwl-fw-hostcheck.sh
cargo test -p soso-wpa2                   # supplicant WPA2: vectores + transcripciones
sudo ./scripts/l6-wifi-capture-4way.sh    # una vez: 4-way real de hostapd → fixture
sudo ./scripts/l6-wifi-vfio-test.sh       # VFIO AX211 → QEMU; GO = ALIVE real
# ROG (AX200): vigía en host mientras corres escenarios en placa
./scripts/l6-rog-red-watch.sh <IP> target/rog-red-YYYY-MM-DD
./scripts/l6-rog-red-hw-run.sh            # recoger logs (no uses /tmp del host)
# Live (nouveau+iwlwifi ya van): editar SOSOWIFI.TXT en ESP p1.
# Agente: monta p1 con udisksctl (skill soso-live, sin sudo/TTY); no uses cargo xtask sosolog.
# El agente no graba el USB (sudo pide contraseña, no hay TTY); deja el comando:
cargo xtask flash-usb-live /dev/sdX --yes --only kernel
```

Informe ROG red: [`docs/DIAGNOSTICO-ROG-2026-10-24.md`](../../docs/DIAGNOSTICO-ROG-2026-10-24.md).

VFIO: `SOSO_WIFI_BDF` (default `80:14.3`), log `target/wifi-vfio-serial.log`.
QEMU nic: `SOSO_QEMU_NIC=vfio:<BDF>` + `SOSO_LXDDE_MODE=iwlwifi`.

## Gotchas

- **Ethernet viva en live con iwlwifi activo.** El `e1000e` nativo se inicializa
  salvo que el *port* lxdde `e1000e` lleve ese chip (`if !modes.e1000e`).
  Gatearlo también por `modes.iwlwifi` deja la ethernet muerta: el live siempre
  lleva iwlwifi compilado.
- **No hay fallback slirp en WiFi ni rtl8169 de placa.** Sin lease DHCP no hay
  10.0.2.15.
- **PNVM solo gen3.** AX200 no lo pide; AX211 sí (`iwl_fw_parse_pnvm`).
- **Anillo RX: dos formatos, no uno (2026-09-15).** gen3 usa
  `iwl_rx_transfer_desc` (16 B, `rbid` fuera de la dirección) y
  `iwl_rx_completion_desc` (32 B, `rbid` en el offset 4); gen2 usa `__le64
  (addr|vid)` y un `__le32`. El VID va de 1 a N y designa el buffer `VID-1`; el
  0 es «ranura vacía». Con el formato de gen2 en gen3 el síntoma es `timeout
  ALIVE` con recepciones vacías, no un fallo de firmware.
- **Descriptor de MPDU: 48 B en AX200, 56 en AX211 (`IWL_RX_DESC_SIZE_V3`).**
  Nunca los 4 de `iwl_rx_mpdu_res_start`: eso desplaza la trama 802.11 52 B.
- **`DATA_PATH_GROUP` id 1 es `UPDATE_MU_GROUPS_CMD`**, no una notificación de
  Ethernet. Los datos llegan por `REPLY_RX_MPDU_CMD` y hay que convertirlos
  (`iwl_mvm_rx_to_eth`); entregar aquel cuerpo a smoltcp era inventar paquetes.
- **TX de datos: ToDS y LLC/SNAP.** `frame[1]=0x02` es FromDS (lo que manda un
  AP); una estación pone `0x01`. `addr3` es el **destino Ethernet**, no el
  BSSID. La carga va tras LLC/SNAP, no es la trama 802.3 entera.
  `IWL_TX_FLAGS_ENCRYPT_DIS` sólo mientras no haya claves: con la API nueva de
  TX el firmware pone cabecera CCMP, PN y el bit Protected.
- **Doble banda: se prefiere 5 GHz.** `iwl_mvm_pick_bss` elige el mejor BSS
de cada banda del SSID pedido y devuelve el de 5 GHz si no pierde más de
`IWL_BSS_MARGEN_BANDA_DB` (8 dB) frente al de 2,4; con más desventaja se
queda en 2,4. Antes ganaba siempre «más señal», que en la práctica era el
2,4 (Rutilo canal 10, ~6 Mbit/s).
- **Asociada ≠ autorizada.** `iwl_ax211_connected()` es la asociación;
  `iwl_ax211_authorized()` es lo que puede usar IP. `net::wifi_link_up()` y
  `WIFI_FLAG_AUTHORIZED` miran la segunda: con la primera, DHCP arrancaba antes
  de que hubiera claves.
- **EAPOL tiene cola propia** (`iwl_ax211_rx_eapol`). Compartirla con los datos
  deja que smoltcp se lleve M1/M3 y el 4-way se cuelga sin decir nada.
- **La GTK necesita `STA_KEY_MULTICAST`, su Key ID del KDE y ranura propia**
  (`iwl_mvm_install_gtk`). Sin el bit, el firmware la registra como otra clave
  de pares y el tráfico de difusión no se descifra. CCMP cifra con la **TK**
  (`ptk[32..48]`), nunca con la KCK.
- **AX200 gen2 timeout ALIVE (INT=0):** restockear el anillo RX con
  `rx_write = IWL_GEN2_RX_N - 1` antes de `UREG_CPU_INIT_RUN` (como gen3). Con
  WIDX=0 el firmware no recibe RBD y no manda `UCODE_ALIVE_NTFY`.
- **Nunca dejar `memcmp`/`memcpy`/… como dummy.** `lx-build` stubbea lo
  undefined con `lx_emul_trace_and_stop`. Ese símbolo se enlaza al kernel y
  pisa el de `compiler_builtins`: el live se clava en `boot: live-disk` con
  `lx: lxdde: stub trace: memcmp` al comparar el GPT. Implementar en
  `lxdde/shim/src/shims.c` y listar en `provided_symbols()`.
- **QEMU no emula ninguna tarjeta WiFi.** No hay modelo 802.11 upstream (QEMU
  8.2 lista 0). `mac80211_hwsim` y `virt_wifi` simulan por encima de mac80211,
  que soso no usa: no sirven para el driver. El único camino con silicio es
  VFIO. Lo que **sí** aporta hwsim es un AP real (hostapd) para capturar un
  4-way y contrastar el supplicant con una implementación ajena:
  `scripts/l6-wifi-capture-4way.sh`.
- **Un modelo de firmware no descubre formatos.** `ring_soak` caza que las dos
  mitades del driver se contradigan bajo carga (buffer publicado dos veces,
  reciclado antes de tiempo, TFD reutilizado sin confirmar), pero sale de la
  misma lectura de la especificación que el driver: si el formato está mal, los
  dos se equivocan igual. Por eso el arreglo de descriptores necesita placa.
- **Punteros de cola TX módulo `max_tfd_queue_size`, no módulo la cola
  (2026-10-10).** 256 en 22000/8000, 65536 en AX210 (`txq_ptr_mask`). La ranura
  es `ptr & (n-1)` y el doorbell lleva el puntero completo. Envolver a 16
  hacía bajar el doorbell de 15 a 0: el hardware veía 241 TFD pendientes y
  reenviaba tramas viejas (DNS con `id=distinto`, TCP al CDN muerto).
  `ring_soak` lo vigila comparando doorbell − lectura HW con lo que hay en vuelo.
- **Un RB lleva varios paquetes hasta AX210** (`iwl_trans_rx_rb`): alineados a
  64 B, hasta `FH_RSCSR_FRAME_INVALID`. Leer sólo el primero perdía el
  `RX_MPDU` que viaja detrás de un `TX_CMD`.
- **`seq_ctrl` de datos no QoS lo pone el driver** (`tx_seq_ctrl += 0x10`): la
  API TX gen2/gen3 no tiene `TX_CMD_FLG_SEQ_CTL`, el firmware no lo rellena.
- **El supplicant vive tras el 4-way** (`wifi_wpa::SESION` + `mantener()` desde
  el scheduler): renovación de GTK y M3 repetido. Sin respuesta, el AP
  desautentica. Una clave ya en uso no se reinstala (KRACK).
- **Caída de enlace** (`iwl_mvm_link_down`: DEAUTH/DISASSOC del BSSID, >16
  beacons perdidos) → `net::on_wifi_lost` → reconexión con retroceso 2→60 s
  que **rearranca el firmware** (`reset_link` + `ensure_ready`): soso no tiene
  el desmontaje de MAC/STA/colas de mac80211.
- **Vigilante de salud (2026-10-11).** Sin IRQ de la tarjeta, un firmware
  caído o una cola TX de datos parada dejaban la red muda sin una línea
  (ROG, `soso-update aplicar`: los 5 DNS callados, sin contadores ni caída).
  `wifi_wpa::mantener` → `vigilar_salud` → `iwl_trans_check_health`:
  `CSR_INT` con `SW_ERR`/`HW_ERR` → causa 4 «firmware caído»; cola de datos
  con tramas y sin confirmar 2,5 s (`IWL_DEF_WD_TIMEOUT`) → causa 5 «cola TX
  atascada». Ambas tiran el enlace y reconectan por el camino de arriba. En
  SOSOLOG: `iwl_trans: firmware caído …` o `iwl_trans: cola TX de datos …
  atascada` con `rb_hw`/`rx_read`/`rx_hold`/`rb_stop`/`rx_pend`: si
  `rb_hw == rx_read` el firmware ya no entrega RX; `rb_stop=1` con
  `rx_pend>0` es el drenaje parado por la trama aparcada. Banco:
  `ring_soak` (`salud`).
- **Volcado de error del firmware (2026-10-24).** Tras `UCODE_ALIVE_NTFY` se
  guardan los punteros `error_event_table` / `error_info_addr` (como Linux
  `mvm/fw.c`). Ante `SW_ERR`/`HW_ERR`/`CT_KILL`/`RF_KILL`, `iwl_trans_dump_fw_errors`
  lee la tabla LMAC/UMAC por `HBUS_TARG_MEM_*` y escribe
  `iwl_trans: error fw lmac… id=0x… (nombre) pc=…`. Banco: `fw_errlog_test`.
- **RX parado (2026-10-24).** Si ya hubo tráfico RX, no hay tramas TX
  pendientes y `rx_read` no avanza 3 s → causa 6 «RX parado»
  (`IWL_LINK_LOST_RX_STUCK`) con `rb_hw`/`rx_pend`. Banco: `ring_soak` (`salud`).
- **Anillo RX gen2 = 256 RBD (2026-10-24).** Linux 22000 usa hasta 2048;
  soso pasó de 32 a 256 (`IWL_GEN2_RX_N`, context-info `RB_CB_SIZE` 2^8).
- **Huecos de sondeo (2026-10-24; FATLOG 2026-11-16).** Si `wifi::poll` o `mantener` llevan >500 ms
  sin correr, el kernel avisa (`wifi: sondeo parado …` con causa: volcado del
  log, transporte ocupado o planificador BSP). Tras el primer aviso, resume cada
  30 s en lugar de inundar la consola. La línea `wifi: pérdidas` incluye
  `sondeo_max`. El flush incremental de FATLOG limita cada vuelta a una escritura
  de sector (512 B); la causa «volcado del log» usa la duración de esa
  transacción reciente, no el tiempo total acumulado entre vueltas. En la BSP,
  `lx_mdelay` bombea red cada ms y el tick fuerza
  `schedule_inner` si `mantener` lleva >100 ms (inferencia GPU sin matar la
  WiFi). Ver también **`soso-gpu`** (`launch_wait_sem`).
- **Reconexión visible (2026-10-24).** Tras caída: `wifi: enlace perdido …`,
  `wifi: reconectando … (recover + scan/assoc/4-way)`, `iwlwifi: etapa recover …`,
  y cada 60 s sin enlace una línea de estado. `parse-logs` marca `reconexion: ok`
  con `etapa recover ok` o `wifi: reconectando … recover`.
- **ROG ≠ AX211.** ASUS ROG Strix usa **AX200** (`8086:2723`, gen2). No confundir
  firmware PNVM ni tamaños de descriptor con AX211.
- **La IP no se encola.** `rx_pend` guarda una trama. Con ella ocupada, el
  drenaje se para en el siguiente MPDU y no recicla el RB: smoltcp pide tramas
  en bucle y se las lleva todas. EAPOL sigue en su cola de 4. Antes de
  `authorized` no se aparca, para no frenar el 4-way. `lxdde::poll` fuera de
  `receive` puede dejar esa única trama aparcada; no vacía el anillo.
- **Contadores en SOSOLOG, no en `wifi status`:** línea `wifi: pérdidas …`
  cada ≥10 s si cambian. `WifiStatus` es ABI fija y el live se graba a menudo
  con `--only kernel`.
- **La secuencia TX sólo lleva 8 bits de índice.** Una respuesta repetida de un
  TFD ya reutilizado es indistinguible de la legítima; `iwl_trans_tx_reclaim`
  sólo puede ignorar las que apuntan por detrás de la cabeza, igual que
  `iwl_txq_reclaim` de Linux. No pidas más al driver.
- **Secuencia HCMD:** identifica el índice de 8 bits del TFD, no el índice
  módulo 32 de los búferes HCMD. El banco verifica 300 comandos y descarta
  respuestas atrasadas de una vuelta de búferes.
- **Hostcheck antes de gastar un ciclo VFIO.** Compila `iwl_fw.c` en host contra
  los `.ucode` del rootfs; afirma lmac/umac de `SEC_RT`, CMD_VERSIONS/PHY_SKU,
  doorbell `qid<<16` (`0x00000001`, cola HCMD=0), secuencia `QUEUE_TO_SEQ|INDEX_TO_SEQ`, y
  tamaño fijo SCAN_REQ_UMAC v14–17 (`sizeof` 2112 B, `channel_config[67]`;
  `count` no desplaza periodic/probe). Flags V2: PASS_ALL=BIT(1),
  ITER_COMPLETE=BIT(2). MAC CSR en `mac_addr_from_csr=0x380`, no 0x000/008.
- **Doorbell HBUS_TARG_WRPTR (2026-09-09).** `write_ptr | (qid << 16)`, no
  `qid << 8`. Cabecera wide: `QUEUE_TO_SEQ(qid) | INDEX_TO_SEQ(slot)`; versión
  del cmd desde TLV CMD_VERSIONS.
- **Cola HCMD (2026-09-09).** `IWL_MVM_DQA_CMD_QUEUE=0` (Linux 6.6). El 9 es
  `IWL_MVM_DQA_AP_PROBE_RESP_QUEUE`; doorbell erróneo deja al FW sordo tras ALIVE.
- **Init MVM tras ALIVE (2026-09-09).** `iwl_mvm_run_init()`: INIT_EXTENDED_CFG
  (`init_flags=1<<IWL_INIT_NVM` = 2) → NVM_ACCESS_COMPLETE → PHY_CFG sólo gen3 →
  esperar `INIT_COMPLETE_NOTIF` antes de scan. Sin INIT_COMPLETE no marcar radio lista.
- **8265 / familia 8000 (2026-11-15, pendiente de placa).** La imagen INIT
  lee NVM con `NVM_ACCESS_CMD`, calibra con TX_ANT y PHY_CFG de INIT y recoge
  las secciones PHY DB hasta `INIT_COMPLETE_NOTIF`; RT recibe PHY DB y PHY_CFG
  de RT. El firmware 8265-36 exige además `FW_PAGING_BLOCK_CMD`: CSS y cinco
  bloques DMA con 39 páginas en total. El hostcheck usa el ucode real y cubre
  su contenido, lectura NVM, límites, fallo de calibración y
  recuperación, pero no acredita scan, asociación ni DHCP físicos. Ver
  `docs/DIAGNOSTICO-HP-2026-11-15-FLUSH34.md`.
- **Scan UMAC v14–17.** Estructura completa v17 (2112 B). Versiones
  explícitas 6 y 14–17; el resto se rechaza. Flags V2, no los BIT(2)/BIT(5)
  viejos. Canales desde perfil NVM/MCC (activo/pasivo); fallback 2.4+5.
  Fin de scan por UID: vacío+COMPLETE es resultado vacío; BSS sin fin no
  acredita scan. HCMD: match grupo+id+seq, no notif (`SEQ_RX_FRAME`), no
  pisar pending, timeout envenena el slot.
- **RX post-ALIVE (2026-09-09).** AX200 (`!gen3`): saltar `IWL_RX_DESC_SIZE_V1`
  (48 B) en MPDUs; AX211 usa `iwl_rx_mpdu_desc`. `SCAN_COMPLETE_UMAC` acepta grupo
  legacy además de LONG. Log RX: `(grp,id,seq,len)`.
- Credenciales: ESP primero (`wificonf`), luego `/etc/wifi.conf`. El hueco ESP
  es 4 KiB pre-creado y contiguo (mismo patrón `espfat` que SOSOLOG).
- **802.11n (desde 2026-12-08).** Antes la asociación era legacy: sin HT ni WMM,
  datos no QoS a 6 Mbit/s fijos (CMD_RATE) y, en 2,4 GHz, sólo 1–18 Mbit/s
  anunciados; la ROG bajaba a ~650 KB/s (Rutilo canal 10: una trama de 1509 B
  cada ~2,1 ms, sin pérdidas). Ahora, si el beacon trae HT Capabilities **y**
  WMM (`iwl_mvm_ht_select`; sin WMM no hay HT): HT Cap (20 MHz, LDPC, SGI20,
  MCS 0–15 con dos cadenas) + WMM en la Assoc Request, `MAC_QOS_FLG_TGN`,
  STA MIMO2, TLC en modo HT, datos como **QoS Data TID 0** (cabecera de 26 B:
  2 B de relleno detrás y bit `TX_CMD_OFFLD_PAD`; `seq` propio del TID) y tasa
  del TLC salvo EAPOL. RX: relleno `MFLG2_PAD` tras cabecera+IV, duplicados
  por Retry+seq (`iwl_mvm_rx_is_dup`).
  **Block Ack de RX (A-MPDU):** el ADDBA Request se apunta en el RX y lo
  atiende `iwl_mvm_ba_poll` desde `iwl_ax211_poll`. El alta en el firmware va
  **asíncrona** (ADD_STA MODIFY `ADD_BA_TID`, o `RX_BAID_ALLOCATION_CONFIG_CMD`
  con `CAPA_BAID_ML_SUPPORT`): una síncrona se colgaría, porque con la cola de
  RX sin sitio el drenaje se para en el siguiente MPDU (`iwl_trans_rx_rb`) y la
  respuesta queda detrás. La respuesta la recoge `iwl_mvm_ba_cmd_resp` desde el
  RX y **sólo entonces** sale el ADDBA Response (éxito con BAID; si no, o sin
  respuesta en 1 s, status 37). Mientras un alta espera no se mandan bajas:
  `ba_cmd_skip` descuenta las respuestas de bajas anteriores. Log:
  `Block Ack RX TID n activo (BAID b, ventana w, ssn s)`.
  **Reordenación** (`iwl_mvm_reorder_*` en `iwl_mvm_data.c`, Linux
  `iwl_mvm_reorder`): tramas Ethernet guardadas en `sn % win` (ventana potencia
  de 2, ≤ 64), salen en orden hasta el NSSN del descriptor, de `FRAME_RELEASE`
  / `BAR_FRAME_RELEASE` o de un BAR; un hueco se salta a los 100 ms. Hasta 2
  sesiones. La entrega ya no es una trama aparcada (`rx_pend`) sino `rxq` de
  256; el drenaje deja de consumir MPDU si quedan menos de `IWL_RXQ_RESERVA`
  (2 ventanas + 2) huecos. `g_iwl` ocupa ~600 KB de BSS por esto.
  Contadores en la línea `wifi: pérdidas … block_ack=… reorden_tiradas=… reorden_huecos=…`. Prefiere 5 GHz desde
  -70 dBm (`IWL_BSS_5GHZ_BUENA_DBM`) además del margen de 8 dB. Medir: servir
  un fichero por HTTP desde el host (`python3 -m http.server`) y
  `bajar http://IP:PUERTO/f --veces 2` en la placa; separa red de TLS.
  Para bisecar: `IWL_HT_ENABLE` a 0 en `iwl_mvm_assoc.c` (vuelve a legacy).

Detalle de red/SSH/hwscan: skill **`soso-architecture`**. Empaquetado live:
**`soso-live`**.

## Matriz hardware (A8)

Entradas seed: `ax211-wifi` (`8086:7f70`), `ax200-wifi` (`8086:2723`) en
[`docs/hw-matrix.json`](../../docs/hw-matrix.json).

Tras SOSOLOG de placa, el agente **sí** actualiza la matriz (`parse-logs`
`--id ax200-wifi` en ROG, `--id ax211-wifi` en GB205). Monta la ESP con
`udisksctl` (skill **soso-live**), no `cargo xtask sosolog`. No uses
`--boot-ok` ni marques `alive: ok` sin `UCODE_ALIVE_NTFY` en el log.
`timeout ALIVE` / `alive=false` = fail. Marcadores de estabilidad (oct 2026):
`iwl_trans: error fw`, `RX parado`, `wifi: sondeo parado`, `wifi: reconectando`.

```bash
./scripts/l6-iwl-fw-hostcheck.sh          # host, ~1 s
sudo ./scripts/l6-wifi-vfio-test.sh       # VFIO → ALIVE real
cargo xtask hw-matrix parse-logs --id ax200-wifi --sosolog target/rog-red-*/SOSOLOG.txt
cargo xtask hw-matrix show
```

Guía: [`docs/HW-MATRIX.md`](../../docs/HW-MATRIX.md). Estado: [`docs/ESTADO.md`](../../docs/ESTADO.md).
