/* Host: contrato DMA del anillo RX por generación y camino de datos 802.11.
 *
 * Fija los cuatro defectos que la investigación del 15/09/2026 reprodujo con
 * sondas desechables (`target/wifi-investigation-2026-09-15/rx-audit.c`):
 *
 *   1. El descriptor de buffer libre de AX211 mide 16 B con el `rbid` fuera
 *      de la dirección, no 8 B con la dirección sola.
 *   2. El descriptor completado de AX211 mide 32 B con el `rbid` en el
 *      offset 4, no 2 B con un índice directo.
 *   3. El descriptor que precede a la MPDU son 48 B (AX200) o 56 (AX211),
 *      nunca los 4 de `iwl_rx_mpdu_res_start`.
 *   4. Las MPDU de datos tienen que llegar convertidas a Ethernet, y EAPOL
 *      por una cola distinta de la de la pila IP.
 *
 * Nada de esto acredita hardware: son contratos de formato y de conversión.
 */
#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <stdlib.h>

#include "lx_emul.h"
#include "iwl_internal.h"
#include "iwl_ax211.h"
#include "iwl_test_frames.h"

static uint32_t g_mmio_stub[IWL_TEST_MMIO_WORDS];
static unsigned g_data_rx;
static unsigned g_eapol_rx;
static uint8_t g_last_data[2048];
static int g_last_data_len;
static uint8_t g_last_eapol[2048];
static int g_last_eapol_len;

void lx_printk(const char *fmt, ...) { (void)fmt; }
void lx_mdelay(unsigned int ms) { (void)ms; }
void lx_udelay(unsigned int us) { (void)us; }

void *lx_dma_alloc_coherent(void *dev, size_t size, uint64_t *dma, unsigned gfp)
{
    (void)dev;
    (void)gfp;
    void *p = aligned_alloc(4096, (size + 4095u) & ~(size_t)4095u);
    if (p && dma)
        *dma = (uint64_t)(uintptr_t)p;
    return p;
}

void lx_dma_free_coherent(void *dev, size_t size, void *cpu, uint64_t dma)
{
    (void)dev;
    (void)size;
    (void)dma;
    free(cpu);
}

int iwl_fw_cmd_ver(struct iwl_ax211_priv *iwl, uint8_t group, uint8_t cmd)
{
    (void)iwl;
    if (group == DATA_PATH_GROUP && cmd == SCD_QUEUE_CONFIG_CMD)
        return 3;
    return 0;
}

void iwl_ax211_deliver_rx(const uint8_t *data, int len)
{
    g_data_rx++;
    g_last_data_len = len;
    if (len > 0 && len <= (int)sizeof(g_last_data))
        memcpy(g_last_data, data, (size_t)len);
}

void iwl_ax211_deliver_eapol(const uint8_t *data, int len)
{
    g_eapol_rx++;
    g_last_eapol_len = len;
    if (len > 0 && len <= (int)sizeof(g_last_eapol))
        memcpy(g_last_eapol, data, (size_t)len);
}

void lx_iwlwifi_set_alive(int alive) { (void)alive; }
void iwl_ax211_add_bss(const struct iwl_ax211_bss *bss) { (void)bss; }

void iwl_mvm_rx_scan_frame(struct iwl_ax211_priv *iwl, const uint8_t *frame, int len)
{
    (void)iwl;
    (void)frame;
    (void)len;
}

void iwl_mvm_rx_mlme_frame(struct iwl_ax211_priv *iwl, const uint8_t *frame, int len)
{
    (void)iwl;
    (void)frame;
    (void)len;
}

void iwl_mvm_on_scan_complete(struct iwl_ax211_priv *iwl, uint32_t uid, uint8_t status)
{
    (void)iwl;
    (void)uid;
    (void)status;
}

int iwl_fw_upload_sections(struct iwl_ax211_priv *iwl, struct iwl_context_info_dram *dram)
{
    (void)iwl;
    (void)dram;
    return 0;
}

#include "iwl_fw_pnvm_weak.c"
#include "iwl_trans.c"

static int fails;

static void check(int ok, const char *label)
{
    printf("%s: %s\n", ok ? "PASS" : "FAIL", label);
    if (!ok)
        fails++;
}

static const uint8_t STA_MAC[6] = { 0x02, 0x11, 0x22, 0x33, 0x44, 0x55 };
static const uint8_t AP_MAC[6] = { 0x06, 0xaa, 0xbb, 0xcc, 0xdd, 0xee };
static const uint8_t PEER_MAC[6] = { 0x0a, 0x01, 0x02, 0x03, 0x04, 0x05 };

static void priv_init(struct iwl_ax211_priv *iwl, int gen3)
{
    memset(iwl, 0, sizeof(*iwl));
    iwl->gen3 = gen3;
    iwl->mmio = g_mmio_stub;
    memcpy(iwl->mac, STA_MAC, 6);
    memcpy(iwl->bssid, AP_MAC, 6);
}

/* --- 1 y 2: formato del anillo RX ------------------------------------- */

static void test_free_bd(void)
{
    struct iwl_ax211_priv iwl;
    uint16_t rbid;
    uint64_t addr;

    priv_init(&iwl, 1);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    memcpy(&rbid, iwl.rx_bd_cpu, 2);
    memcpy(&addr, (const uint8_t *)iwl.rx_bd_cpu + 8, 8);
    check(rbid == 1 && addr == iwl.rx_page_dma,
          "AX211: BD libre de 16 B, rbid@0 = 1, dirección@8");

    priv_init(&iwl, 0);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    {
        uint64_t bd0;

        memcpy(&bd0, iwl.rx_bd_cpu, 8);
        check(bd0 == (iwl.rx_page_dma | 1u),
              "AX200: BD libre de 8 B, dirección | vid");
    }
}

/* Mete una notificación en el buffer `vid - 1` y la anuncia en la ranura 0. */
static void post_completion(struct iwl_ax211_priv *iwl, uint16_t vid,
                            const uint8_t *body, unsigned body_len)
{
    uint8_t *rb = (uint8_t *)iwl->rx_page_cpu + (size_t)(vid - 1u) * IWL_GEN2_RX_SZ;

    memset(rb, 0, IWL_GEN2_RX_SZ);
    memcpy(rb, body, body_len);
    memset(iwl->used_bd_cpu, 0, IWL_GEN2_RX_N * iwl_rx_cd_size(iwl));
    if (iwl->gen3) {
        struct iwl_rx_completion_desc *cd =
            (struct iwl_rx_completion_desc *)iwl->used_bd_cpu;

        cd[0].rbid = vid;
    } else {
        uint32_t *cd = (uint32_t *)iwl->used_bd_cpu;

        cd[0] = vid;
    }
    iwl->rx_read = 0;
    iwl->rb_stts[0] = 1;
}

static unsigned alive_notif(uint8_t *out)
{
    memset(out, 0, 16);
    out[0] = 4; /* len_n_flags: 4 B de cabecera, sin carga */
    out[4] = UCODE_ALIVE_NTFY;
    out[5] = 0; /* grupo legacy */
    return 8;
}

static void test_completion_desc(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t body[16];
    unsigned n = alive_notif(body);

    priv_init(&iwl, 1);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    post_completion(&iwl, 2, body, n);
    drain_rx_gen2(&iwl);
    check(iwl.alive, "AX211: completado de 32 B, rbid@4 = 2 → ALIVE");

    priv_init(&iwl, 0);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    post_completion(&iwl, 2, body, n);
    drain_rx_gen2(&iwl);
    check(iwl.alive, "AX200: completado de 4 B, vid = 2 → ALIVE (control)");
}

static void test_vid_invalido(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t body[16];
    unsigned n = alive_notif(body);

    priv_init(&iwl, 1);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    post_completion(&iwl, 1, body, n);
    /* VID 0 no designa buffer: ni se procesa ni se recicla. */
    {
        struct iwl_rx_completion_desc *cd =
            (struct iwl_rx_completion_desc *)iwl.used_bd_cpu;
        uint16_t wr = iwl.rx_write;

        cd[0].rbid = 0;
        drain_rx_gen2(&iwl);
        check(!iwl.alive && iwl.rx_vid_drop == 1 && iwl.rx_write == wr,
              "VID 0 se salta sin reciclar un buffer inventado");
    }
    post_completion(&iwl, 1, body, n);
    {
        struct iwl_rx_completion_desc *cd =
            (struct iwl_rx_completion_desc *)iwl.used_bd_cpu;

        cd[0].rbid = IWL_GEN2_RX_N + 1;
        drain_rx_gen2(&iwl);
        check(!iwl.alive && iwl.rx_vid_drop == 2, "VID fuera de rango se salta");
    }
}

/* --- 3 y 4: descriptor de MPDU y camino de datos ---------------------- */

static void test_rx_datapath(int gen3)
{
    struct iwl_ax211_priv iwl;
    uint8_t frame[256];
    uint8_t pkt[512];
    const uint8_t carga[4] = { 0xde, 0xad, 0xbe, 0xef };
    unsigned flen;
    unsigned n;
    const char *chip = gen3 ? "AX211" : "AX200";
    char label[128];

    priv_init(&iwl, gen3);
    iwl.associated = 1;
    g_data_rx = g_eapol_rx = 0;

    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, carga, 4);
    n = iwl_test_rx_packet(pkt, gen3, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    snprintf(label, sizeof(label),
             "%s: MPDU de datos → Ethernet en la cola IP", chip);
    check(g_data_rx == 1 && g_eapol_rx == 0 && g_last_data_len == 14 + 4 &&
              memcmp(g_last_data, STA_MAC, 6) == 0 &&
              memcmp(g_last_data + 6, PEER_MAC, 6) == 0 &&
              g_last_data[12] == 0x08 && g_last_data[13] == 0x00 &&
              memcmp(g_last_data + 14, carga, 4) == 0,
          label);

    flen = iwl_test_data_mpdu(frame, ETH_P_EAPOL, STA_MAC, AP_MAC, PEER_MAC, 0, carga, 4);
    n = iwl_test_rx_packet(pkt, gen3, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    snprintf(label, sizeof(label), "%s: EAPOL va a su cola, no a la de IP", chip);
    check(g_eapol_rx == 1 && g_data_rx == 1 && g_last_eapol_len == 14 + 4, label);
}

/* Linux `iwl_pcie_rx_handle_rb`: en AX200 un RB puede llevar ALIVE y detrás,
 * alineada a 64 B, una MPDU; se cierra con FH_RSCSR_FRAME_INVALID. En AX211
 * el RB lleva un único paquete. */
static void test_rb_varios_paquetes(int gen3)
{
    struct iwl_ax211_priv iwl;
    uint8_t rb[IWL_GEN2_RX_SZ];
    uint8_t frame[256];
    const uint8_t carga[4] = { 0xca, 0xfe, 0x00, 0x01 };
    const uint32_t fin = FH_RSCSR_FRAME_INVALID;
    unsigned flen;
    unsigned n;
    unsigned off2 = FH_RSCSR_FRAME_ALIGN;
    unsigned off3;
    const char *chip = gen3 ? "AX211" : "AX200";
    char label[160];

    priv_init(&iwl, gen3);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    iwl.associated = 1;
    g_data_rx = g_eapol_rx = 0;

    memset(rb, 0xa5, sizeof(rb));
    alive_notif(rb);
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, carga, 4);
    n = iwl_test_rx_packet(rb + off2, gen3, frame, flen, 0);
    off3 = (off2 + n + FH_RSCSR_FRAME_ALIGN - 1u) & ~(FH_RSCSR_FRAME_ALIGN - 1u);
    memcpy(rb + off3, &fin, 4);
    post_completion(&iwl, 1, rb, sizeof(rb));
    drain_rx_gen2(&iwl);
    if (gen3) {
        snprintf(label, sizeof(label),
                 "%s: el RB entrega solo el primer paquete (ALIVE)", chip);
        check(iwl.alive && g_data_rx == 0 && iwl.rx_multi_rb == 0, label);
    } else {
        snprintf(label, sizeof(label),
                 "%s: el RB entrega ALIVE y la MPDU de detrás; para en la marca", chip);
        check(iwl.alive && g_data_rx == 1 && iwl.rx_multi_rb == 1 &&
                  iwl.rx_trunc_drop == 0 && memcmp(g_last_data + 14, carga, 4) == 0,
              label);
    }
}

/* Con el enlace autorizado, cuando la cola no tiene sitio para lo que pueda
 * soltar un MPDU (`IWL_RXQ_RESERVA`), el siguiente se queda en el RB, sin
 * reciclarlo, hasta que la pila recoge tramas. */
static void test_una_trama_ip(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t rb[IWL_GEN2_RX_SZ];
    uint8_t frame[256];
    const uint8_t c1[4] = { 0x11, 0x11, 0x11, 0x11 };
    const uint8_t c2[4] = { 0x22, 0x22, 0x22, 0x22 };
    const uint32_t fin = FH_RSCSR_FRAME_INVALID;
    unsigned flen;
    unsigned n;
    unsigned off2;
    unsigned off3;
    uint16_t wr;

    priv_init(&iwl, 0);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    iwl.associated = 1;
    iwl.authorized = 1;
    g_data_rx = 0;
    wr = iwl.rx_write;
    /* Justo en el umbral: cabe una más y la siguiente ya no. */
    iwl.rxq_head = IWL_RXQ_N - IWL_RXQ_RESERVA;

    memset(rb, 0, sizeof(rb));
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, c1, 4);
    n = iwl_test_rx_packet(rb, 0, frame, flen, 0);
    off2 = (n + FH_RSCSR_FRAME_ALIGN - 1u) & ~(FH_RSCSR_FRAME_ALIGN - 1u);
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, c2, 4);
    n = iwl_test_rx_packet(rb + off2, 0, frame, flen, 0);
    off3 = (off2 + n + FH_RSCSR_FRAME_ALIGN - 1u) & ~(FH_RSCSR_FRAME_ALIGN - 1u);
    memcpy(rb + off3, &fin, 4);
    post_completion(&iwl, 1, rb, sizeof(rb));

    drain_rx_gen2(&iwl);
    check(g_data_rx == 1 && iwl_rxq_count(&iwl) == IWL_RXQ_N - IWL_RXQ_RESERVA + 1 &&
              iwl.rx_hold == 1 && iwl.rx_read == 0 && iwl.rx_write == wr &&
              memcmp(g_last_data + 14, c1, 4) == 0,
          "AX200: con la cola sin reserva no se consume la siguiente ni se recicla el RB");

    iwl.rxq_tail += 1;
    drain_rx_gen2(&iwl);
    check(g_data_rx == 2 && iwl.rx_hold == 0 && iwl.rx_read == 1 &&
              iwl.rx_multi_rb == 1 && memcmp(g_last_data + 14, c2, 4) == 0,
          "AX200: al recoger la trama, el drenaje sigue y recicla el RB");
}

static void test_rx_filtros(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t frame[256];
    uint8_t pkt[512];
    const uint8_t otro_bssid[6] = { 0x06, 0x99, 0x99, 0x99, 0x99, 0x99 };
    const uint8_t bcast[6] = { 0xff, 0xff, 0xff, 0xff, 0xff, 0xff };
    unsigned flen;
    unsigned n;

    priv_init(&iwl, 0);
    iwl.associated = 1;

    g_data_rx = 0;
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, otro_bssid, PEER_MAC, 0, 0, 0);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 0 && iwl.rx_data_drop == 1, "otro BSSID se descarta");

    flen = iwl_test_data_mpdu(frame, 0x0800, PEER_MAC, AP_MAC, PEER_MAC, 0, 0, 0);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 0 && iwl.rx_data_drop == 2,
          "unicast dirigido a otra estación se descarta");

    flen = iwl_test_data_mpdu(frame, 0x0800, bcast, AP_MAC, PEER_MAC, 0, 0, 0);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1, "difusión del propio BSS se entrega");
}

static void test_rx_cifrado(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t frame[256];
    uint8_t pkt[512];
    const uint8_t carga[4] = { 1, 2, 3, 4 };
    uint32_t ok = IWL_RX_MPDU_STATUS_SEC_CCM | IWL_RX_MPDU_STATUS_DECRYPTED |
                  IWL_RX_MPDU_STATUS_MIC_OK;
    unsigned flen;
    unsigned n;

    priv_init(&iwl, 0);
    iwl.associated = 1;
    iwl.keys_installed = 1;

    g_data_rx = 0;
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 1, carga, 4);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, ok);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1 && g_last_data_len == 14 + 4 &&
              memcmp(g_last_data + 14, carga, 4) == 0,
          "CCMP descifrada: se salta la cabecera de 8 B y sale la carga");

    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 1, carga, 4);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, ok & ~IWL_RX_MPDU_STATUS_MIC_OK);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1, "MIC en falso: la trama no llega a la pila");

    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, carga, 4);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1, "con claves puestas, datos en claro se descartan");

    /* Sin claves todavía (el 4-way en curso) sí se acepta lo no protegido. */
    iwl.keys_installed = 0;
    flen = iwl_test_data_mpdu(frame, 0x0800, STA_MAC, AP_MAC, PEER_MAC, 0, carga, 4);
    n = iwl_test_rx_packet(pkt, 0, frame, flen, 0);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 2, "antes de instalar claves el 4-way puede pasar");
}

static void test_hdrlen(void)
{
    check(iwl_80211_hdrlen(0x0808) == 24, "cabecera de datos simple: 24 B");
    check(iwl_80211_hdrlen(0x0088) == 26, "datos QoS: 26 B");
    check(iwl_80211_hdrlen(0x8088) == 30, "datos QoS con HT Control: 30 B");
    check(iwl_80211_hdrlen(0x0308) == 30, "cuatro direcciones: 30 B");
}

/* --- TX ---------------------------------------------------------------- */

static void test_tx_conversion(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t eth[IWL_MAX_ETH_FRAME];
    uint8_t out[IWL_MAX_ETH_FRAME + 32];
    int n;
    unsigned i;

    priv_init(&iwl, 0);
    memcpy(eth, PEER_MAC, 6);
    memcpy(eth + 6, STA_MAC, 6);
    eth[12] = 0x08;
    eth[13] = 0x06;
    for (i = 14; i < IWL_MAX_ETH_FRAME; i++)
        eth[i] = (uint8_t)i;

    n = iwl_mvm_eth_to_80211(&iwl, eth, 60, out, (int)sizeof(out));
    check(n == 60 + 18, "802.3 → 802.11: +24 de cabecera y +8 de SNAP, −14 de Ethernet");
    check(out[0] == 0x08 && out[1] == 0x01, "ToDS, no FromDS");
    check(memcmp(out + 4, AP_MAC, 6) == 0, "addr1 = BSSID");
    check(memcmp(out + 10, STA_MAC, 6) == 0, "addr2 = estación");
    check(memcmp(out + 16, PEER_MAC, 6) == 0,
          "addr3 = destino Ethernet real, no el BSSID");
    check(out[24] == 0xaa && out[25] == 0xaa && out[26] == 0x03 &&
              out[30] == 0x08 && out[31] == 0x06,
          "LLC/SNAP con el ethertype original");
    check(memcmp(out + 32, eth + 14, 46) == 0, "carga sin la cabecera 802.3");

    n = iwl_mvm_eth_to_80211(&iwl, eth, IWL_MAX_ETH_FRAME, out, (int)sizeof(out));
    check(n == (int)IWL_MAX_ETH_FRAME + 18, "una trama de MTU completo cabe");
    check(iwl_mvm_eth_to_80211(&iwl, eth, 13, out, (int)sizeof(out)) < 0,
          "menos de 14 B no es una trama Ethernet");
    check(iwl_mvm_eth_to_80211(&iwl, eth, 200, out, 64) < 0,
          "si no cabe en el destino, se rechaza");
}

static void test_tx_ring(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t payload[64];
    unsigned enviados = 0;
    unsigned i;

    priv_init(&iwl, 0);
    iwl.alive = 1;
    iwl.mgmt_txq_ready = 1;
    iwl.mgmt_txq_id = 5;
    memset(payload, 0, sizeof(payload));

    check(iwl_trans_tx_space(&iwl) == IWL_MGMT_QUEUE_SIZE - 1u,
          "cola TX vacía: N-1 huecos");
    for (i = 0; i < IWL_MGMT_QUEUE_SIZE; i++)
        if (iwl_trans_tx(&iwl, 5, payload, sizeof(payload)) == 0)
            enviados++;
    check(enviados == IWL_MGMT_QUEUE_SIZE - 1u && iwl.tx_full_drop == 1,
          "sin respuestas del FW la cola se llena y deja de aceptar");

    /* La respuesta del firmware libera hasta ese índice. */
    iwl_trans_tx_reclaim(&iwl, (uint16_t)(QUEUE_TO_SEQ(5) | INDEX_TO_SEQ(0)));
    check(iwl_trans_tx_space(&iwl) == 1, "una respuesta libera un hueco");
    check(iwl_trans_tx(&iwl, 5, payload, sizeof(payload)) == 0,
          "con hueco libre vuelve a aceptar");

    /* Una respuesta repetida no puede devolver TFDs en vuelo. */
    iwl_trans_tx_reclaim(&iwl, (uint16_t)(QUEUE_TO_SEQ(5) | INDEX_TO_SEQ(0)));
    check(iwl_trans_tx_space(&iwl) == 0, "respuesta repetida no retrocede el consumidor");
}

static void test_tx_eapol_cmd(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t eth[128];
    const struct iwl_tx_cmd_gen2 *cmd;
    uint32_t tx_flags;
    unsigned i;

    priv_init(&iwl, 0);
    iwl.alive = 1;
    iwl.associated = 1;
    iwl.data_txq_ready = 1;
    iwl.data_txq_id = 6;
    iwl.mgmt_txq_ready = 1;
    iwl.mgmt_txq_id = 5;
    memcpy(eth, PEER_MAC, 6);
    memcpy(eth + 6, STA_MAC, 6);
    eth[12] = 0x88;
    eth[13] = 0x8e;
    for (i = 14; i < 100; i++)
        eth[i] = (uint8_t)i;

    check(iwl_mvm_tx_8023(&iwl, eth, 100) == 0, "EAPOL TX en cola data qid=6");
    check(iwl.data_txq_write == 1, "EAPOL usa cola data, no mgmt");
    cmd = (const struct iwl_tx_cmd_gen2 *)((const uint8_t *)iwl.data_body_cpu +
                                           sizeof(struct iwl_cmd_header));
    tx_flags = cmd->flags;
    check((tx_flags & IWL_TX_FLAGS_CMD_RATE) != 0,
          "EAPOL TX CMD_RATE (sin LQ/rate scale)");
    check((tx_flags & IWL_TX_FLAGS_ENCRYPT_DIS) != 0 &&
              (tx_flags & IWL_TX_FLAGS_HIGH_PRI) != 0,
          "EAPOL TX ENCRYPT_DIS|HIGH_PRI antes del 4-way");
    check(cmd->offload_assist == (uint16_t)((24u / 2u) << TX_CMD_OFFLD_MH_SIZE),
          "EAPOL TX offload_assist MH_SIZE=0x0c00");

    /* Tramas consecutivas: seq_ctrl 0x0000, 0x0010, 0x0020 (fragmento 0). */
    {
        uint16_t seqs[3];
        unsigned k;

        check(iwl_mvm_tx_8023(&iwl, eth, 100) == 0 &&
                  iwl_mvm_tx_8023(&iwl, eth, 100) == 0,
              "otras dos tramas de datos aceptadas");
        for (k = 0; k < 3; k++) {
            const uint8_t *hdr80211 = (const uint8_t *)iwl.data_body_cpu +
                                      k * IWL_MGMT_TX_SLOT_SIZE +
                                      sizeof(struct iwl_cmd_header) +
                                      sizeof(struct iwl_tx_cmd_gen2);

            seqs[k] = (uint16_t)(hdr80211[22] | (hdr80211[23] << 8));
        }
        check(seqs[0] == 0x0000 && seqs[1] == 0x0010 && seqs[2] == 0x0020,
              "datos no QoS: seq_ctrl crece de 0x10 en 0x10 por trama");
    }
}

/* --- 802.11n: QoS Data, relleno, duplicados y Block Ack ---------------- */

/* MPDU QoS Data FromDS protegida, con el relleno de 2 B que el firmware mete
 * tras cabecera+IV cuando la cabecera mide 26 B. */
static unsigned qos_mpdu(uint8_t *f, uint16_t seq, int retry, int pad,
                         const uint8_t *carga, unsigned n)
{
    unsigned off = 26;

    memset(f, 0, 26);
    f[0] = 0x88;
    f[1] = 0x42 | (retry ? 0x08 : 0);
    memcpy(f + 4, STA_MAC, 6);
    memcpy(f + 10, AP_MAC, 6);
    memcpy(f + 16, PEER_MAC, 6);
    f[22] = (uint8_t)(seq & 0xff);
    f[23] = (uint8_t)(seq >> 8);
    memset(f + off, 0, 8);
    off += 8;
    if (pad) {
        f[off++] = 0xee;
        f[off++] = 0xee;
    }
    memcpy(f + off, "\xaa\xaa\x03\x00\x00\x00\x08\x00", 8);
    off += 8;
    memcpy(f + off, carga, n);
    return off + n;
}

static unsigned qos_pkt(uint8_t *pkt, const uint8_t *f, unsigned flen, int pad,
                        uint32_t reorder)
{
    uint32_t ok = IWL_RX_MPDU_STATUS_SEC_CCM | IWL_RX_MPDU_STATUS_DECRYPTED |
                  IWL_RX_MPDU_STATUS_MIC_OK;
    unsigned n = iwl_test_rx_packet(pkt, 0, f, flen, ok);

    if (pad)
        pkt[8 + 3] |= IWL_RX_MPDU_MFLG2_PAD;
    memcpy(pkt + 8 + 16, &reorder, 4);
    return n;
}

static void test_80211n(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t eth[128];
    uint8_t out[IWL_MAX_ETH_FRAME + 32];
    uint8_t frame[256];
    uint8_t pkt[512];
    const uint8_t carga[6] = { 9, 8, 7, 6, 5, 4 };
    const uint32_t sin_ba = (uint32_t)IWL_RX_REORDER_DATA_INVALID_BAID << 24;
    unsigned flen;
    unsigned n;
    unsigned i;

    /* TX: QoS Data TID 0 con cabecera de 26 B. */
    priv_init(&iwl, 0);
    iwl.qos = 1;
    memcpy(eth, PEER_MAC, 6);
    memcpy(eth + 6, STA_MAC, 6);
    eth[12] = 0x08;
    eth[13] = 0x00;
    for (i = 14; i < sizeof(eth); i++)
        eth[i] = (uint8_t)i;
    n = (unsigned)iwl_mvm_eth_to_80211(&iwl, eth, 60, out, (int)sizeof(out));
    check(n == 60 + 20 && out[0] == 0x88 && out[1] == 0x01 &&
              out[24] == 0 && out[25] == 0 && out[26] == 0xaa && out[33] == 0x00,
          "QoS: QoS Data TID 0, cabecera de 26 B y SNAP detrás");

    /* TX CMD: relleno de 2 B, bit PAD, tasa del TLC salvo EAPOL. */
    iwl.alive = 1;
    iwl.associated = 1;
    iwl.tlc_ok = 1;
    iwl.data_txq_ready = 1;
    iwl.data_txq_id = 6;
    check(iwl_mvm_tx_8023(&iwl, eth, 100) == 0 && iwl_mvm_tx_8023(&iwl, eth, 100) == 0,
          "QoS: dos tramas IP aceptadas");
    {
        const struct iwl_tx_cmd_gen2 *cmd =
            (const struct iwl_tx_cmd_gen2 *)((const uint8_t *)iwl.data_body_cpu +
                                             sizeof(struct iwl_cmd_header));
        const uint8_t *h = (const uint8_t *)cmd + sizeof(*cmd);
        const uint8_t *h2 = h + IWL_MGMT_TX_SLOT_SIZE;

        check(cmd->offload_assist == (uint16_t)((13u << TX_CMD_OFFLD_MH_SIZE) |
                                                (1u << TX_CMD_OFFLD_PAD)),
              "QoS: offload_assist MH_SIZE=13 y PAD");
        check(cmd->len == 100 + 20, "QoS: len sin el relleno");
        check(h[26] == 0 && h[27] == 0 && h[28] == 0xaa && h[29] == 0xaa,
              "QoS: 2 B de relleno entre la cabecera y el SNAP");
        check((cmd->flags & IWL_TX_FLAGS_CMD_RATE) == 0,
              "con TLC, los datos IP no fijan la tasa");
        check(h[22] == 0x00 && h2[22] == 0x10 && iwl.tx_seq_ctrl == 0,
              "QoS: seq_ctrl propio del TID 0");
    }
    eth[12] = 0x88;
    eth[13] = 0x8e;
    check(iwl_mvm_tx_8023(&iwl, eth, 100) == 0, "QoS: EAPOL aceptado");
    {
        const struct iwl_tx_cmd_gen2 *cmd =
            (const struct iwl_tx_cmd_gen2 *)((const uint8_t *)iwl.data_body_cpu +
                                             2u * IWL_MGMT_TX_SLOT_SIZE +
                                             sizeof(struct iwl_cmd_header));

        check((cmd->flags & IWL_TX_FLAGS_CMD_RATE) != 0,
              "EAPOL sigue a tasa fija aunque haya TLC");
    }

    /* RX: relleno tras cabecera+IV. */
    priv_init(&iwl, 0);
    iwl.associated = 1;
    iwl.keys_installed = 1;
    g_data_rx = 0;
    flen = qos_mpdu(frame, 0x0010, 0, 1, carga, 6);
    n = qos_pkt(pkt, frame, flen, 1, sin_ba);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1 && g_last_data_len == 14 + 6 &&
              g_last_data[12] == 0x08 && g_last_data[13] == 0x00 &&
              memcmp(g_last_data + 14, carga, 6) == 0,
          "RX QoS con MFLG2_PAD: se saltan los 2 B de relleno");

    /* Duplicados: el reintento del mismo seq se tira; otro seq no. */
    flen = qos_mpdu(frame, 0x0010, 1, 1, carga, 6);
    n = qos_pkt(pkt, frame, flen, 1, sin_ba);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 1 && iwl.rx_dup_drop == 1, "reintento con el mismo seq: duplicado");
    flen = qos_mpdu(frame, 0x0020, 1, 1, carga, 6);
    n = qos_pkt(pkt, frame, flen, 1, sin_ba);
    handle_gen2_rx(&iwl, pkt, n);
    check(g_data_rx == 2, "reintento de un seq nuevo: se entrega");

}

extern unsigned long long iwl_test_now_ns;

/* Primer byte de carga de la trama `k` de la cola (k = 0 la más antigua). */
static int rxq_byte(const struct iwl_ax211_priv *iwl, unsigned k)
{
    if (k >= iwl_rxq_count(iwl))
        return -1;
    return iwl->rxq[(iwl->rxq_tail + k) % IWL_RXQ_N][14];
}

static void ba_mpdu(struct iwl_ax211_priv *iwl, uint16_t sn, uint16_t nssn, int old)
{
    uint8_t frame[256];
    uint8_t pkt[512];
    uint8_t carga[6] = { 0, 1, 2, 3, 4, 5 };
    unsigned flen;
    unsigned n;

    carga[0] = (uint8_t)sn;
    /* seq_ctrl distinto por trama para que no salte el detector de duplicados */
    flen = qos_mpdu(frame, (uint16_t)(sn << 4), 0, 1, carga, 6);
    n = qos_pkt(pkt, frame, flen, 1,
                (3u << 24) | ((uint32_t)sn << 12) | nssn |
                    (old ? IWL_RX_MPDU_REORDER_BA_OLD_SN : 0));
    handle_gen2_rx(iwl, pkt, n);
}

static void test_reorden(void)
{
    struct iwl_ax211_priv *iwl = calloc(1, sizeof(*iwl));
    struct iwl_ba_rx *b;
    uint8_t notif[16];
    uint8_t resp[4];

    priv_init(iwl, 0);
    iwl->associated = 1;
    iwl->authorized = 1;
    iwl->keys_installed = 1;
    b = &iwl->ba_rx[0];
    iwl_mvm_reorder_init(b, 0, 100, 64);
    b->used = 1;
    b->active = 1;
    b->baid = 3;
    iwl_test_now_ns = 1000000000ull;

    ba_mpdu(iwl, 100, 101, 0);
    check(iwl_rxq_count(iwl) == 1 && rxq_byte(iwl, 0) == 100,
          "reorden: SN en la cabeza sale directo");
    ba_mpdu(iwl, 102, 101, 0);
    ba_mpdu(iwl, 103, 101, 0);
    check(iwl_rxq_count(iwl) == 1 && b->num_stored == 2,
          "reorden: con el 101 sin llegar, 102 y 103 se guardan");
    ba_mpdu(iwl, 101, 104, 0);
    check(iwl_rxq_count(iwl) == 4 && rxq_byte(iwl, 1) == 101 && rxq_byte(iwl, 2) == 102 &&
              rxq_byte(iwl, 3) == 103 && b->num_stored == 0 && b->head_sn == 104,
          "reorden: al llegar el 101 salen 101, 102, 103 en orden");
    ba_mpdu(iwl, 102, 104, 0);
    check(iwl_rxq_count(iwl) == 4 && iwl->rx_oldsn_drop == 1,
          "reorden: una retransmisión ya entregada se tira");

    /* Hueco que nunca se rellena: sale por tiempo. */
    ba_mpdu(iwl, 105, 104, 0);
    check(iwl_rxq_count(iwl) == 4 && b->num_stored == 1, "reorden: 105 espera al 104");
    iwl_test_now_ns += 50ull * 1000000ull;
    iwl_mvm_reorder_timeout(iwl, iwl_test_now_ns, iwl_trans_deliver_eth);
    check(iwl_rxq_count(iwl) == 4, "reorden: a los 50 ms todavía espera");
    iwl_test_now_ns += 60ull * 1000000ull;
    iwl_mvm_reorder_timeout(iwl, iwl_test_now_ns, iwl_trans_deliver_eth);
    check(iwl_rxq_count(iwl) == 5 && rxq_byte(iwl, 4) == 105 && b->head_sn == 106 &&
              iwl->ba_timeout_rel == 1,
          "reorden: pasados 100 ms se salta el hueco");

    /* FRAME_RELEASE del firmware. */
    ba_mpdu(iwl, 108, 106, 0);
    memset(notif, 0, sizeof(notif));
    notif[0] = 4 + 4;
    notif[4] = FRAME_RELEASE;
    notif[5] = LEGACY_GROUP;
    notif[8] = 3;      /* baid */
    notif[10] = 109;   /* nssn */
    handle_gen2_rx(iwl, notif, 12);
    check(iwl_rxq_count(iwl) == 6 && rxq_byte(iwl, 5) == 108 && b->head_sn == 109,
          "reorden: FRAME_RELEASE suelta hasta su NSSN");

    /* Vuelta del SN de 12 bits. */
    iwl_mvm_reorder_init(b, 0, 4094, 64);
    iwl->rxq_tail = iwl->rxq_head;
    ba_mpdu(iwl, 4094, 4094, 0);
    ba_mpdu(iwl, 0, 4095, 0);
    ba_mpdu(iwl, 4095, 1, 0);
    check(iwl_rxq_count(iwl) == 3 && rxq_byte(iwl, 0) == (4094 & 0xff) &&
              rxq_byte(iwl, 1) == (4095 & 0xff) && rxq_byte(iwl, 2) == 0 && b->head_sn == 1,
          "reorden: el SN da la vuelta a 0 sin desordenar");

    /* BAID desconocido: pasa tal cual, sin buffer. */
    b->active = 0;
    iwl->rxq_tail = iwl->rxq_head;
    ba_mpdu(iwl, 50, 40, 0);
    check(iwl_rxq_count(iwl) == 1, "reorden: sin sesión activa la MPDU pasa directa");

    /* Respuesta asíncrona del alta: ADD_STA con BAID válido, fallo y bajas. */
    iwl->ba_cmd_state = IWL_BA_CMD_WAIT;
    iwl->ba_cmd_skip = 1;
    resp[0] = ADD_STA_SUCCESS;
    resp[1] = 0x80 | 5;
    resp[2] = 0;
    resp[3] = 0;
    iwl_mvm_ba_cmd_resp(iwl, LEGACY_GROUP, ADD_STA, resp, 4);
    check(iwl->ba_cmd_state == IWL_BA_CMD_WAIT && iwl->ba_cmd_skip == 0,
          "BA: la respuesta de una baja anterior se descuenta");
    iwl_mvm_ba_cmd_resp(iwl, LEGACY_GROUP, ADD_STA, resp, 4);
    check(iwl->ba_cmd_state == IWL_BA_CMD_DONE && iwl->ba_cmd_baid == 5,
          "BA: ADD_STA con BAID válido da el BAID");
    iwl->ba_cmd_state = IWL_BA_CMD_WAIT;
    resp[0] = 0x4;
    resp[1] = 0;
    iwl_mvm_ba_cmd_resp(iwl, LEGACY_GROUP, ADD_STA, resp, 4);
    check(iwl->ba_cmd_state == IWL_BA_CMD_DONE && iwl->ba_cmd_baid < 0,
          "BA: IMMEDIATE_BA_FAILURE es un no");
    iwl->ba_cmd_state = IWL_BA_CMD_WAIT;
    resp[0] = 7;
    iwl_mvm_ba_cmd_resp(iwl, DATA_PATH_GROUP, RX_BAID_ALLOCATION_CONFIG_CMD, resp, 4);
    check(iwl->ba_cmd_state == IWL_BA_CMD_DONE && iwl->ba_cmd_baid == 7,
          "BA: RX_BAID_ALLOCATION_CONFIG_CMD devuelve el BAID");
    free(iwl);
}

static void test_closed_rb_wrap(void)
{
    struct iwl_ax211_priv iwl;
    uint8_t body[16];
    unsigned n = alive_notif(body);
    uint16_t wr;

    priv_init(&iwl, 0);
    if (iwl_alloc_queues(&iwl) != 0)
        exit(2);
    post_completion(&iwl, 2, body, n);
    drain_rx_gen2(&iwl);
    check(iwl.alive && iwl.rx_read == 1, "pre: un ALIVE avanza rx_read");

    /* Firmware escribió N (=32) en vez de 0 al dar la vuelta. Linux rx.c:1517. */
    iwl.alive = 0;
    wr = iwl.rx_write;
    iwl.rx_read = 0;
    iwl.rb_stts[0] = IWL_GEN2_RX_N;
    drain_rx_gen2(&iwl);
    check(!iwl.alive && iwl.rx_read == 0 && iwl.rx_write == wr,
          "AX200: closed_rb=32 no re-procesa VID ya consumido");

    iwl.rb_stts[0] = (uint16_t)(2u * IWL_GEN2_RX_N);
    drain_rx_gen2(&iwl);
    check(!iwl.alive && iwl.rx_read == 0,
          "AX200: closed_rb=64 no re-procesa VID ya consumido");

    post_completion(&iwl, 3, body, n);
    iwl.rb_stts[0] = (uint16_t)(IWL_GEN2_RX_N + 1);
    drain_rx_gen2(&iwl);
    check(iwl.alive && iwl.rx_read == 1,
          "AX200: closed_rb=33 entrega el RB nuevo y para");
}

int main(void)
{
    test_free_bd();
    test_completion_desc();
    test_vid_invalido();
    test_closed_rb_wrap();
    test_rx_datapath(0);
    test_rx_datapath(1);
    test_rb_varios_paquetes(0);
    test_rb_varios_paquetes(1);
    test_una_trama_ip();
    test_rx_filtros();
    test_rx_cifrado();
    test_hdrlen();
    test_tx_conversion();
    test_tx_ring();
    test_tx_eapol_cmd();
    test_80211n();
    test_reorden();
    puts(fails ? "contratos de formato: FALLOS" :
                 "contratos de formato y conversión OK (no acredita hardware)");
    return fails ? 1 : 0;
}
