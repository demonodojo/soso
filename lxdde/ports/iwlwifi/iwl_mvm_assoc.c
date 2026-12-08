/* MLME 802.11 AUTH+ASSOC, MAC_CONTEXT y claves CCMP. */
#include "iwl_internal.h"
#include "iwl_ax211.h"
#include "lx_emul.h"
#include "iwl_poll.h"

extern void *memcpy(void *dst, const void *src, unsigned long n);
extern void *memset(void *dst, int c, unsigned long n);
extern int memcmp(const void *a, const void *b, unsigned long n);
extern char *strncpy(char *dst, const char *src, unsigned long n);

#define IWL_MLME_WAIT_ITERS           50
#define IWL_MLME_BEACON_WAIT_ITERS   100
#define IWL_MLME_LISTEN_INT           10u
#define IWL_MLME_BI_DEFAULT          100u

static int bssid_is_zero(const uint8_t *bssid)
{
    return !bssid[0] && !bssid[1] && !bssid[2] &&
           !bssid[3] && !bssid[4] && !bssid[5];
}

static uint16_t mgmt_stype(const uint8_t *frame)
{
    uint16_t fc = (uint16_t)frame[0] | ((uint16_t)frame[1] << 8);

    return fc & IEEE80211_FC_STYPE_MASK;
}

static unsigned ssid_len_of(const char *ssid)
{
    unsigned n = 0;

    if (!ssid)
        return 0;
    while (ssid[n] && n < IWL_AX211_SSID_MAX)
        n++;
    return n;
}

static const struct iwl_ax211_bss *bss_by_bssid(struct iwl_ax211_priv *iwl,
                                                const uint8_t *bssid)
{
    int i;

    for (i = 0; i < iwl->scan_count; i++) {
        if (!memcmp(iwl->scan[i].bssid, bssid, 6))
            return &iwl->scan[i];
    }
    return 0;
}

static void parse_tim_ie(struct iwl_ax211_priv *iwl, const uint8_t *frame, int len)
{
    int pos = 24 + 12;

    if (len < 24 + 12)
        return;
    iwl->beacon_int = (uint16_t)frame[32] | ((uint16_t)frame[33] << 8);
    if (!iwl->beacon_int)
        iwl->beacon_int = IWL_MLME_BI_DEFAULT;
    while (pos + 2 <= len) {
        uint8_t id = frame[pos];
        uint8_t elen = frame[pos + 1];

        if (pos + 2 + (int)elen > len)
            break;
        if (id == WLAN_EID_TIM && elen >= 2) {
            iwl->sync_dtim_count = frame[pos + 2];
            if (frame[pos + 3])
                iwl->dtim_period = frame[pos + 3];
            iwl->sync_beacon_seen = 1;
            /* Linux mac-ctxt: TIM/TBTT se loguea una vez (IWL_DEBUG_INFO), no
             * por cada beacon; TSF/GP2 cambian siempre y no son criterio. */
            if (!iwl->tim_logged ||
                iwl->tim_log_dtim_count != iwl->sync_dtim_count ||
                iwl->tim_log_dtim_period != iwl->dtim_period ||
                iwl->tim_log_beacon_int != iwl->beacon_int) {
                lx_printk("iwl_mvm: beacon TIM dtim_count=%u dtim_period=%u bi=%u tsf=%llu gp2=%u\n",
                          (unsigned)iwl->sync_dtim_count,
                          (unsigned)iwl->dtim_period,
                          (unsigned)iwl->beacon_int,
                          (unsigned long long)iwl->sync_tsf,
                          (unsigned)iwl->sync_device_ts);
                iwl->tim_logged = 1;
                iwl->tim_log_dtim_count = iwl->sync_dtim_count;
                iwl->tim_log_dtim_period = iwl->dtim_period;
                iwl->tim_log_beacon_int = iwl->beacon_int;
            }
            break;
        }
        pos += 2 + elen;
    }
}

/* Acciones de Block Ack del AP. Sólo se apuntan: contestar necesita un
 * comando al firmware y aquí se está dentro del drenaje de RX. */
static void iwl_mvm_rx_back_action(struct iwl_ax211_priv *iwl, const uint8_t *f, int len)
{
    if (!iwl->associated || len < 26 || f[24] != WLAN_CATEGORY_BACK)
        return;
    if (f[25] == WLAN_ACTION_ADDBA_REQ && len >= 33) {
        /* token(1) params(2) timeout(2) ssc(2) */
        iwl->ba_req_token = f[26];
        iwl->ba_req_params = (uint16_t)(f[27] | ((uint16_t)f[28] << 8));
        iwl->ba_req_timeout = (uint16_t)(f[29] | ((uint16_t)f[30] << 8));
        iwl->ba_req_ssn = (uint16_t)((f[31] | ((uint16_t)f[32] << 8)) >> 4);
        iwl->ba_req_pend = 1;
    } else if (f[25] == WLAN_ACTION_DELBA && len >= 28) {
        uint16_t params = (uint16_t)(f[26] | ((uint16_t)f[27] << 8));

        /* Bit 11 = iniciador: el AP cierra la sesión en la que él transmite,
         * o sea la nuestra de recepción. */
        if (params & (1u << 11)) {
            iwl->ba_del_tid = (uint8_t)(params >> 12);
            iwl->ba_del_pend = 1;
        }
    }
}

static int mlme_frame_for_us(struct iwl_ax211_priv *iwl, const uint8_t *frame,
                             int len, uint16_t stype)
{
    if (!iwl || !frame || len < 24 || bssid_is_zero(iwl->bssid))
        return 0;
    if (stype == IEEE80211_STYPE_BEACON)
        return memcmp(frame + 16, iwl->bssid, 6) == 0;
    /* AUTH/ASSOC: addr1=STA, addr2/addr3=AP (Linux mac80211). */
    if (memcmp(frame + 4, iwl->mac, 6) != 0)
        return 0;
    if (memcmp(frame + 10, iwl->bssid, 6) != 0 &&
        memcmp(frame + 16, iwl->bssid, 6) != 0)
        return 0;
    return 1;
}

void iwl_mvm_rx_mlme_frame(struct iwl_ax211_priv *iwl, const uint8_t *frame, int len)
{
    uint16_t stype;

    if (!iwl || !frame || len < 24)
        return;
    stype = mgmt_stype(frame);
    /* mac80211 `ieee80211_rx_mgmt_deauth`/`_disassoc`: addr2 = addr3 = BSSID;
     * addr1 es esta estación o difusión (el AP que se apaga avisa a todos). */
    if (stype == IEEE80211_STYPE_DEAUTH || stype == IEEE80211_STYPE_DISASSOC) {
        static const uint8_t bcast[6] = { 0xff, 0xff, 0xff, 0xff, 0xff, 0xff };
        uint16_t reason;

        if (len < 26 || !iwl->associated || bssid_is_zero(iwl->bssid))
            return;
        if (memcmp(frame + 4, iwl->mac, 6) != 0 && memcmp(frame + 4, bcast, 6) != 0)
            return;
        if (memcmp(frame + 10, iwl->bssid, 6) != 0 ||
            memcmp(frame + 16, iwl->bssid, 6) != 0)
            return;
        reason = (uint16_t)frame[24] | ((uint16_t)frame[25] << 8);
        iwl_mvm_link_down(iwl, stype == IEEE80211_STYPE_DEAUTH ? IWL_LINK_LOST_DEAUTH
                                                               : IWL_LINK_LOST_DISASSOC,
                          reason);
        return;
    }
    if (!mlme_frame_for_us(iwl, frame, len, stype))
        return;
    if (stype == IEEE80211_STYPE_ACTION) {
        iwl_mvm_rx_back_action(iwl, frame, len);
        return;
    }
    if (stype == IEEE80211_STYPE_BEACON) {
        parse_tim_ie(iwl, frame, len);
        return;
    }
    if (stype == IEEE80211_STYPE_AUTH) {
        uint16_t seq;
        uint16_t status;

        if (len < 30)
            return;
        seq = (uint16_t)frame[26] | ((uint16_t)frame[27] << 8);
        status = (uint16_t)frame[28] | ((uint16_t)frame[29] << 8);
        lx_printk("iwl_mvm: rx AUTH seq=%u status=%u\n",
                  (unsigned)seq, (unsigned)status);
        if (seq == 2u && status == 0) {
            iwl->mlme_auth_ok = 1;
            lx_printk("iwl_mvm: mlme_auth_ok\n");
        }
        return;
    }
    if (stype == IEEE80211_STYPE_ASSOC_RESP) {
        uint16_t status;
        uint16_t aid;

        if (len < 30)
            return;
        status = (uint16_t)frame[26] | ((uint16_t)frame[27] << 8);
        aid = (uint16_t)frame[28] | ((uint16_t)frame[29] << 8);
        lx_printk("iwl_mvm: rx ASSOC status=%u aid=%u\n",
                  (unsigned)status, (unsigned)(aid & 0x3fffu));
        if (status == 0) {
            iwl->assoc_id = aid & 0x3fffu;
            if (!iwl->assoc_id)
                iwl->assoc_id = 1;
            iwl->mlme_assoc_ok = 1;
        }
    }
}

static void iwl_mvm_set_fw_dtim_tbtt(struct iwl_ax211_priv *iwl,
                                     uint64_t *dtim_tsf, uint32_t *dtim_time,
                                     uint32_t *assoc_beacon_arrive_time)
{
    uint32_t dtim_offs;

    dtim_offs = (uint32_t)iwl->sync_dtim_count * (uint32_t)iwl->beacon_int;
    dtim_offs *= 1024u;
    *dtim_tsf = iwl->sync_tsf + dtim_offs;
    *dtim_time = iwl->sync_device_ts + dtim_offs;
    *assoc_beacon_arrive_time = iwl->sync_device_ts;
}

static int iwl_mvm_mac_context_assoc_legacy(struct iwl_ax211_priv *iwl,
                                            const uint8_t *bssid, uint8_t is_assoc)
{
    struct iwl_mac_ctx_cmd cmd;
    uint32_t id_color = FW_CMD_ID_AND_COLOR(iwl->scan_mac_id, 0);

    memset(&cmd, 0, sizeof(cmd));
    cmd.id_and_color = id_color;
    cmd.action = FW_CTXT_ACTION_MODIFY;
    cmd.mac_type = IWL_FW_MAC_TYPE_BSS_STA;
    memcpy(cmd.node_addr, iwl->mac, 6);
    memcpy(cmd.bssid_addr, bssid, 6);
    cmd.cck_rates = 0x0fu;
    cmd.ofdm_rates = 0xffu;
    iwl_mvm_mac_qos_defaults(cmd.ac);
    /* Linux mac-ctxt.c `iwl_mvm_mac_ctxt_cmd_common`: EDCA con QoS y TGN con HT. */
    if (iwl->qos)
        cmd.qos_flags |= iwl_cpu_to_le32(MAC_QOS_FLG_UPDATE_EDCA);
    if (iwl->ht)
        cmd.qos_flags |= iwl_cpu_to_le32(MAC_QOS_FLG_TGN);
    cmd.filter_flags = IWL_MAC_FILTER_ACCEPT_GRP;
    /* Linux mac-ctxt.c:680–690: is_assoc=1 solo con assoc y dtim_period. */
    if (is_assoc && iwl->dtim_period) {
        cmd.u.sta.is_assoc = 1u;
        iwl_mvm_set_fw_dtim_tbtt(iwl, &cmd.u.sta.dtim_tsf, &cmd.u.sta.dtim_time,
                                 &cmd.u.sta.assoc_beacon_arrive_time);
    } else {
        cmd.filter_flags |= IWL_MAC_FILTER_IN_BEACON;
        if (iwl->auth_ctl_filter)
            cmd.filter_flags |= IWL_MAC_FILTER_IN_CONTROL_AND_MGMT;
        cmd.u.sta.is_assoc = 0u;
    }
    /* Linux mac-ctxt.c:706–711: bi/dtim_interval/listen/aid siempre. */
    {
        uint32_t bi = iwl->beacon_int ? iwl->beacon_int : IWL_MLME_BI_DEFAULT;

        cmd.u.sta.bi = iwl_cpu_to_le32(bi);
        cmd.u.sta.dtim_interval = iwl_cpu_to_le32(bi * (uint32_t)iwl->dtim_period);
        cmd.u.sta.listen_interval = iwl_cpu_to_le32(IWL_MLME_LISTEN_INT);
        cmd.u.sta.assoc_id = iwl_cpu_to_le32(iwl->assoc_id ? iwl->assoc_id : 1u);
    }
    return iwl_trans_send_cmd_wait(iwl, LEGACY_GROUP, MAC_CONTEXT_CMD, &cmd,
                                   (uint16_t)sizeof(cmd), IWL_MVM_HCMD_TIMEOUT_MS);
}

static int iwl_mvm_mac_context_assoc(struct iwl_ax211_priv *iwl,
                                     const uint8_t *bssid, uint8_t is_assoc)
{
    (void)bssid;
    if (iwl_mvm_uses_mld_mac(iwl)) {
        if (iwl_mvm_mld_mac_config_modify(iwl, is_assoc) != 0)
            return -1;
        if (is_assoc)
            return iwl_mvm_mld_link_beacon_timing(iwl);
        return 0;
    }
    return iwl_mvm_mac_context_assoc_legacy(iwl, bssid, is_assoc);
}

static int iwl_mvm_add_sta_ap(struct iwl_ax211_priv *iwl, const uint8_t *bssid)
{
    struct iwl_mvm_add_sta_cmd sta;
    /* Linux mvm/sta.c:136–138: FAT|MIMO (y RTS_MIMO_PROT). CLASS_AUTH/ASSOC
     * significan «ya autenticada/asociada»; ningún .c de iwlwifi las pone en
     * el ADD. Sin IE HT almacenado, 20 MHz SISO (canal 2.4 típico). */
    uint32_t flags = STA_FLG_FAT_EN_20MHZ | STA_FLG_MIMO_EN_SISO;
    uint32_t flags_msk = STA_FLG_FAT_EN_MSK | STA_FLG_MIMO_EN_MSK;
    unsigned pay_len = iwl_mvm_add_sta_cmd_size(iwl);

    /* Linux `iwl_mvm_get_sta_flags`: MIMO2 si el AP recibe dos flujos. */
    if (iwl->ht && iwl->ht_mcs[1] && (iwl_mvm_valid_tx_ant(iwl) & 3u) == 3u)
        flags = STA_FLG_FAT_EN_20MHZ | STA_FLG_MIMO_EN_MIMO2;
    memset(&sta, 0, sizeof(sta));
    sta.add_modify = 0;
    sta.sta_id = IWL_MVM_AP_STA_ID;
    sta.mac_id_n_color = iwl_cpu_to_le32(FW_CMD_ID_AND_COLOR(iwl->scan_mac_id, 0));
    memcpy(sta.addr, bssid, 6);
    sta.tid_disable_tx = iwl_cpu_to_le16(0xffff);
    sta.station_type = IWL_STA_LINK;
    sta.station_flags = iwl_cpu_to_le32(flags);
    sta.station_flags_msk = iwl_cpu_to_le32(flags_msk);
    if (iwl_trans_send_cmd_wait(iwl, LEGACY_GROUP, ADD_STA, &sta,
                                (uint16_t)pay_len, IWL_MVM_HCMD_TIMEOUT_MS) != 0)
        return -1;
    if (iwl->cmd_resp_len < (uint16_t)sizeof(uint32_t)) {
        lx_printk("iwl_mvm: ADD_STA resp corta (%u B)\n",
                  (unsigned)iwl->cmd_resp_len);
        return -1;
    }
    {
        uint32_t status;

        memcpy(&status, iwl->cmd_resp, sizeof(status));

        lx_printk("iwl_mvm: ADD_STA status=0x%08x\n", status);
        if ((status & IWL_ADD_STA_STATUS_MASK) != ADD_STA_SUCCESS) {
            lx_printk("iwl_mvm: ADD_STA rechazado (status=0x%08x)\n", status);
            return -1;
        }
    }
    return 0;
}

static int iwl_mvm_tx_mgmt(struct iwl_ax211_priv *iwl, const uint8_t *frame, int flen)
{
    uint8_t buf[256];
    /* Sin rate scale (rs.c): Linux usa CMD_RATE cuando no hay STA/LQ. */
    uint32_t flags = IWL_TX_FLAGS_ENCRYPT_DIS | IWL_TX_FLAGS_HIGH_PRI |
                       IWL_TX_FLAGS_CMD_RATE;
    uint32_t rate = iwl_mvm_tx_rate_n_flags(iwl);
    unsigned hdr_off;
    uint16_t pay;
    /* Linux tx.c: mh_len/2 << TX_CMD_OFFLD_MH_SIZE; AUTH/ASSOC sin QoS = 24 B. */
    uint16_t offload_assist = (uint16_t)((24u / 2u) << TX_CMD_OFFLD_MH_SIZE);

    if (flen <= 0 || flen > 200)
        return -1;
    memset(buf, 0, sizeof(buf));
    if (iwl->gen3) {
        struct iwl_tx_cmd_gen3 *cmd = (struct iwl_tx_cmd_gen3 *)buf;

        hdr_off = (unsigned)sizeof(struct iwl_tx_cmd_gen3);
        cmd->len = iwl_cpu_to_le16((uint16_t)flen);
        cmd->flags = iwl_cpu_to_le16((uint16_t)flags);
        cmd->offload_assist = iwl_cpu_to_le32((uint32_t)offload_assist);
        cmd->rate_n_flags = iwl_cpu_to_le32(rate);
    } else {
        struct iwl_tx_cmd_gen2 *cmd = (struct iwl_tx_cmd_gen2 *)buf;

        hdr_off = (unsigned)sizeof(struct iwl_tx_cmd_gen2);
        cmd->len = iwl_cpu_to_le16((uint16_t)flen);
        cmd->offload_assist = offload_assist;
        cmd->flags = iwl_cpu_to_le32(flags);
        cmd->rate_n_flags = iwl_cpu_to_le32(rate);
    }
    if (hdr_off + (unsigned)flen > sizeof(buf))
        return -1;
    memcpy(buf + hdr_off, frame, (unsigned)flen);
    pay = (uint16_t)(hdr_off + (unsigned)flen);
    if (!iwl->mgmt_txq_ready)
        return -1;
    return iwl_trans_tx(iwl, iwl->mgmt_txq_id, buf, pay);
}

static void fill_mgmt_hdr(uint8_t *f, uint16_t fc, const uint8_t *sta,
                          const uint8_t *bssid)
{
    f[0] = (uint8_t)(fc & 0xff);
    f[1] = (uint8_t)(fc >> 8);
    f[2] = 0;
    f[3] = 0;
    memcpy(f + 4, bssid, 6);
    memcpy(f + 10, sta, 6);
    memcpy(f + 16, bssid, 6);
    f[22] = 0;
    f[23] = 0;
}

static int build_auth_req(uint8_t *f, const uint8_t *sta, const uint8_t *bssid)
{
    fill_mgmt_hdr(f, IEEE80211_STYPE_AUTH, sta, bssid);
    f[24] = 0;
    f[25] = 0;
    f[26] = 1;
    f[27] = 0;
    f[28] = 0;
    f[29] = 0;
    return 30;
}

static int append_ie(uint8_t *f, int pos, uint8_t id, const uint8_t *body, unsigned len)
{
    f[pos++] = id;
    f[pos++] = (uint8_t)len;
    if (body && len)
        memcpy(f + pos, body, len);
    return pos + (int)len;
}

/* Cuerpo del RSN IE (sin id ni longitud): versión 1, grupo y par CCMP-128,
 * AKM PSK, capacidades a cero. */
static unsigned rsn_ie_body(uint8_t *rsn, unsigned max)
{
    unsigned n = 0;

    if (max < 20)
        return 0;
    rsn[n++] = 1;
    rsn[n++] = 0;
    rsn[n++] = 0x00;
    rsn[n++] = 0x0f;
    rsn[n++] = 0xac;
    rsn[n++] = WLAN_CIPHER_CCMP128;
    rsn[n++] = 1;
    rsn[n++] = 0;
    rsn[n++] = 0x00;
    rsn[n++] = 0x0f;
    rsn[n++] = 0xac;
    rsn[n++] = WLAN_CIPHER_CCMP128;
    rsn[n++] = 1;
    rsn[n++] = 0;
    rsn[n++] = 0x00;
    rsn[n++] = 0x0f;
    rsn[n++] = 0xac;
    rsn[n++] = WLAN_AKM_PSK;
    rsn[n++] = 0;
    rsn[n++] = 0;
    return n;
}

/* Cuerpo del HT Capabilities (26 B) que anuncia esta estación. Lo que Linux
 * pone para la familia 22000/AX200 (iwl-nvm-parse `iwl_init_ht_hw_capab`), en
 * 20 MHz: LDPC, SM PS desactivado, SGI 20, RX STBC de un flujo, A-MSDU 3839,
 * A-MPDU 64 KiB con densidad 4 µs y MCS 0–7 por cadena RX (0–15 con dos). */
void iwl_mvm_ht_cap_ie(struct iwl_ax211_priv *iwl, uint8_t *ht)
{
    uint16_t cap = IWL_HT_CAP_LDPC | IWL_HT_CAP_SMPS_OFF | IWL_HT_CAP_SGI_20 |
                   IWL_HT_CAP_RX_STBC1;
    uint8_t rx_ant = iwl_mvm_valid_rx_ant(iwl);

    memset(ht, 0, 26);
    ht[0] = (uint8_t)(cap & 0xffu);
    ht[1] = (uint8_t)(cap >> 8);
    ht[2] = (uint8_t)(3u | (5u << 2));          /* 64K, MPDU_DENSITY_4 */
    ht[3] = 0xff;                                /* rx_mask[0]: MCS 0–7 */
    ht[4] = ((rx_ant & 3u) == 3u) ? 0xff : 0x00; /* rx_mask[1]: MCS 8–15 */
    ht[15] = 0x01;                               /* tx_params: TX MCS = RX */
}

/* 802.11n sí o no para esta asociación. HT exige QoS: sin WMM en el beacon el
 * AP no nos trataría como estación HT aunque anunciáramos HT Capabilities. */
#ifndef IWL_HT_ENABLE
#define IWL_HT_ENABLE 1
#endif

void iwl_mvm_ht_select(struct iwl_ax211_priv *iwl, const struct iwl_ax211_bss *bss)
{
    iwl->qos = (bss && bss->wmm) ? 1u : 0u;
    iwl->ht = (IWL_HT_ENABLE && iwl->qos && bss->ht_mcs[0]) ? 1u : 0u;
    iwl->ht_mcs[0] = iwl->ht ? bss->ht_mcs[0] : 0u;
    iwl->ht_mcs[1] = iwl->ht ? bss->ht_mcs[1] : 0u;
    iwl->ht_cap = iwl->ht ? bss->ht_cap : 0u;
    iwl->tlc_ok = 0;
    iwl->tx_seq_tid0 = 0;
    iwl->ba_req_pend = 0;
    iwl->ba_del_pend = 0;
    iwl_mvm_ba_reset(iwl);
    iwl->rx_seq_valid = 0;
    if (iwl->ht)
        lx_printk("iwl_mvm: 802.11n: HT 20 MHz, el AP recibe MCS 0-%u%s; QoS (WMM)\n",
                  iwl->ht_mcs[1] ? 15u : 7u,
                  (iwl->ht_cap & IWL_HT_CAP_SGI_20) ? ", SGI" : "");
    else
        lx_printk("iwl_mvm: sin 802.11n (%s)\n",
                  !bss ? "BSS fuera del scan" :
                  !bss->wmm ? "el AP no anuncia WMM" :
                  !bss->ht_mcs[0] ? "el AP no anuncia HT" : "desactivado");
}

static int build_assoc_req(struct iwl_ax211_priv *iwl, uint8_t *f,
                           const char *ssid, const uint8_t *bssid)
{
    const struct iwl_ax211_bss *bss = bss_by_bssid(iwl, bssid);
    uint8_t rates[8] = { 0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24 };
    /* Supported Rates sólo admite 8: en 2,4 GHz 24–54 Mbit/s van en Extended
     * Supported Rates. Sin ellas el AP no pasaba de 18 Mbit/s con nosotros. */
    uint8_t ext_rates[4] = { 0x30, 0x48, 0x60, 0x6c };
    uint8_t ofdm[8] = { 0x0c, 0x12, 0x18, 0x24, 0x30, 0x48, 0x60, 0x6c };
    uint8_t rsn[20];
    unsigned slen = ssid_len_of(ssid);
    uint16_t cap = WLAN_CAPABILITY_ESS;
    int pos;
    int want_rsn = bss && !bss->open;

    if (want_rsn)
        cap |= WLAN_CAPABILITY_PRIVACY;
    fill_mgmt_hdr(f, IEEE80211_STYPE_ASSOC_REQ, iwl->mac, bssid);
    f[24] = (uint8_t)(cap & 0xff);
    f[25] = (uint8_t)(cap >> 8);
    f[26] = IWL_MLME_LISTEN_INT;
    f[27] = 0;
    pos = 28;
    pos = append_ie(f, pos, WLAN_EID_SSID, (const uint8_t *)ssid, slen);
    if (iwl->channel >= 36)
        pos = append_ie(f, pos, WLAN_EID_SUPP_RATES, ofdm, 8);
    else {
        pos = append_ie(f, pos, WLAN_EID_SUPP_RATES, rates, 8);
        pos = append_ie(f, pos, WLAN_EID_EXT_SUPP_RATES, ext_rates, 4);
    }
    if (want_rsn) {
        unsigned n = rsn_ie_body(rsn, sizeof(rsn));

        pos = append_ie(f, pos, WLAN_EID_RSN, rsn, n);
    }
    if (iwl->ht) {
        uint8_t ht[26];

        iwl_mvm_ht_cap_ie(iwl, ht);
        pos = append_ie(f, pos, WLAN_EID_HT_CAPABILITY, ht, sizeof(ht));
    }
    if (iwl->qos) {
        /* WMM Information Element: OUI 00-50-F2, tipo 2, subtipo 0, versión 1,
         * QoS Info 0 (sin U-APSD). */
        static const uint8_t wmm[7] = { 0x00, 0x50, 0xf2, 0x02, 0x00, 0x01, 0x00 };

        pos = append_ie(f, pos, WLAN_EID_VENDOR_SPECIFIC, wmm, sizeof(wmm));
    }
    return pos;
}

/* El RSN IE completo (con el 0x30 y la longitud) que esta estación anuncia.
 * El supplicant lo repite en M2: si los bytes no coinciden con los de la
 * Association Request, el AP corta el handshake. */
int iwl_mvm_rsn_ie(const struct iwl_ax211_priv *iwl, uint8_t *out, int max)
{
    uint8_t body[20];
    unsigned n;

    (void)iwl;
    if (!out)
        return -1;
    n = rsn_ie_body(body, sizeof(body));
    if (max < (int)n + 2)
        return -1;
    out[0] = WLAN_EID_RSN;
    out[1] = (uint8_t)n;
    memcpy(out + 2, body, n);
    return (int)n + 2;
}

static uint8_t assoc_phy_band(uint8_t channel)
{
    if (channel >= 36 && channel <= 196)
        return PHY_BAND_5;
    return PHY_BAND_24;
}

static int iwl_mvm_protect_assoc(struct iwl_ax211_priv *iwl)
{
    /* Linux mac80211.c:2471 — AX200/cc-a0-77 declara SESSION_PROT (54) y no
     * implementa TIME_EVENT 0x29. */
    if (iwl_fw_has_capa(iwl, IWL_UCODE_TLV_CAPA_SESSION_PROT_CMD)) {
        struct iwl_mvm_session_prot_cmd sp;

        memset(&sp, 0, sizeof(sp));
        sp.id_and_color =
            iwl_cpu_to_le32(FW_CMD_ID_AND_COLOR(iwl->scan_mac_id, 0));
        sp.action = iwl_cpu_to_le32(FW_CTXT_ACTION_ADD);
        sp.conf_id = iwl_cpu_to_le32(SESSION_PROTECT_CONF_ASSOC);
        sp.duration_tu =
            iwl_cpu_to_le32(MSEC_TO_TU(IWL_MVM_SESSION_PROTECTION_ASSOC_MS));
        if (iwl_trans_send_cmd_wait(iwl, MAC_CONF_GROUP, SESSION_PROTECTION_CMD,
                                    &sp, (uint16_t)sizeof(sp),
                                    IWL_MVM_HCMD_TIMEOUT_MS) != 0) {
            lx_printk("iwl_mvm: SESSION_PROTECTION assoc falló\n");
            return -1;
        }
        lx_printk("iwl_mvm: SESSION_PROTECTION CONF_ASSOC ok (%u TU)\n",
                  (unsigned)MSEC_TO_TU(IWL_MVM_SESSION_PROTECTION_ASSOC_MS));
        return 0;
    }

    {
        struct iwl_time_event_cmd te;
        uint16_t policy;

        memset(&te, 0, sizeof(te));
        te.id_and_color =
            iwl_cpu_to_le32(FW_CMD_ID_AND_COLOR(iwl->scan_mac_id, 0));
        te.action = iwl_cpu_to_le32(FW_CTXT_ACTION_ADD);
        te.id = iwl_cpu_to_le32(TE_BSS_STA_AGGRESSIVE_ASSOC);
        te.max_delay = iwl_cpu_to_le32(IWL_MVM_TE_ASSOC_MAX_DELAY_MS);
        te.interval = iwl_cpu_to_le32(1);
        te.duration = iwl_cpu_to_le32(IWL_MVM_TE_SESSION_PROTECTION_MAX_TIME_MS);
        te.repeat = 1;
        te.max_frags = TE_V2_FRAG_NONE;
        policy = (uint16_t)(TE_V2_NOTIF_HOST_EVENT_START |
                            TE_V2_NOTIF_HOST_EVENT_END |
                            TE_V2_START_IMMEDIATELY);
        te.policy = iwl_cpu_to_le16(policy);
        if (iwl_trans_send_cmd_wait(iwl, LEGACY_GROUP, TIME_EVENT_CMD, &te,
                                    (uint16_t)sizeof(te),
                                    IWL_MVM_HCMD_TIMEOUT_MS) != 0) {
            lx_printk("iwl_mvm: TIME_EVENT assoc falló\n");
            return -1;
        }
        lx_printk("iwl_mvm: TIME_EVENT TE_BSS_STA_AGGRESSIVE_ASSOC ok\n");
    }
    return 0;
}

static int wait_mlme_flag(struct iwl_ax211_priv *iwl, uint8_t *flag)
{
    int i;

    for (i = 0; i < IWL_MLME_WAIT_ITERS; i++) {
        unsigned p;

        if (*flag)
            return 0;
        for (p = 0; p < 4; p++)
            iwl_trans_poll(iwl);
        if (*flag)
            return 0;
        iwl_mdelay_locked(20);
    }
    return -1;
}

static int iwl_mvm_wait_assoc_beacon(struct iwl_ax211_priv *iwl)
{
    int i;

    for (i = 0; i < IWL_MLME_BEACON_WAIT_ITERS; i++) {
        unsigned p;

        if (iwl->dtim_period && iwl->sync_beacon_seen &&
            (iwl->sync_tsf || iwl->sync_device_ts))
            return 0;
        for (p = 0; p < 4; p++)
            iwl_trans_poll(iwl);
        if (iwl->dtim_period && iwl->sync_beacon_seen &&
            (iwl->sync_tsf || iwl->sync_device_ts))
            return 0;
        iwl_mdelay_locked(20);
    }
    lx_printk("iwl_mvm: beacon/DTIM timeout (dtim=%u sync=%u tsf=%llu gp2=%u)\n",
              (unsigned)iwl->dtim_period, (unsigned)iwl->sync_beacon_seen,
              (unsigned long long)iwl->sync_tsf,
              (unsigned)iwl->sync_device_ts);
    return -1;
}

static int iwl_mvm_mlme_auth_assoc(struct iwl_ax211_priv *iwl, const char *ssid,
                                   const uint8_t *bssid)
{
    uint8_t frame[256];
    int flen;
    int attempt;

    iwl->mlme_auth_ok = 0;
    iwl->mlme_assoc_ok = 0;
    iwl->assoc_id = 0;
    iwl->last_mgmt_tx_status = 0;
    /* auth_ctl_filter queda como lo dejó assoc_prepare (IN_CONTROL_AND_MGMT). */

    for (attempt = 0; attempt < 2; attempt++) {
        if (attempt == 1) {
            if (iwl->last_mgmt_tx_status != 0 &&
                iwl->last_mgmt_tx_status != TX_STATUS_SUCCESS) {
                lx_printk("iwl_mvm: AUTH sin retry ctl-filter (tx status=0x%02x)\n",
                          (unsigned)iwl->last_mgmt_tx_status);
                break;
            }
            if (iwl->last_mgmt_tx_status == 0)
                lx_printk("iwl_mvm: AUTH retry con IN_CONTROL_AND_MGMT (sin TX resp)\n");
            else
                lx_printk("iwl_mvm: AUTH retry con IN_CONTROL_AND_MGMT\n");
            iwl->auth_ctl_filter = 1;
            if (iwl_mvm_mac_context_assoc(iwl, bssid, 0) != 0) {
                iwl->auth_ctl_filter = 0;
                lx_printk("iwl_mvm: MAC_CONTEXT ctl-filter falló\n");
                return -1;
            }
            iwl->auth_ctl_filter = 0;
        }
        iwl->last_mgmt_tx_status = 0;
        flen = build_auth_req(frame, iwl->mac, bssid);
        if (iwl_mvm_tx_mgmt(iwl, frame, flen) != 0) {
            lx_printk("iwl_mvm: AUTH TX falló\n");
            return -1;
        }
        (void)iwl_trans_wait_mgmt_tx_resp(iwl, 40);
        if (wait_mlme_flag(iwl, &iwl->mlme_auth_ok) == 0)
            goto auth_ok;
    }
    lx_printk("iwl_mvm: AUTH timeout\n");
    return -1;

auth_ok:

    iwl->last_mgmt_tx_status = 0;
    flen = build_assoc_req(iwl, frame, ssid, bssid);
    if (iwl_mvm_tx_mgmt(iwl, frame, flen) != 0) {
        lx_printk("iwl_mvm: ASSOC TX falló\n");
        return -1;
    }
    (void)iwl_trans_wait_mgmt_tx_resp(iwl, 40);
    if (wait_mlme_flag(iwl, &iwl->mlme_assoc_ok) != 0) {
        lx_printk("iwl_mvm: ASSOC timeout\n");
        return -1;
    }
    if (!iwl->assoc_id)
        iwl->assoc_id = 1;
    return 0;
}

int iwl_mvm_assoc_prepare(struct iwl_ax211_priv *iwl, const char *ssid,
                          const uint8_t *bssid)
{
    iwl->associated = 0;
    iwl->mlme_auth_ok = 0;
    iwl->mlme_assoc_ok = 0;
    iwl->dtim_period = 0;
    iwl->sync_tsf = 0;
    iwl->sync_device_ts = 0;
    iwl->sync_dtim_count = 0;
    iwl->sync_beacon_seen = 0;
    iwl->assoc_pending_beacon = 0;
    iwl->tim_logged = 0;
    iwl->tim_log_dtim_count = 0;
    iwl->tim_log_dtim_period = 0;
    iwl->tim_log_beacon_int = 0;
    strncpy(iwl->ssid, ssid, IWL_AX211_SSID_MAX);
    iwl->ssid[IWL_AX211_SSID_MAX] = '\0';
    memcpy(iwl->bssid, bssid, 6);
    iwl->ap_sta_id = IWL_MVM_AP_STA_ID;
    iwl_mvm_ht_select(iwl, bss_by_bssid(iwl, bssid));

    {
        uint8_t new_band = assoc_phy_band(iwl->channel);
        int cdb_band_change = iwl_mvm_fw_has_binding_cmd(iwl) &&
            iwl->binding_added &&
            iwl_fw_has_capa(iwl, IWL_UCODE_TLV_CAPA_BINDING_CDB_SUPPORT) &&
            iwl->phy_band != new_band;

        if (cdb_band_change) {
            if (iwl_mvm_binding_send(iwl, FW_CTXT_ACTION_REMOVE) != 0) {
                lx_printk("iwl_mvm: BINDING assoc REMOVE falló\n");
                return -1;
            }
        }
        if (iwl_mvm_phy_ctxt_changed(iwl, iwl->channel) != 0) {
            lx_printk("iwl_mvm: PHY_CONTEXT assoc falló\n");
            return -1;
        }
        if (iwl_mvm_uses_mld_mac(iwl)) {
            if (iwl_mvm_mld_link_refresh_phy(iwl) != 0) {
                lx_printk("iwl_mvm: LINK_CONFIG assoc phy falló\n");
                return -1;
            }
        } else if (iwl_mvm_fw_has_binding_cmd(iwl) && !iwl->binding_added) {
            if (iwl_mvm_binding_send(iwl, FW_CTXT_ACTION_ADD) != 0) {
                lx_printk("iwl_mvm: BINDING assoc ADD falló\n");
                return -1;
            }
        }
    }
    /* IN_CONTROL_AND_MGMT desde el primer MAC_CONTEXT de assoc (Auth Response). */
    iwl->auth_ctl_filter = 1;
    if (iwl_mvm_mac_context_assoc(iwl, bssid, 0) != 0) {
        iwl->auth_ctl_filter = 0;
        lx_printk("iwl_mvm: MAC_CONTEXT falló\n");
        return -1;
    }
    if (iwl_mvm_add_sta_ap(iwl, bssid) != 0) {
        iwl->auth_ctl_filter = 0;
        lx_printk("iwl_mvm: ADD_STA falló\n");
        return -1;
    }
    (void)iwl_mvm_rate_init_ap_sta(iwl);
    if (iwl_trans_txq_alloc_mgmt(iwl, IWL_MVM_AP_STA_ID) < 0) {
        iwl->auth_ctl_filter = 0;
        lx_printk("iwl_mvm: TXQ mgmt falló\n");
        return -1;
    }
    iwl_trans_txq_drain_mgmt(iwl);
    if (iwl_mvm_protect_assoc(iwl) != 0) {
        iwl->auth_ctl_filter = 0;
        return -1;
    }
    if (iwl_mvm_mlme_auth_assoc(iwl, ssid, bssid) != 0) {
        iwl->auth_ctl_filter = 0;
        return -1;
    }
    iwl->auth_ctl_filter = 0;
    if (iwl_mvm_mac_context_assoc(iwl, bssid, 0) != 0) {
        lx_printk("iwl_mvm: MAC_CONTEXT post-ASSOC is_assoc=0 falló\n");
        return -1;
    }
    iwl->assoc_pending_beacon = 1;
    if (iwl_mvm_wait_assoc_beacon(iwl) != 0) {
        iwl->assoc_pending_beacon = 0;
        return -1;
    }
    iwl->assoc_pending_beacon = 0;
    if (iwl_mvm_mac_context_assoc(iwl, bssid, 1) != 0) {
        lx_printk("iwl_mvm: MAC_CONTEXT is_assoc=1 falló\n");
        return -1;
    }
    iwl->associated = 1;
    lx_printk("iwl_mvm: asociado a '%s' aid=%u dtim=%u bi=%u\n",
              ssid, (unsigned)iwl->assoc_id, (unsigned)iwl->dtim_period,
              (unsigned)iwl->beacon_int);
    return 0;
}

/* ADD_STA_KEY. `mcast` separa la clave de grupo de la de pares: sin ese bit el
 * firmware trata la GTK como una segunda PTK y el tráfico de difusión —ARP y
 * las respuestas DHCP de algunos AP— se queda sin descifrar.
 *
 * `key_idx` es el Key ID de 802.11 (0 en la PTK, 1 o 2 en la GTK, tal y como
 * viene en el KDE). `key_offset` es la ranura del firmware, que debe ser
 * distinta para cada clave. `rsc` es el contador de recepción desde el que el
 * receptor valida el PN; sin él una GTK renovada rechaza las primeras tramas.
 * Referencia: Linux mvm/sta.c `iwl_mvm_send_sta_key`. */
static int iwl_mvm_send_sta_key(struct iwl_ax211_priv *iwl, const uint8_t key[16],
                                int key_idx, int mcast, const uint8_t rsc[8])
{
    struct iwl_mvm_add_sta_key_cmd k;
    uint16_t key_flags;
    int rc;

    if (!iwl->associated || !key)
        return -1;
    if (key_idx < 0 || key_idx > 3)
        return -1;
    memset(&k, 0, sizeof(k));
    key_flags = (uint16_t)(((unsigned)key_idx << STA_KEY_FLG_KEYID_POS) &
                           STA_KEY_FLG_KEYID_MSK);
    key_flags |= STA_KEY_FLG_WEP_KEY_MAP;
    key_flags |= STA_KEY_FLG_CCM;
    if (mcast)
        key_flags |= STA_KEY_MULTICAST;
    /* sta_id 0 es el AP; el ternario `ap_sta_id ? …` lo trataba como ausente. */
    k.common.sta_id = iwl->ap_sta_id;
    /* Ranuras separadas: la de pares en la 0 y la de grupo en la 1. Compartir
     * offset dejaba la última instalación pisando a la anterior. */
    k.common.key_offset = mcast ? 1u : 0u;
    k.common.key_flags = iwl_cpu_to_le16(key_flags);
    memcpy(k.common.key, key, 16);
    if (rsc)
        memcpy(k.common.rx_secur_seq_cnt, rsc, 8);
    rc = iwl_trans_send_cmd_wait(iwl, LEGACY_GROUP, ADD_STA_KEY, &k,
                                 (uint16_t)sizeof(k), IWL_MVM_HCMD_TIMEOUT_MS);
    if (rc != 0) {
        lx_printk("iwl_mvm: ADD_STA_KEY %s idx=%d falló\n",
                  mcast ? "grupo" : "pares", key_idx);
        return rc;
    }
    lx_printk("iwl_mvm: clave %s instalada idx=%d offset=%u\n",
              mcast ? "grupo" : "pares", key_idx, (unsigned)k.common.key_offset);
    /* A partir de la primera clave el firmware cifra: `iwl_mvm_tx_8023` deja de
     * poner ENCRYPT_DIS y el camino RX exige tramas protegidas. */
    iwl->keys_installed = 1;
    return 0;
}

int iwl_mvm_install_key(struct iwl_ax211_priv *iwl, const uint8_t key[16], int key_idx)
{
    return iwl_mvm_send_sta_key(iwl, key, key_idx, 0, 0);
}

int iwl_mvm_install_gtk(struct iwl_ax211_priv *iwl, const uint8_t key[16], int key_idx,
                        const uint8_t rsc[8])
{
    return iwl_mvm_send_sta_key(iwl, key, key_idx, 1, rsc);
}

/* --- Block Ack de recepción ---------------------------------------------
 *
 * Linux sta.c `iwl_mvm_sta_rx_agg` + mac80211 agg-rx.c, en tres tiempos:
 *   1. el ADDBA Request se apunta en el RX (`iwl_mvm_rx_back_action`);
 *   2. `iwl_mvm_ba_poll` abre la sesión en el firmware con un comando
 *      ASÍNCRONO (ADD_STA MODIFY o RX_BAID_ALLOCATION_CONFIG_CMD): uno
 *      síncrono esperaría su respuesta en el anillo de RX, que puede estar
 *      parado por la cola llena (`iwl_trans_rx_rb`);
 *   3. la respuesta llega por el RX (`iwl_mvm_ba_cmd_resp`) y, con el BAID en
 *      la mano, sale el ADDBA Response. Sin BAID, o sin respuesta en
 *      IWL_BA_CMD_TIMEOUT_NS, se rechaza (status 37).
 * Mientras una alta espera no se manda ninguna baja: las respuestas llegan en
 * orden y `ba_cmd_skip` sólo descuenta las bajas mandadas antes del alta. */

#define IWL_BA_CMD_TIMEOUT_NS (1000ull * 1000000ull)

static int ba_fw_uses_baid_cmd(struct iwl_ax211_priv *iwl)
{
    return iwl_fw_has_capa(iwl, IWL_UCODE_TLV_CAPA_BAID_ML_SUPPORT);
}

struct iwl_rx_baid_cfg_cmd {
    uint32_t action;
    union {
        struct {
            uint32_t sta_id_mask;
            uint8_t tid;
            uint8_t reserved[3];
            uint16_t ssn;
            uint16_t win_size;
        } __attribute__((packed)) alloc;
        struct {
            uint32_t baid;
        } __attribute__((packed)) remove_v1;
        struct {
            uint32_t sta_id_mask;
            uint32_t tid;
        } __attribute__((packed)) remove;
    };
} __attribute__((packed));

static int iwl_mvm_ba_fw_op(struct iwl_ax211_priv *iwl, int start, uint8_t tid,
                            uint16_t ssn, uint16_t win, uint8_t baid)
{
    if (ba_fw_uses_baid_cmd(iwl)) {
        struct iwl_rx_baid_cfg_cmd cmd;

        memset(&cmd, 0, sizeof(cmd));
        if (start) {
            cmd.action = iwl_cpu_to_le32(IWL_RX_BAID_ACTION_ADD);
            cmd.alloc.sta_id_mask = iwl_cpu_to_le32(1u << iwl->ap_sta_id);
            cmd.alloc.tid = tid;
            cmd.alloc.ssn = iwl_cpu_to_le16(ssn);
            cmd.alloc.win_size = iwl_cpu_to_le16(win);
        } else {
            cmd.action = iwl_cpu_to_le32(IWL_RX_BAID_ACTION_REMOVE);
            if (iwl_fw_cmd_ver(iwl, DATA_PATH_GROUP, RX_BAID_ALLOCATION_CONFIG_CMD) <= 1) {
                cmd.remove_v1.baid = iwl_cpu_to_le32(baid);
            } else {
                cmd.remove.sta_id_mask = iwl_cpu_to_le32(1u << iwl->ap_sta_id);
                cmd.remove.tid = iwl_cpu_to_le32(tid);
            }
        }
        return iwl_trans_send_cmd_async(iwl, DATA_PATH_GROUP, RX_BAID_ALLOCATION_CONFIG_CMD,
                                        &cmd, (uint16_t)sizeof(cmd));
    }
    {
        struct iwl_mvm_add_sta_cmd cmd;

        memset(&cmd, 0, sizeof(cmd));
        cmd.add_modify = STA_MODE_MODIFY;
        cmd.sta_id = iwl->ap_sta_id;
        cmd.mac_id_n_color = iwl_cpu_to_le32(FW_CMD_ID_AND_COLOR(iwl->scan_mac_id, 0));
        if (start) {
            cmd.add_immediate_ba_tid = tid;
            cmd.add_immediate_ba_ssn = iwl_cpu_to_le16(ssn);
            cmd.rx_ba_window = iwl_cpu_to_le16(win);
            cmd.modify_mask = (uint8_t)STA_MODIFY_ADD_BA_TID;
        } else {
            cmd.remove_immediate_ba_tid = tid;
            cmd.modify_mask = (uint8_t)STA_MODIFY_REMOVE_BA_TID;
        }
        return iwl_trans_send_cmd_async(iwl, LEGACY_GROUP, ADD_STA, &cmd,
                                        (uint16_t)iwl_mvm_add_sta_cmd_size(iwl));
    }
}

/* Baja de una sesión: lo guardado sale en orden y el firmware la olvida. */
static void iwl_mvm_ba_close(struct iwl_ax211_priv *iwl, struct iwl_ba_rx *b)
{
    if (!b->used)
        return;
    if (b->active) {
        iwl_mvm_reorder_flush(iwl, b, iwl_trans_deliver_eth);
        if (iwl_mvm_ba_fw_op(iwl, 0, b->tid, 0, 0, b->baid) == 0)
            iwl->ba_cmd_skip++;
    }
    b->used = 0;
    b->active = 0;
}

void iwl_mvm_ba_reset(struct iwl_ax211_priv *iwl)
{
    unsigned i;

    for (i = 0; i < IWL_BA_RX_MAX; i++) {
        iwl->ba_rx[i].used = 0;
        iwl->ba_rx[i].active = 0;
        iwl->ba_rx[i].num_stored = 0;
    }
    iwl->ba_cmd_state = IWL_BA_CMD_NONE;
    iwl->ba_cmd_skip = 0;
}

static struct iwl_ba_rx *ba_by_tid(struct iwl_ax211_priv *iwl, uint8_t tid)
{
    unsigned i;

    for (i = 0; i < IWL_BA_RX_MAX; i++) {
        if (iwl->ba_rx[i].used && iwl->ba_rx[i].tid == tid)
            return &iwl->ba_rx[i];
    }
    return 0;
}

static void iwl_mvm_send_addba_resp(struct iwl_ax211_priv *iwl, uint8_t token,
                                    uint16_t status, uint16_t params, uint16_t timeout)
{
    uint8_t f[40];

    fill_mgmt_hdr(f, IEEE80211_STYPE_ACTION, iwl->mac, iwl->bssid);
    f[22] = (uint8_t)(iwl->tx_seq_ctrl & 0xffu);
    f[23] = (uint8_t)(iwl->tx_seq_ctrl >> 8);
    iwl->tx_seq_ctrl = (uint16_t)(iwl->tx_seq_ctrl + 0x10u);
    f[24] = WLAN_CATEGORY_BACK;
    f[25] = WLAN_ACTION_ADDBA_RESP;
    f[26] = token;
    f[27] = (uint8_t)(status & 0xffu);
    f[28] = (uint8_t)(status >> 8);
    f[29] = (uint8_t)(params & 0xffu);
    f[30] = (uint8_t)(params >> 8);
    f[31] = (uint8_t)(timeout & 0xffu);
    f[32] = (uint8_t)(timeout >> 8);
    if (iwl_mvm_tx_mgmt(iwl, f, 33) != 0)
        lx_printk("iwl_mvm: ADDBA Response no salió\n");
}

/* DELBA como receptor (initiator = 0): el AP deja de agregar ese TID. */
static void iwl_mvm_send_delba(struct iwl_ax211_priv *iwl, uint8_t tid)
{
    uint8_t f[40];
    uint16_t params = (uint16_t)((unsigned)tid << 12);

    fill_mgmt_hdr(f, IEEE80211_STYPE_ACTION, iwl->mac, iwl->bssid);
    f[22] = (uint8_t)(iwl->tx_seq_ctrl & 0xffu);
    f[23] = (uint8_t)(iwl->tx_seq_ctrl >> 8);
    iwl->tx_seq_ctrl = (uint16_t)(iwl->tx_seq_ctrl + 0x10u);
    f[24] = WLAN_CATEGORY_BACK;
    f[25] = WLAN_ACTION_DELBA;
    f[26] = (uint8_t)(params & 0xffu);
    f[27] = (uint8_t)(params >> 8);
    f[28] = 37; /* END_BA */
    f[29] = 0;
    if (iwl_mvm_tx_mgmt(iwl, f, 30) != 0)
        lx_printk("iwl_mvm: DELBA no salió\n");
}

/* Best effort (TID 0 y 3) es donde van las descargas: siempre tiene sitio. */
static int ba_tid_prioritario(uint8_t tid)
{
    return tid == 0 || tid == 3;
}

/* Ventana: la pedida (0 = la máxima), como mucho 64 y potencia de dos para que
 * `sn % win` no se pise al dar la vuelta el SN de 12 bits. */
static uint16_t ba_win_de(uint16_t pedida)
{
    uint16_t w = IWL_BA_WIN_HT;

    if (pedida == 0 || pedida > IWL_BA_WIN_HT)
        pedida = IWL_BA_WIN_HT;
    while (w > pedida)
        w >>= 1;
    return w;
}

static void iwl_mvm_ba_decline(struct iwl_ax211_priv *iwl, uint8_t token, uint8_t tid,
                               uint16_t params, uint16_t timeout, const char *why)
{
    iwl->ba_declined++;
    iwl_mvm_send_addba_resp(iwl, token, WLAN_STATUS_REQUEST_DECLINED, params, timeout);
    lx_printk("iwl_mvm: Block Ack RX TID %u rechazado (%s)\n", (unsigned)tid, why);
}

void iwl_mvm_ba_poll(struct iwl_ax211_priv *iwl)
{
    if (!iwl)
        return;
    if (!iwl->associated) {
        iwl->ba_req_pend = 0;
        iwl->ba_del_pend = 0;
        iwl_mvm_ba_reset(iwl);
        return;
    }

    /* 3. El firmware contestó al alta: ahora sí, ADDBA Response. */
    if (iwl->ba_cmd_state != IWL_BA_CMD_NONE) {
        struct iwl_ba_rx *b = &iwl->ba_rx[iwl->ba_cmd_slot];
        int vencido = iwl->ba_cmd_state == IWL_BA_CMD_WAIT &&
                      lx_ktime_get_ns() - iwl->ba_cmd_ns > IWL_BA_CMD_TIMEOUT_NS;

        if (iwl->ba_cmd_state == IWL_BA_CMD_DONE && iwl->ba_cmd_baid >= 0) {
            uint16_t params = (uint16_t)((1u << 1) | ((unsigned)b->tid << 2) |
                                         ((unsigned)b->win << 6));

            b->baid = (uint8_t)iwl->ba_cmd_baid;
            b->active = 1;
            iwl->ba_sessions++;
            iwl->ba_cmd_state = IWL_BA_CMD_NONE;
            iwl_mvm_send_addba_resp(iwl, iwl->ba_cmd_token, 0, params, iwl->ba_cmd_timeout);
            lx_printk("iwl_mvm: Block Ack RX TID %u activo (BAID %u, ventana %u, ssn %u)\n",
                      (unsigned)b->tid, (unsigned)b->baid, (unsigned)b->win,
                      (unsigned)b->ssn);
        } else if (iwl->ba_cmd_state == IWL_BA_CMD_DONE || vencido) {
            uint16_t params = (uint16_t)((1u << 1) | ((unsigned)b->tid << 2) |
                                         ((unsigned)b->win << 6));

            /* Sin respuesta el firmware pudo abrirla igualmente: con ADD_STA
             * se puede cerrar por TID; con el comando v1 haría falta el BAID,
             * que no llegó, y se deja (sin sesión aquí, sus MPDU pasan tal
             * cual). La respuesta tardía se descuenta como una baja. */
            if (vencido) {
                iwl->ba_cmd_skip++;
                if (!ba_fw_uses_baid_cmd(iwl) &&
                    iwl_mvm_ba_fw_op(iwl, 0, b->tid, 0, 0, 0) == 0)
                    iwl->ba_cmd_skip++;
            }
            b->used = 0;
            iwl->ba_cmd_state = IWL_BA_CMD_NONE;
            iwl_mvm_ba_decline(iwl, iwl->ba_cmd_token, b->tid, params, iwl->ba_cmd_timeout,
                               vencido ? "el firmware no contestó" : "el firmware no dio BAID");
        } else {
            return; /* esperando: ni bajas ni altas nuevas */
        }
    }

    if (iwl->ba_del_pend) {
        struct iwl_ba_rx *b = iwl->ba_del_tid < 8 ? ba_by_tid(iwl, iwl->ba_del_tid) : 0;

        iwl->ba_del_pend = 0;
        if (b) {
            iwl_mvm_ba_close(iwl, b);
            lx_printk("iwl_mvm: Block Ack RX TID %u cerrado por el AP\n",
                      (unsigned)iwl->ba_del_tid);
        }
    }

    /* 2. ADDBA Request nuevo: alta en el firmware, respuesta al AP luego. */
    if (iwl->ba_req_pend) {
        uint16_t req = iwl->ba_req_params;
        uint8_t tid = (uint8_t)((req >> 2) & 0xfu);
        uint8_t token = iwl->ba_req_token;
        uint16_t timeout = iwl->ba_req_timeout;
        struct iwl_ba_rx *b = 0;
        const char *why = 0;
        unsigned i;

        iwl->ba_req_pend = 0;
        if (!iwl->ht)
            why = "sin HT";
        else if (tid >= 8)
            why = "TID fuera de rango";
        else if (!(req & (1u << 1)))
            why = "política diferida";
        if (!why) {
            /* Un ADDBA para un TID con sesión la sustituye (mac80211 hace lo
             * mismo: baja y alta). */
            b = ba_by_tid(iwl, tid);
            if (b)
                iwl_mvm_ba_close(iwl, b);
            b = 0;
            for (i = 0; i < IWL_BA_RX_MAX; i++) {
                if (!iwl->ba_rx[i].used) {
                    b = &iwl->ba_rx[i];
                    break;
                }
            }
            /* Sin hueco: en la ROG el AP abre antes las de TID 5 y 6 (poco
             * tráfico) y la de TID 0, la de las descargas, se quedaba fuera.
             * Una petición best effort echa a una sesión que no lo sea. */
            if (!b && ba_tid_prioritario(tid)) {
                for (i = 0; i < IWL_BA_RX_MAX; i++) {
                    struct iwl_ba_rx *v = &iwl->ba_rx[i];

                    if (v->used && v->active && !ba_tid_prioritario(v->tid)) {
                        uint8_t vtid = v->tid;

                        iwl_mvm_ba_close(iwl, v);
                        iwl_mvm_send_delba(iwl, vtid);
                        lx_printk("iwl_mvm: Block Ack RX TID %u cerrado para dar sitio al TID %u\n",
                                  (unsigned)vtid, (unsigned)tid);
                        b = v;
                        break;
                    }
                }
            }
            if (!b)
                why = "sin hueco para otra sesión";
        }
        if (!why) {
            iwl_mvm_reorder_init(b, tid, iwl->ba_req_ssn, ba_win_de((uint16_t)(req >> 6)));
            if (iwl_mvm_ba_fw_op(iwl, 1, tid, b->ssn, b->win, 0) != 0) {
                why = "el comando no salió";
            } else {
                b->used = 1;
                b->active = 0;
                iwl->ba_cmd_slot = (uint8_t)(b - iwl->ba_rx);
                iwl->ba_cmd_token = token;
                iwl->ba_cmd_timeout = timeout;
                iwl->ba_cmd_ns = lx_ktime_get_ns();
                iwl->ba_cmd_baid = -1;
                iwl->ba_cmd_state = IWL_BA_CMD_WAIT;
            }
        }
        if (why)
            iwl_mvm_ba_decline(iwl, token, tid, req, timeout, why);
    }
}
