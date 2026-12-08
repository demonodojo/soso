#ifndef IWL_AX211_H
#define IWL_AX211_H

#include <stdint.h>
#include <stddef.h>
#include "iwl_internal.h"

#define IWL_AX211_MAX_SCAN 32
#define IWL_AX211_SSID_MAX 32
#define IWL_PHY_DB_MAX_ENTRIES 64

struct iwl_phy_db_entry {
    uint8_t *data;
    uint16_t size;
    uint16_t type;
    uint16_t group;
};

struct iwl_ax211_tfd {
    uint64_t addr;
    uint16_t num_bytes;
    uint8_t reserved[6];
} __attribute__((packed));

struct lx_pci_dev;

/* Cola de tramas Ethernet ya listas para la pila IP. Con Block Ack un solo
 * MPDU puede liberar la ventana entera del buffer de reordenación, así que no
 * basta una trama aparcada: el drenaje deja de consumir MPDU cuando quedan
 * menos de `IWL_RXQ_RESERVA` huecos, que es lo más que pueden soltar de golpe
 * las sesiones abiertas (lo que guardan más la trama que llega). */
#define IWL_RXQ_N        256u
#define IWL_BA_RX_MAX    2u
#define IWL_RXQ_RESERVA  (IWL_BA_RX_MAX * IWL_BA_WIN_HT + 2u)

/* Una sesión de Block Ack de RX y su buffer de reordenación (Linux
 * `iwl_mvm_baid_data` + `iwl_mvm_reorder_buffer`, una sola cola RX). Las
 * tramas se guardan ya convertidas a Ethernet, en el hueco `sn % win`. */
struct iwl_ba_rx {
    uint8_t used;        /* hueco con sesión (pedida o activa) */
    uint8_t active;      /* el firmware devolvió BAID y se contestó al AP */
    uint8_t valid;       /* ya llegó la primera MPDU de la sesión */
    uint8_t tid;
    uint8_t baid;
    uint16_t win;
    uint16_t ssn;
    uint16_t head_sn;
    uint16_t num_stored;
    uint16_t len[IWL_BA_WIN_HT];
    uint64_t stored_ns[IWL_BA_WIN_HT];
    uint8_t frame[IWL_BA_WIN_HT][IWL_MAX_ETH_FRAME];
};

struct iwl_ax211_priv {
    struct lx_pci_dev *pdev;
    volatile uint32_t *mmio;
    uint16_t device_id;
    int family;
    int gen3;
    uint8_t mac[6];
    int alive;
    int probed;
    int associated;
    char ssid[IWL_AX211_SSID_MAX + 1];
    uint8_t bssid[6];
    uint8_t channel;

    struct iwl_fw_image fw;
    uint8_t fw_8000_cached;
    /* Bloques DMA de paginación del ucode 8000; se reutilizan al recuperar. */
    void *paging_cpu[33];
    uint64_t paging_dma[33];
    /* Calibración por defecto de cada imagen (TLV DEF_CALIB); la usa PHY_CFG. */
    struct iwl_calib_ctrl default_calib[IWL_UCODE_TYPE_MAX];
    const uint8_t *iml;
    unsigned long iml_len;
    /* Fichero PNVM crudo (TLV); la sección se elige tras ALIVE por sku_id. */
    uint8_t *pnvm_file;
    unsigned long pnvm_file_len;
    uint32_t hw_rev;
    uint32_t hw_rf_id;
    int pnvm_published;
    unsigned pnvm_n_chunks;
    struct iwl_pnvm_dma_chunk {
        void *cpu;
        uint64_t dma;
        uint32_t len;
    } pnvm_chunks[IPC_DRAM_MAP_ENTRY_NUM_MAX];
    void *pnvm_desc_cpu;
    uint64_t pnvm_desc_dma;
    /* Modo continuo (sin capa 32): un solo blob DMA. */
    void *pnvm_cont_cpu;
    uint64_t pnvm_cont_dma;
    unsigned long pnvm_cont_len;
    /* Mapa DMA de las secciones ya subidas, para no reenviarlas al reiniciar. */
    struct iwl_context_info_dram dram_cache;
    const uint8_t *dram_fw_src;
    int dram_cached;

    uint64_t scratch_dma;
    uint64_t info_dma;
    uint64_t ctxt_dma;
    uint64_t mtr_dma;
    uint64_t mcr_dma;
    uint64_t cr_head;
    uint64_t cr_tail;
    uint64_t tr_head;
    uint64_t tr_tail;
    void *mtr_cpu;
    void *mcr_cpu;
    void *hcmd_first_tb_cpu;
    uint64_t hcmd_first_tb_dma;
    void *scd_bc_cpu;
    uint64_t scd_bc_dma;
    uint32_t scd_base_addr;
    uint8_t tx_8000_ready;
    /* Buffers del context-info, reutilizados al reiniciar el transporte. */
    void *scratch_cpu;
    void *info_cpu;
    void *ctxt_cpu;
    void *kw_cpu;
    uint64_t kw_dma;
    void *tx_ring_cpu[IWL_8000_NUM_QUEUES];
    uint64_t tx_ring_dma[IWL_8000_NUM_QUEUES];
    uint8_t tx_preload_ready;
    void *fw_8000_chunk_cpu;
    uint64_t fw_8000_chunk_dma;
    uint32_t fw_8000_chunk_size;
    void *ict_cpu;
    uint64_t ict_dma;
    void *iml_cpu;
    uint64_t iml_dma;
    unsigned long iml_cpu_len;

    void *rx_bd_cpu;
    void *used_bd_cpu;
    void *rx_page_cpu;
    volatile uint16_t *rb_stts;
    uint64_t rx_bd_dma;
    uint64_t used_bd_dma;
    uint64_t rx_page_dma;
    uint64_t rb_stts_dma;
    uint16_t rx_read;
    uint16_t rx_write;
    uint16_t cmd_write;
    uint16_t cmd_qid;

    uint16_t mgmt_txq_id;
    uint16_t mgmt_txq_write;
    /* Consumidor de la cola TX: lo avanza la respuesta del firmware. Sin él,
     * `mgmt_txq_write` daba la vuelta cada 16 tramas y pisaba TFDs en vuelo. */
    uint16_t mgmt_txq_read;
    uint16_t data_txq_id;
    uint16_t data_txq_write;
    uint16_t data_txq_read;
    uint32_t tx_full_drop;
    uint8_t mgmt_txq_ready;
    uint8_t data_txq_ready;
    void *mgmt_tfd_cpu;
    uint64_t mgmt_tfd_dma;
    void *mgmt_first_tb_cpu;
    uint64_t mgmt_first_tb_dma;
    void *mgmt_body_cpu;
    uint64_t mgmt_body_dma;
    void *mgmt_bc_cpu;
    uint64_t mgmt_bc_dma;
    void *data_tfd_cpu;
    uint64_t data_tfd_dma;
    void *data_first_tb_cpu;
    uint64_t data_first_tb_dma;
    void *data_body_cpu;
    uint64_t data_body_dma;
    void *data_bc_cpu;
    uint64_t data_bc_dma;
    void *invalid_tx_cmd_cpu;
    uint64_t invalid_tx_cmd_dma;
    uint16_t invalid_tx_cmd_size;

    struct iwl_ax211_tfd tfd[256];
    uint16_t mtr_write;
    uint16_t mcr_read;
    uint16_t mcr_write;
    uint16_t cmd_seq;

    struct iwl_ax211_bss scan[IWL_AX211_MAX_SCAN];
    int scan_count;
    int scan_active;
    int scan_complete;
    uint32_t scan_uid;
    int scan_end;
    uint8_t nvm_ready;
    uint32_t nvm_n_channels;
    uint32_t nvm_chan_flags[IWL_NUM_CHANNELS];
    int scan_cfg_sent;
    int init_complete;
    /* Resultados de calibración INIT conservados hasta su envío a RT. */
    struct iwl_phy_db_entry phy_db[IWL_PHY_DB_MAX_ENTRIES];
    unsigned phy_db_count;
    int phy_db_collecting;
    int phy_db_error;
    int pnvm_complete;
    uint32_t sku_id[3];
    int radio_ready;
    int mvm_up_done;
    int phy_ctxt_added;
    int mac_ctxt_added;
    int binding_added;
    uint8_t phy_channel;
    uint8_t phy_band;
    uint8_t scan_mac_id;
    uint8_t fw_link_id;
    uint8_t link_active;
    uint8_t ap_sta_id;
    uint8_t mlme_auth_ok;
    uint8_t mlme_assoc_ok;
    uint8_t last_mgmt_tx_status;
    uint8_t auth_ctl_filter;
    uint8_t dtim_period;
    uint16_t beacon_int;
    uint16_t assoc_id;
    /* Sincronización del último beacon del BSSID (Linux bss_conf sync_*). */
    uint64_t sync_tsf;
    uint32_t sync_device_ts;
    uint8_t sync_dtim_count;
    uint8_t sync_beacon_seen;
    uint8_t assoc_pending_beacon;
    /* Rate-limit del log TIM (evita llenar SOSOLOG). */
    uint8_t tim_logged;
    uint8_t tim_log_dtim_count;
    uint8_t tim_log_dtim_period;
    uint16_t tim_log_beacon_int;
    uint8_t scan_rx_ant;
    uint32_t phy_sku;
    uint8_t fw_valid_tx_ant;
    uint8_t fw_valid_rx_ant;
    uint8_t valid_tx_ant;
    uint8_t valid_rx_ant;
    uint8_t lar_enabled;
    uint8_t mcc_done;
    /* Perfil regulatorio realmente aplicado (no solo «MCC contestó»). */
    uint8_t lar_regdom_set;
    uint16_t mcc_applied;
    uint32_t mcc_status;
    /* Origen de la última lista de canales: IWL_CHAN_SRC_*. */
    uint8_t chan_src;
    uint8_t scan_passive_only;
    uint8_t n_scan_channels;
    struct iwl_fw_cmd_version cmd_ver[IWL_CMD_VER_MAX];
    unsigned cmd_ver_count;
    uint32_t fw_capa[IWL_FW_CAPA_SETS];
    int cmd_pending;
    uint16_t cmd_pending_seq;
    uint8_t cmd_pending_group;
    uint8_t cmd_pending_id;
    /* Propiedad de slots de la cola de comandos (R4). El anillo es FIFO
     * estricto: [cmd_read, cmd_write) son los slots en vuelo y ninguno se
     * reutiliza hasta que el FW responde o se reinicia el transporte. */
    uint8_t cmd_slot_state[IWL_CMD_QUEUE_SIZE];
    uint8_t cmd_slot_group[IWL_CMD_QUEUE_SIZE];
    uint8_t cmd_slot_id[IWL_CMD_QUEUE_SIZE];
    uint16_t cmd_slot_seq[IWL_CMD_QUEUE_SIZE];
    uint16_t cmd_read;
    uint16_t cmd_poisoned;
    uint32_t cmd_backpressure;
    uint32_t cmd_reentry_reject;
    uint32_t cmd_recover;
    uint8_t cmd_needs_recover;
    /* Punteros SRAM del ALIVE (Linux mvm/fw.c) para volcar error en SW_ERR. */
    uint32_t dbg_lmac_err_ptr[2];
    uint32_t dbg_umac_err_ptr;
    /* Última vez que avanzó el consumidor RX (ms de uptime). */
    uint64_t rx_last_progress_ms;
    uint16_t rx_health_read_snap;
    uint8_t rx_had_traffic;
    /* Guardia de reentrada: envío/RX/poll tienen un único propietario. */
    uint8_t in_trans;
    /* Top-half MSI: ack hecho con in_trans; el próximo poll drena. */
    uint8_t irq_pending;
    int cmd_status;
    int cmd_fw_err;
    uint8_t cmd_resp[2056];
    uint16_t cmd_resp_len;
    /* Longitud anunciada por el FW antes de recortar a cmd_resp[]. */
    uint16_t cmd_resp_wire_len;
    uint8_t cmd_resp_trunc;
    /* Paquetes RX descartados por anunciar más bytes de los recibidos. */
    uint32_t rx_trunc_drop;
    /* Descriptores completados con un VID que no designa ningún buffer. */
    uint32_t rx_vid_drop;
    /* RBs que traían más de un paquete (22000 y 8000 los empaquetan). */
    uint32_t rx_multi_rb;
    /* MPDUs de datos descartadas: cifrado, direcciones o encapsulado. */
    uint32_t rx_data_drop;
    /* MPDUs de datos convertidas a Ethernet y entregadas. */
    uint32_t rx_data_ok;
    uint8_t last_rx_channel;
    int8_t last_rx_rssi;
    uint8_t last_rx_band24;

    /* Tramas IP esperando a `iwl_mvm_rx_8023` (ver `IWL_RXQ_N`). smoltcp pide
     * en bucle hasta que no queda ninguna. `rxq_head`/`rxq_tail` cuentan sin
     * módulo; el hueco es `% IWL_RXQ_N`. */
    uint16_t rxq_len[IWL_RXQ_N];
    uint8_t rxq[IWL_RXQ_N][IWL_MAX_ETH_FRAME];
    unsigned rxq_head;
    unsigned rxq_tail;
    /* RB a medio leer. Con la cola sin sitio para lo que pueda soltar un MPDU,
     * el siguiente no se consume: el anillo no se recicla y el firmware sigue
     * teniendo sitio. */
    uint8_t rx_hold;
    uint8_t rx_rb_stop;
    unsigned rx_rb_off;
    unsigned rx_rb_n;

    /* Cola propia para EAPOL. Si el supplicant y smoltcp comparten la de datos,
     * el primero que lee se lleva M1/M3 y la autenticación se queda colgada. */
    uint8_t eapolq[4][512];
    int eapolq_head;
    int eapolq_tail;

    /* Claves CCMP ya en el firmware: mientras valga 0 se transmite en claro y
     * se aceptan datos sin proteger (sólo el 4-way). */
    uint8_t keys_installed;
    /* Enlace utilizable para IP. Asociada no es autorizada. */
    uint8_t authorized;
    /* Próximo seq_ctrl de datos no QoS (mac80211 `sdata->sequence_number`):
     * el TX CMD gen2/gen3 no pide al firmware que lo ponga. */
    uint16_t tx_seq_ctrl;
    /* 802.11n de esta asociación, decidido con el beacon de la BSS elegida
     * (`iwl_mvm_assoc_prepare`). `qos`: WMM, los datos salen como QoS Data
     * TID 0. `ht`: HT Capabilities en la Assoc Request y TLC en modo HT. */
    uint8_t qos;
    uint8_t ht;
    /* seq_ctrl de QoS Data TID 0: espacio de secuencia propio por TID. */
    uint16_t tx_seq_tid0;
    uint8_t ht_mcs[2];
    uint8_t ht_cap;
    /* TLC/LQ aceptado: los datos dejan la tasa fija (CMD_RATE) y la elige el
     * firmware. EAPOL sigue a tasa mínima, como mac80211 (USE_MINRATE). */
    uint8_t tlc_ok;
    /* Block Ack de recepción (A-MPDU del AP). La petición llega en el RX y se
     * atiende en `iwl_mvm_ba_poll`, fuera del drenaje: hace falta un ADD_STA
     * síncrono antes de contestar. */
    uint8_t ba_req_pend;
    uint8_t ba_req_token;
    uint16_t ba_req_params;
    uint16_t ba_req_timeout;
    uint16_t ba_req_ssn;
    uint8_t ba_del_pend;
    uint8_t ba_del_tid;
    struct iwl_ba_rx ba_rx[IWL_BA_RX_MAX];
    /* Comando de alta de BAID en vuelo (asíncrono). La respuesta la recoge
     * `iwl_mvm_ba_cmd_resp` desde el RX y el ADDBA Response sale después, desde
     * `iwl_mvm_ba_poll`: al AP no se le dice que sí hasta que el firmware lo
     * ha confirmado. `ba_cmd_skip`: respuestas de bajas anteriores que llegan
     * antes (el firmware contesta en orden). */
    uint8_t ba_cmd_state;
    uint8_t ba_cmd_slot;
    uint8_t ba_cmd_skip;
    int16_t ba_cmd_baid;
    uint64_t ba_cmd_ns;
    /* Lo que hay que repetir en el ADDBA Response de la petición en curso. */
    uint8_t ba_cmd_token;
    uint16_t ba_cmd_timeout;
    uint32_t ba_sessions;
    uint32_t ba_declined;
    uint32_t ba_timeout_rel;
    /* Duplicados (Linux `iwl_mvm_is_dup`): último seq_ctrl por TID, 8 = no QoS;
     * bit i de `rx_seq_valid` = hay uno guardado. */
    uint16_t rx_last_seq[9];
    uint16_t rx_seq_valid;
    uint32_t rx_dup_drop;
    uint32_t rx_oldsn_drop;   /* tiradas por el buffer de reordenación */
    /* IP que no cupo en `rx_pend` (no debería: el drenaje para antes) y EAPOL
     * descartado con su cola llena. */
    uint32_t rxq_full_drop;
    uint32_t eapolq_full_drop;
    /* Caídas de enlace vistas desde el arranque y la última causa. */
    uint32_t link_lost;
    uint8_t link_lost_cause;
    uint16_t link_lost_reason;
    /* Vigilante de la cola TX de datos (`iwl_txq_stuck_timer`): puntero de
     * lectura cuando se armó y desde cuándo no se mueve. 0 = desarmado. */
    uint16_t txq_wd_read;
    uint64_t txq_wd_since_ms;

    char phase[48];
};

extern struct iwl_ax211_priv g_iwl;

#define IWL_BA_CMD_NONE  0
#define IWL_BA_CMD_WAIT  1
#define IWL_BA_CMD_DONE  2

static inline unsigned iwl_rxq_count(const struct iwl_ax211_priv *iwl)
{
    return iwl->rxq_head - iwl->rxq_tail;
}

/* `link_lost_cause`. El kernel los traduce a texto en `wifi.rs`. */
#define IWL_LINK_LOST_NONE      0
#define IWL_LINK_LOST_DEAUTH    1
#define IWL_LINK_LOST_DISASSOC  2
#define IWL_LINK_LOST_BEACONS   3
#define IWL_LINK_LOST_FW_ERROR  4
#define IWL_LINK_LOST_TXQ_STUCK 5
#define IWL_LINK_LOST_RX_STUCK  6

void lx_iwlwifi_set_alive(int alive);
void lx_iwlwifi_set_phase(const char *phase);

int iwl_ax211_register(void);
int iwl_ax211_start_firmware(void);
int iwl_ax211_probed(void);
int iwl_ax211_id_supported(uint16_t device_id);
int iwl_ax211_family_from_id(uint16_t device_id);
const char *iwl_ax211_family_name(int family);
const char *iwl_ax211_unclaimed_family(uint16_t device_id);
void iwl_ax211_log_unclaimed(uint16_t device_id);
void iwl_ax211_log_missing_devices(void);
void iwl_ax211_poll(void);
int iwl_ax211_alive(void);
const char *iwl_ax211_phase(void);

int iwl_ax211_scan(struct iwl_ax211_bss *out, int max, int *count);
int iwl_ax211_get_scan_results(struct iwl_ax211_bss *out, int max, int *count);
int iwl_ax211_connect_open(const char *ssid);
int iwl_ax211_connect_wpa2(const char *ssid, const uint8_t psk[32]);
int iwl_ax211_install_key(const uint8_t key[16], int key_idx);
int iwl_ax211_install_gtk(const uint8_t key[16], int key_idx, const uint8_t rsc[8]);
int iwl_ax211_connected(void);
int iwl_ax211_authorized(void);
void iwl_ax211_set_authorized(int authorized);
int iwl_ax211_rsn_ie(uint8_t *out, int max);
int iwl_ax211_rx(uint8_t *buf, int buflen);
int iwl_ax211_rx_eapol(uint8_t *buf, int buflen);
int iwl_ax211_tx(const uint8_t *buf, int len);
int iwl_ax211_can_tx(void);
int iwl_ax211_mac(uint8_t mac[6]);
int iwl_ax211_bssid(uint8_t bssid[6]);

void iwl_ax211_deliver_rx(const uint8_t *data, int len);
void iwl_ax211_deliver_eapol(const uint8_t *data, int len);
void iwl_ax211_add_bss(const struct iwl_ax211_bss *bss);

int iwl_fw_parse_pnvm(struct iwl_ax211_priv *iwl, const uint8_t *pnvm, unsigned long pnvm_len);
int iwl_fw_upload_sections(struct iwl_ax211_priv *iwl, struct iwl_context_info_dram *dram);
int iwl_trans_send_cmd(struct iwl_ax211_priv *iwl, uint8_t group, uint8_t id,
                       const void *payload, uint16_t pay_len);
int iwl_trans_send_cmd_async(struct iwl_ax211_priv *iwl, uint8_t group, uint8_t id,
                             const void *payload, uint16_t pay_len);
int iwl_trans_send_cmd_wait(struct iwl_ax211_priv *iwl, uint8_t group, uint8_t id,
                            const void *payload, uint16_t pay_len, int wait_ms);
int iwl_trans_txq_alloc_mgmt(struct iwl_ax211_priv *iwl, uint8_t sta_id);
int iwl_trans_txq_alloc_data(struct iwl_ax211_priv *iwl, uint8_t sta_id, uint8_t tid);
void iwl_trans_txq_drain_mgmt(struct iwl_ax211_priv *iwl);
void iwl_trans_txq_drain_data(struct iwl_ax211_priv *iwl);
int iwl_trans_wait_mgmt_tx_resp(struct iwl_ax211_priv *iwl, unsigned iters);
int iwl_trans_tx(struct iwl_ax211_priv *iwl, uint16_t txq_id,
                 const void *payload, uint16_t pay_len);
unsigned iwl_trans_tx_space(const struct iwl_ax211_priv *iwl);
unsigned iwl_trans_data_tx_space(const struct iwl_ax211_priv *iwl);
void iwl_trans_tx_reclaim(struct iwl_ax211_priv *iwl, uint16_t seq);
int iwl_trans_check_health(struct iwl_ax211_priv *iwl, uint64_t now_ms);
void iwl_trans_alive_store_dbg_ptrs(struct iwl_ax211_priv *iwl,
                                    const uint8_t *data, int pay);
void iwl_trans_dump_fw_errors(struct iwl_ax211_priv *iwl);
void iwl_ax211_check_health(uint64_t now_ms);

#endif
