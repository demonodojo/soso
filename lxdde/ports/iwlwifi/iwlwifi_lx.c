/* Puente lx_emul → driver Intel AX211/AX200. */
#include "lx_emul.h"
#include "iwl_ax211.h"
#include "iwl_internal.h"

extern int lx_mac80211_register_hw(void);

static int driver_registered;

int lx_iwlwifi_init_module(void)
{
    if (driver_registered)
        return 0;
    int err = iwl_ax211_register();
    if (err == 0)
        driver_registered = 1;
    return err;
}

int lx_iwlwifi_start_module(void)
{
    if (!iwl_ax211_probed()) {
        iwl_ax211_log_missing_devices();
        return -1;
    }
    int err = iwl_ax211_start_firmware();
    if (err == 0)
        err = lx_mac80211_register_hw();
    return err;
}

void lx_iwlwifi_exit_module(void)
{
    lx_printk("iwlwifi: exit\n");
}

int lx_iwlwifi_fw_alive(void)
{
    return iwl_ax211_alive();
}

int lx_iwlwifi_probed(void)
{
    return iwl_ax211_probed();
}

const char *lx_iwlwifi_fw_phase(void)
{
    return iwl_ax211_phase();
}

int lx_iwlwifi_scan(struct iwl_ax211_bss *out, int max, int *count)
{
    return iwl_ax211_scan(out, max, count);
}

int lx_iwlwifi_get_scan_results(struct iwl_ax211_bss *out, int max, int *count)
{
    return iwl_ax211_get_scan_results(out, max, count);
}

int lx_iwlwifi_connect_open(const char *ssid)
{
    return iwl_ax211_connect_open(ssid);
}

int lx_iwlwifi_connect_wpa2(const char *ssid, const unsigned char psk[32])
{
    return iwl_ax211_connect_wpa2(ssid, psk);
}

int lx_iwlwifi_install_key(const unsigned char key[16], int key_idx)
{
    return iwl_ax211_install_key(key, key_idx);
}

int lx_iwlwifi_install_gtk(const unsigned char key[16], int key_idx,
                           const unsigned char rsc[8])
{
    return iwl_ax211_install_gtk(key, key_idx, rsc);
}

int lx_iwlwifi_connected(void)
{
    return iwl_ax211_connected();
}

int lx_iwlwifi_authorized(void)
{
    return iwl_ax211_authorized();
}

void lx_iwlwifi_set_authorized(int authorized)
{
    iwl_ax211_set_authorized(authorized);
}

int lx_iwlwifi_rsn_ie(unsigned char *out, int max)
{
    return iwl_ax211_rsn_ie(out, max);
}

int lx_iwlwifi_rx(unsigned char *buf, int buflen)
{
    return iwl_ax211_rx(buf, buflen);
}

int lx_iwlwifi_rx_eapol(unsigned char *buf, int buflen)
{
    return iwl_ax211_rx_eapol(buf, buflen);
}

int lx_iwlwifi_tx(const unsigned char *buf, int len)
{
    return iwl_ax211_tx(buf, len);
}

int lx_iwlwifi_can_send(void)
{
    return iwl_ax211_can_tx();
}

int lx_iwlwifi_mac(unsigned char mac[6])
{
    return iwl_ax211_mac(mac);
}

int lx_iwlwifi_bssid(unsigned char bssid[6])
{
    return iwl_ax211_bssid(bssid);
}

void lx_iwlwifi_poll(void)
{
    iwl_ax211_poll();
}

uint32_t lx_iwlwifi_irq_top(void)
{
    return iwl_trans_irq_top(&g_iwl);
}

void lx_iwlwifi_enable_runtime_ints(void)
{
    iwl_trans_enable_runtime_ints(&g_iwl);
}

void lx_iwlwifi_check_health(uint64_t now_ms)
{
    iwl_ax211_check_health(now_ms);
}

/* Espejo de `LxIwlContadores` en kernel/src/lxdde/wifi.rs. */
struct lx_iwl_counters {
    uint32_t tx_full_drop;
    uint32_t rxq_full_drop;
    uint32_t eapolq_full_drop;
    uint32_t rx_multi_rb;
    uint32_t rx_trunc_drop;
    uint32_t rx_vid_drop;
    uint32_t rx_data_drop;
    uint32_t rx_data_ok;
    uint32_t cmd_backpressure;
    uint32_t link_lost;
    uint32_t link_lost_cause;
    uint32_t link_lost_reason;
    /* 802.11n: sesiones de Block Ack aceptadas/rechazadas, MPDU tiradas por
     * duplicadas o por el buffer de reordenación (SN ya entregado o repetido) y
     * huecos saltados por tiempo. */
    uint32_t ba_sessions;
    uint32_t ba_declined;
    uint32_t rx_dup_drop;
    uint32_t rx_oldsn_drop;
    uint32_t ba_timeout_rel;
};

void lx_iwlwifi_counters(struct lx_iwl_counters *out)
{
    const struct iwl_ax211_priv *iwl = &g_iwl;

    if (!out)
        return;
    out->tx_full_drop = iwl->tx_full_drop;
    out->rxq_full_drop = iwl->rxq_full_drop;
    out->eapolq_full_drop = iwl->eapolq_full_drop;
    out->rx_multi_rb = iwl->rx_multi_rb;
    out->rx_trunc_drop = iwl->rx_trunc_drop;
    out->rx_vid_drop = iwl->rx_vid_drop;
    out->rx_data_drop = iwl->rx_data_drop;
    out->rx_data_ok = iwl->rx_data_ok;
    out->cmd_backpressure = iwl->cmd_backpressure;
    out->link_lost = iwl->link_lost;
    out->link_lost_cause = iwl->link_lost_cause;
    out->link_lost_reason = iwl->link_lost_reason;
    out->ba_sessions = iwl->ba_sessions;
    out->ba_declined = iwl->ba_declined;
    out->rx_dup_drop = iwl->rx_dup_drop;
    out->rx_oldsn_drop = iwl->rx_oldsn_drop;
    out->ba_timeout_rel = iwl->ba_timeout_rel;
}

/* Antes de reintentar una conexión: el intento anterior pudo dejar MAC, STA
 * o colas a medias en el firmware, así que se parte de un firmware recién
 * cargado (el siguiente scan/connect pasa por `iwl_ax211_ensure_ready`). */
void lx_iwlwifi_reset_link(void)
{
    g_iwl.associated = 0;
    g_iwl.authorized = 0;
    g_iwl.keys_installed = 0;
    g_iwl.cmd_needs_recover = 1;
}

struct lx_iwl_dma_range {
    uint64_t pa;
    uint64_t len;
};

static void push_dma(struct lx_iwl_dma_range *out, int max, int *n,
                     uint64_t pa, uint64_t len)
{
    if (!pa || !len || !out || *n >= max)
        return;
    out[*n].pa = pa;
    out[*n].len = len;
    (*n)++;
}

int lx_iwlwifi_dma_ranges(struct lx_iwl_dma_range *out, int max)
{
    struct iwl_ax211_priv *iwl = &g_iwl;
    int n = 0;
    unsigned bd_sz = IWL_GEN2_RX_N * 16u;
    unsigned used_sz = IWL_GEN2_RX_N * 8u;
    unsigned rx_pages = (unsigned)IWL_GEN2_RX_N * (unsigned)IWL_GEN2_RX_SZ;

    push_dma(out, max, &n, iwl->rx_bd_dma, bd_sz);
    push_dma(out, max, &n, iwl->used_bd_dma, used_sz);
    push_dma(out, max, &n, iwl->rb_stts_dma, 16);
    push_dma(out, max, &n, iwl->rx_page_dma, rx_pages);
    push_dma(out, max, &n, iwl->mtr_dma,
             (uint64_t)IWL_CMD_QUEUE_SIZE * (uint64_t)IWL_TFH_TFD_SIZE);
    push_dma(out, max, &n, iwl->mcr_dma,
             (uint64_t)IWL_CMD_QUEUE_SIZE * (uint64_t)IWL_CMD_SLOT_SIZE);
    push_dma(out, max, &n, iwl->data_body_dma,
             (uint64_t)IWL_MGMT_QUEUE_SIZE * (uint64_t)IWL_MGMT_TX_SLOT_SIZE);
    push_dma(out, max, &n, iwl->mgmt_body_dma,
             (uint64_t)IWL_MGMT_QUEUE_SIZE * (uint64_t)IWL_MGMT_TX_SLOT_SIZE);
    return n;
}
