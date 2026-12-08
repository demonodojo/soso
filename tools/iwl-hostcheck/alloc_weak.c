#include <stdlib.h>
#include <stddef.h>

__attribute__((weak)) void *lx_kmalloc(size_t size, unsigned flags)
{
    (void)flags;
    return malloc(size);
}

__attribute__((weak)) void lx_kfree(void *ptr)
{
    free(ptr);
}

struct iwl_ax211_priv;
__attribute__((weak)) int iwl_mvm_calibrate_8000(struct iwl_ax211_priv *iwl)
{ (void)iwl; return -1; }
__attribute__((weak)) int iwl_mvm_phy_db_apply_8000(struct iwl_ax211_priv *iwl)
{ (void)iwl; return -1; }
__attribute__((weak)) int iwl_mvm_nvm_read_8000(struct iwl_ax211_priv *iwl)
{ (void)iwl; return -1; }
__attribute__((weak)) unsigned iwl_trans_8000_read_prph(struct iwl_ax211_priv *iwl, unsigned addr)
{ (void)iwl; (void)addr; return ~0u; }
__attribute__((weak)) void iwl_phy_db_clear(struct iwl_ax211_priv *iwl)
{ (void)iwl; }
__attribute__((weak)) int iwl_phy_db_send(struct iwl_ax211_priv *iwl)
{ (void)iwl; return -1; }
__attribute__((weak)) int iwl_phy_db_valid(const struct iwl_ax211_priv *iwl)
{ (void)iwl; return 1; }

/* Reloj de los bancos: lo que valga `iwl_test_now_ns` (los tests del buffer de
 * reordenación lo mueven a mano). */
unsigned long long iwl_test_now_ns;
__attribute__((weak)) unsigned long long lx_ktime_get_ns(void)
{
    return iwl_test_now_ns;
}

/* 802.11n: para los bancos que enlazan iwl_trans.c o iwl_mvm_assoc.c sin el
 * resto del camino de datos. */
struct iwl_ba_rx;
typedef void (*iwl_rx_deliver_fn_w)(struct iwl_ax211_priv *, const unsigned char *, int);
__attribute__((weak)) void iwl_trans_deliver_eth(struct iwl_ax211_priv *iwl,
                                                 const unsigned char *eth, int len)
{ (void)iwl; (void)eth; (void)len; }
__attribute__((weak)) struct iwl_ba_rx *iwl_mvm_ba_by_baid(struct iwl_ax211_priv *iwl,
                                                          unsigned char baid)
{ (void)iwl; (void)baid; return NULL; }
__attribute__((weak)) void iwl_mvm_ba_cmd_resp(struct iwl_ax211_priv *iwl, unsigned char g,
                                               unsigned char c, const unsigned char *d, int l)
{ (void)iwl; (void)g; (void)c; (void)d; (void)l; }
__attribute__((weak)) void iwl_mvm_reorder_release(struct iwl_ax211_priv *iwl,
                                                   struct iwl_ba_rx *b, unsigned short nssn,
                                                   iwl_rx_deliver_fn_w f)
{ (void)iwl; (void)b; (void)nssn; (void)f; }
__attribute__((weak)) void iwl_mvm_reorder_timeout(struct iwl_ax211_priv *iwl,
                                                   unsigned long long now, iwl_rx_deliver_fn_w f)
{ (void)iwl; (void)now; (void)f; }
__attribute__((weak)) int iwl_mvm_reorder_rx(struct iwl_ax211_priv *iwl, struct iwl_ba_rx *b,
                                             unsigned short sn, unsigned short nssn, int old,
                                             const unsigned char *eth, int len,
                                             unsigned long long now, iwl_rx_deliver_fn_w f)
{ (void)iwl; (void)b; (void)sn; (void)nssn; (void)old; (void)eth; (void)len; (void)now; (void)f; return 0; }
__attribute__((weak)) void iwl_mvm_reorder_flush(struct iwl_ax211_priv *iwl,
                                                 struct iwl_ba_rx *b, iwl_rx_deliver_fn_w f)
{ (void)iwl; (void)b; (void)f; }
__attribute__((weak)) void iwl_mvm_reorder_init(struct iwl_ba_rx *b, unsigned char tid,
                                                unsigned short ssn, unsigned short win)
{ (void)b; (void)tid; (void)ssn; (void)win; }
