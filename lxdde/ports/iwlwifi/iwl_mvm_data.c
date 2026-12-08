/* Conversión 802.11 ↔ Ethernet del camino de datos.
 *
 * Aislado del transporte a propósito: son funciones puras sobre buffers, así
 * que el banco del host (tools/iwl-hostcheck/rx_datapath_test.c) las ejecuta
 * con tramas reales sin montar ni un anillo DMA.
 *
 * Referencia: net/mac80211/rx.c `ieee80211_data_to_8023_exthdr()` y
 * net/mac80211/tx.c `ieee80211_build_hdr()` de Linux 6.6.
 */

#include "lx_emul.h"
#include "iwl_internal.h"
#include "iwl_ax211.h"

extern void *memcpy(void *dst, const void *src, unsigned long n);
extern void *memset(void *dst, int c, unsigned long n);
extern int memcmp(const void *a, const void *b, unsigned long n);

#define FC_TYPE_MASK        0x000cu
#define FC_TYPE_DATA        0x0008u
#define FC_SUBTYPE_MASK     0x00f0u
#define FC_SUBTYPE_NODATA   0x0040u /* Null / QoS-Null: sin cuerpo */
#define FC_SUBTYPE_QOS      0x0080u
#define FC_TODS             0x0100u
#define FC_FROMDS           0x0200u
#define FC_PROTECTED        0x4000u
#define FC_ORDER            0x8000u

#define IEEE80211_HDR_LEN   24
#define IEEE80211_QOS_LEN   2
#define IEEE80211_HT_CTL_LEN 4
#define IEEE80211_CCMP_HDR_LEN 8
#define LLC_SNAP_LEN        8
#define ETH_HDR_LEN         14

static const uint8_t rfc1042_hdr[6] = { 0xaa, 0xaa, 0x03, 0x00, 0x00, 0x00 };
static const uint8_t bridge_tunnel_hdr[6] = { 0xaa, 0xaa, 0x03, 0x00, 0x00, 0xf8 };

static uint16_t fc_of(const uint8_t *f)
{
    return (uint16_t)f[0] | ((uint16_t)f[1] << 8);
}

static int mac_is_group(const uint8_t *a)
{
    return (a[0] & 1) != 0;
}

/* Longitud real de la cabecera 802.11, con QoS y HT Control. */
int iwl_80211_hdrlen(uint16_t fc)
{
    int len = IEEE80211_HDR_LEN;

    if ((fc & (FC_TODS | FC_FROMDS)) == (FC_TODS | FC_FROMDS))
        len += 6; /* addr4 */
    if ((fc & FC_TYPE_MASK) == FC_TYPE_DATA) {
        if (fc & FC_SUBTYPE_QOS)
            len += IEEE80211_QOS_LEN;
        if (fc & FC_ORDER)
            len += IEEE80211_HT_CTL_LEN;
    }
    return len;
}

/* Comprueba lo que el firmware dice del descifrado de una MPDU protegida.
 * 0 = utilizable; distinto de 0 = descartar. */
int iwl_rx_crypto_ok(uint32_t status)
{
    if ((status & IWL_RX_MPDU_STATUS_SEC_MASK) != IWL_RX_MPDU_STATUS_SEC_CCM)
        return -1;
    if (!(status & IWL_RX_MPDU_STATUS_DECRYPTED))
        return -1;
    if (!(status & IWL_RX_MPDU_STATUS_MIC_OK))
        return -1;
    return 0;
}

/* MPDU 802.11 de datos → trama Ethernet.
 *
 * `status` es el DW5 del descriptor de recepción. Devuelve los bytes escritos
 * en `out`, o un valor negativo con el motivo del descarte:
 *   -1 no es una trama de datos entregable
 *   -2 direcciones que no son de este BSS o no van a esta estación
 *   -3 problema de cifrado (sin proteger con claves puestas, o mal descifrada)
 *   -4 encapsulado LLC/SNAP ausente o truncado
 *   -5 no cabe en `out`
 */
int iwl_mvm_rx_to_eth(const struct iwl_ax211_priv *iwl, const uint8_t *frame, int flen,
                      uint32_t status, uint8_t *out, int outmax)
{
    return iwl_mvm_rx_to_eth_pad(iwl, frame, flen, status, 0, out, outmax);
}

/* Igual, con el relleno que el firmware mete para alinear la carga a 4 B
 * (`IWL_RX_MPDU_MFLG2_PAD`, cabecera QoS de 26 B): 2 B tras la cabecera y el
 * IV, contados en `flen` (Linux rxmq.c `iwl_mvm_create_skb`). */
int iwl_mvm_rx_to_eth_pad(const struct iwl_ax211_priv *iwl, const uint8_t *frame, int flen,
                          uint32_t status, int pad, uint8_t *out, int outmax)
{
    uint16_t fc;
    int hdrlen;
    int off;
    const uint8_t *da;
    const uint8_t *sa;
    const uint8_t *bssid;
    const uint8_t *snap;
    int payload;

    if (!iwl || !frame || !out || flen < IEEE80211_HDR_LEN)
        return -1;
    fc = fc_of(frame);
    if ((fc & FC_TYPE_MASK) != FC_TYPE_DATA)
        return -1;
    if (fc & FC_SUBTYPE_NODATA)
        return -1;
    /* Estación en modo infraestructura: sólo llegan tramas del AP (FromDS).
     * Las de 4 direcciones y las ToDS son de otra topología. */
    if ((fc & (FC_TODS | FC_FROMDS)) != FC_FROMDS)
        return -1;

    hdrlen = iwl_80211_hdrlen(fc);
    if (flen < hdrlen)
        return -1;
    da = frame + 4;
    bssid = frame + 10;
    sa = frame + 16;
    if (memcmp(bssid, iwl->bssid, 6) != 0)
        return -2;
    if (!mac_is_group(da) && memcmp(da, iwl->mac, 6) != 0)
        return -2;

    off = hdrlen;
    if (fc & FC_PROTECTED) {
        if (iwl_rx_crypto_ok(status) != 0)
            return -3;
        /* El firmware quita el MIC pero deja la cabecera CCMP en la trama. */
        off += IEEE80211_CCMP_HDR_LEN;
    } else if (iwl->keys_installed) {
        /* Con claves instaladas, una trama de datos en claro no es del AP. */
        return -3;
    }
    off += pad;
    if (flen < off + LLC_SNAP_LEN)
        return -4;
    snap = frame + off;
    if (memcmp(snap, rfc1042_hdr, 6) != 0 && memcmp(snap, bridge_tunnel_hdr, 6) != 0)
        return -4;
    off += LLC_SNAP_LEN;
    payload = flen - off;
    if (payload < 0)
        return -4;
    if (outmax < ETH_HDR_LEN + payload)
        return -5;

    memcpy(out, da, 6);
    memcpy(out + 6, sa, 6);
    out[12] = snap[6];
    out[13] = snap[7];
    if (payload)
        memcpy(out + ETH_HDR_LEN, frame + off, (size_t)payload);
    return ETH_HDR_LEN + payload;
}

/* Reintento de una MPDU ya entregada (Linux rxmq.c `iwl_mvm_is_dup`, 802.11
 * 10.3.2.14): bit Retry y el mismo seq_ctrl que la última del mismo TID. Con
 * Block Ack el AP repite las que no vio confirmadas, y sin esto TCP recibiría
 * segmentos dobles. Las de grupo y las QoS Null no cuentan. 1 = descartar. */
int iwl_mvm_rx_is_dup(struct iwl_ax211_priv *iwl, const uint8_t *frame, int flen)
{
    uint16_t fc;
    uint16_t seq;
    unsigned tid = 8;

    if (!iwl || !frame || flen < IEEE80211_HDR_LEN)
        return 0;
    fc = fc_of(frame);
    if ((fc & FC_TYPE_MASK) != FC_TYPE_DATA || (fc & FC_SUBTYPE_NODATA))
        return 0;
    if (mac_is_group(frame + 4))
        return 0;
    if (fc & FC_SUBTYPE_QOS) {
        int qoff = iwl_80211_hdrlen(fc) - IEEE80211_QOS_LEN -
                   ((fc & FC_ORDER) ? IEEE80211_HT_CTL_LEN : 0);

        if (flen < qoff + IEEE80211_QOS_LEN)
            return 0;
        tid = frame[qoff] & 0x0fu;
        if (tid >= 8)
            return 1;
    }
    seq = (uint16_t)frame[22] | ((uint16_t)frame[23] << 8);
    if ((fc & 0x0800u) && (iwl->rx_seq_valid & (1u << tid)) &&
        iwl->rx_last_seq[tid] == seq)
        return 1;
    iwl->rx_last_seq[tid] = seq;
    iwl->rx_seq_valid |= (uint16_t)(1u << tid);
    return 0;
}

/* --- Block Ack: buffer de reordenación ----------------------------------
 *
 * Linux mvm/rxmq.c `iwl_mvm_reorder` y `iwl_mvm_release_frames`, con una sola
 * cola de RX. El firmware ya hizo el scoreboard (y contestó al AP); aquí sólo
 * se devuelven al orden de SN las MPDU que llegaron cambiadas por una
 * retransmisión. NSSN (del descriptor, de FRAME_RELEASE o de un BAR) dice hasta
 * dónde ya no va a llegar nada más: lo guardado por debajo sale.
 */

#define SN_MASK 0x0fffu

static int sn_less(uint16_t a, uint16_t b)
{
    return ((uint16_t)(a - b) & SN_MASK) > 2048u;
}

/* a < b y a no más de `size` por detrás (Linux `iwl_mvm_is_sn_less`). */
static int sn_less_win(uint16_t a, uint16_t b, uint16_t size)
{
    return sn_less(a, b) && !sn_less(a, (uint16_t)((b - size) & SN_MASK));
}

static uint16_t sn_add(uint16_t a, unsigned n)
{
    return (uint16_t)((a + n) & SN_MASK);
}

void iwl_mvm_reorder_init(struct iwl_ba_rx *b, uint8_t tid, uint16_t ssn, uint16_t win)
{
    b->tid = tid;
    b->ssn = (uint16_t)(ssn & SN_MASK);
    b->head_sn = b->ssn;
    b->win = win;
    b->valid = 0;
    b->num_stored = 0;
    memset(b->len, 0, sizeof(b->len));
}

struct iwl_ba_rx *iwl_mvm_ba_by_baid(struct iwl_ax211_priv *iwl, uint8_t baid)
{
    unsigned i;

    for (i = 0; i < IWL_BA_RX_MAX; i++) {
        struct iwl_ba_rx *b = &iwl->ba_rx[i];

        if (b->used && b->active && b->baid == baid)
            return b;
    }
    return 0;
}

/* Entrega lo guardado con SN < nssn y deja la cabeza en nssn. Como mucho una
 * ventana: todo lo guardado vive en [head, head + win). */
void iwl_mvm_reorder_release(struct iwl_ax211_priv *iwl, struct iwl_ba_rx *b,
                             uint16_t nssn, iwl_rx_deliver_fn deliver)
{
    uint16_t ssn = b->head_sn;
    unsigned k;

    nssn = (uint16_t)(nssn & SN_MASK);
    /* NSSN detrás de la cabeza: ya se soltó por tiempo. */
    if (!b->win || !sn_less(ssn, nssn))
        return;
    for (k = 0; k < b->win && ssn != nssn; k++) {
        unsigned i = ssn % b->win;

        if (b->len[i]) {
            deliver(iwl, b->frame[i], b->len[i]);
            b->len[i] = 0;
            b->num_stored--;
        }
        ssn = sn_add(ssn, 1);
    }
    b->head_sn = nssn;
}

/* Fin de sesión: sale todo lo guardado, en orden. */
void iwl_mvm_reorder_flush(struct iwl_ax211_priv *iwl, struct iwl_ba_rx *b,
                           iwl_rx_deliver_fn deliver)
{
    if (b->num_stored)
        iwl_mvm_reorder_release(iwl, b, sn_add(b->head_sn, b->win), deliver);
    b->num_stored = 0;
}

int iwl_mvm_reorder_rx(struct iwl_ax211_priv *iwl, struct iwl_ba_rx *b, uint16_t sn,
                       uint16_t nssn, int old_sn, const uint8_t *eth, int len,
                       uint64_t now_ns, iwl_rx_deliver_fn deliver)
{
    uint16_t win = b->win;
    unsigned i;

    sn = (uint16_t)(sn & SN_MASK);
    nssn = (uint16_t)(nssn & SN_MASK);
    if (!b->valid) {
        if (old_sn)
            return IWL_REORDER_PASS;
        b->valid = 1;
    }
    /* NSSN o SN más allá de la ventana: lo que quede detrás ya no espera. */
    if (!sn_less_win(nssn, sn_add(b->head_sn, win), win) ||
        !sn_less(sn, sn_add(b->head_sn, win)))
        iwl_mvm_reorder_release(iwl, b, sn_less(sn, nssn) ? sn : nssn, deliver);
    if (sn_less(sn, b->head_sn))
        return IWL_REORDER_DROP;
    if (!b->num_stored && sn_less(sn, nssn)) {
        if (sn_less_win(b->head_sn, nssn, win))
            b->head_sn = nssn;
        return IWL_REORDER_PASS;
    }
    if (!b->num_stored && sn == b->head_sn) {
        b->head_sn = sn_add(b->head_sn, 1);
        return IWL_REORDER_PASS;
    }
    i = sn % win;
    if (b->len[i] || len <= 0 || len > (int)IWL_MAX_ETH_FRAME)
        return IWL_REORDER_DROP;
    memcpy(b->frame[i], eth, (size_t)len);
    b->len[i] = (uint16_t)len;
    b->stored_ns[i] = now_ns;
    b->num_stored++;
    iwl_mvm_reorder_release(iwl, b, nssn, deliver);
    return IWL_REORDER_HELD;
}

/* Un hueco que no se rellena (el AP dio la MPDU por perdida y el firmware no
 * avisó): lo guardado más de IWL_REORDER_TIMEOUT_NS sale saltándoselo, hasta
 * la primera trama guardada que aún no ha caducado. */
void iwl_mvm_reorder_timeout(struct iwl_ax211_priv *iwl, uint64_t now_ns,
                             iwl_rx_deliver_fn deliver)
{
    unsigned s;

    for (s = 0; s < IWL_BA_RX_MAX; s++) {
        struct iwl_ba_rx *b = &iwl->ba_rx[s];
        uint16_t ssn;
        uint16_t hasta;
        unsigned k;
        int vencida = 0;

        if (!b->used || !b->active || !b->num_stored || !b->win)
            continue;
        ssn = b->head_sn;
        hasta = ssn;
        for (k = 0; k < b->win; k++) {
            unsigned i = ssn % b->win;

            if (b->len[i]) {
                if (now_ns - b->stored_ns[i] < IWL_REORDER_TIMEOUT_NS)
                    break;
                vencida = 1;
                hasta = sn_add(ssn, 1);
            }
            ssn = sn_add(ssn, 1);
        }
        if (vencida) {
            iwl->ba_timeout_rel++;
            iwl_mvm_reorder_release(iwl, b, hasta, deliver);
        }
    }
}

/* Respuesta (asíncrona) al alta de BAID: ADD_STA con `IWL_ADD_STA_BAID_VALID`
 * o, en firmware con MLO, RX_BAID_ALLOCATION_CONFIG_CMD con el BAID. Se
 * apunta y la recoge `iwl_mvm_ba_poll`. */
void iwl_mvm_ba_cmd_resp(struct iwl_ax211_priv *iwl, uint8_t group, uint8_t cmd,
                         const uint8_t *data, int len)
{
    uint32_t v;
    int16_t baid = -1;

    if (!((group == LEGACY_GROUP && cmd == ADD_STA) ||
          (group == DATA_PATH_GROUP && cmd == RX_BAID_ALLOCATION_CONFIG_CMD)))
        return;
    if (iwl->ba_cmd_skip) {
        iwl->ba_cmd_skip--;
        return;
    }
    if (iwl->ba_cmd_state != IWL_BA_CMD_WAIT)
        return;
    if (data && len >= 4) {
        v = (uint32_t)data[0] | ((uint32_t)data[1] << 8) |
            ((uint32_t)data[2] << 16) | ((uint32_t)data[3] << 24);
        if (group == LEGACY_GROUP) {
            if ((v & IWL_ADD_STA_STATUS_MASK) == ADD_STA_SUCCESS &&
                (v & IWL_ADD_STA_BAID_VALID_MASK))
                baid = (int16_t)((v & IWL_ADD_STA_BAID_MASK) >> IWL_ADD_STA_BAID_SHIFT);
        } else if (v < IWL_MAX_BAID) {
            baid = (int16_t)v;
        }
    }
    iwl->ba_cmd_baid = baid;
    iwl->ba_cmd_state = IWL_BA_CMD_DONE;
}

/* --- Pérdida de enlace ------------------------------------------------- */

static const char *link_lost_name(uint8_t cause)
{
    switch (cause) {
    case IWL_LINK_LOST_DEAUTH:
        return "DEAUTH del AP";
    case IWL_LINK_LOST_DISASSOC:
        return "DISASSOC del AP";
    case IWL_LINK_LOST_BEACONS:
        return "beacons perdidos";
    case IWL_LINK_LOST_FW_ERROR:
        return "firmware caído";
    case IWL_LINK_LOST_TXQ_STUCK:
        return "cola TX atascada";
    case IWL_LINK_LOST_RX_STUCK:
        return "RX parado";
    default:
        return "?";
    }
}

/* Linux `iwl_mvm_connection_loss` / mac80211 `ieee80211_rx_mgmt_deauth`.
 * El firmware conserva MAC, STA y colas del BSS perdido y soso no tiene el
 * camino de desmontaje de mac80211: la próxima conexión rearranca el firmware
 * igual que tras un timeout de comando (`iwl_ax211_ensure_ready`). */
void iwl_mvm_link_down(struct iwl_ax211_priv *iwl, uint8_t cause, uint16_t reason)
{
    if (!iwl || !iwl->associated)
        return;
    iwl->associated = 0;
    iwl->authorized = 0;
    iwl->keys_installed = 0;
    iwl->link_lost++;
    iwl->link_lost_cause = cause;
    iwl->link_lost_reason = reason;
    iwl->cmd_needs_recover = 1;
    iwl->rx_last_progress_ms = 0;
    iwl->rx_had_traffic = 0;
    iwl->rx_health_read_snap = 0;
    lx_printk("iwl_mvm: enlace perdido (%s, motivo 802.11 %u)\n",
              link_lost_name(cause), (unsigned)reason);
}

void iwl_mvm_rx_missed_beacons(struct iwl_ax211_priv *iwl, const uint8_t *data, int len)
{
    uint32_t consec;

    if (!iwl || !data || len < IWL_MISSED_BCN_CONSEC_OFF + 4)
        return;
    consec = (uint32_t)data[IWL_MISSED_BCN_CONSEC_OFF] |
             ((uint32_t)data[IWL_MISSED_BCN_CONSEC_OFF + 1] << 8) |
             ((uint32_t)data[IWL_MISSED_BCN_CONSEC_OFF + 2] << 16) |
             ((uint32_t)data[IWL_MISSED_BCN_CONSEC_OFF + 3] << 24);
    if (consec > IWL_MVM_MISSED_BEACONS_THRESHOLD_LONG)
        iwl_mvm_link_down(iwl, IWL_LINK_LOST_BEACONS, 0);
}

/* Trama Ethernet → MPDU 802.11 de datos ToDS.
 *
 * addr1 = BSSID, addr2 = esta estación, addr3 = **destino Ethernet real**.
 * Fijar addr3 al BSSID perdía el destino y el AP no podía reenviar.
 * El cuerpo va encapsulado en LLC/SNAP: copiar la trama Ethernet entera detrás
 * de la cabecera 802.11 mete los 14 bytes de 802.3 dentro de la carga.
 *
 * Devuelve los bytes escritos o un valor negativo.
 */
int iwl_mvm_eth_to_80211(const struct iwl_ax211_priv *iwl, const uint8_t *eth, int len,
                         uint8_t *out, int outmax)
{
    int payload;
    int total;

    if (!iwl || !eth || !out || len < ETH_HDR_LEN)
        return -1;
    int hdr = iwl->qos ? IEEE80211_HDR_LEN + IEEE80211_QOS_LEN : IEEE80211_HDR_LEN;

    payload = len - ETH_HDR_LEN;
    total = hdr + LLC_SNAP_LEN + payload;
    if (total > outmax)
        return -5;

    memset(out, 0, (size_t)hdr);
    /* Con WMM, QoS Data TID 0 (Best Effort, ack normal): una estación QoS
     * manda QoS Data a un AP QoS, y sin ellas no hay A-MPDU ni HT. */
    out[0] = iwl->qos ? 0x88 : 0x08;
    out[1] = 0x01;           /* ToDS: de la estación al AP */
    memcpy(out + 4, iwl->bssid, 6);
    memcpy(out + 10, iwl->mac, 6);
    memcpy(out + 16, eth, 6);
    /* Control de secuencia a cero: lo pone `iwl_mvm_tx_8023`. */
    memcpy(out + hdr, rfc1042_hdr, 6);
    out[hdr + 6] = eth[12];
    out[hdr + 7] = eth[13];
    if (payload)
        memcpy(out + hdr + LLC_SNAP_LEN, eth + ETH_HDR_LEN, (size_t)payload);
    return total;
}

