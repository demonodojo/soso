/* ABI C de hilos de sal-runtime (issue #94). Códigos de salida: qué falló. */
#include <stddef.h>
#include <stdint.h>

int64_t sal_os_thread_spawn(void (*entry)(void *), void *arg, size_t stack);
int sal_os_thread_join(int64_t handle);
int sal_os_futex_wait(const uint32_t *addr, uint32_t expected);
int sal_os_futex_wake(const uint32_t *addr, uint32_t n);
void *sal_os_tls_get(void);
void sal_os_tls_set(void *);
size_t sal_os_fwrite(const void *, size_t, size_t, void *);
extern void *sal_os_stdout;

enum { HILOS = 4 };
static uint32_t puerta;
static int resultado[HILOS];

static void trabajo(void *arg) {
    int *mio = arg;
    if (sal_os_tls_get() != NULL) return;
    sal_os_tls_set(mio);
    /* Todos con la ranura puesta antes de que ninguno la relea. */
    while (__atomic_load_n(&puerta, __ATOMIC_ACQUIRE) == 0)
        sal_os_futex_wait(&puerta, 0);
    volatile char grande[1024 * 1024]; /* no cabe en la pila por defecto */
    for (size_t i = 0; i < sizeof grande; i += 4096) grande[i] = 1;
    if (sal_os_tls_get() == mio) *mio = 1 + grande[0];
}

int64_t main(int64_t argc, const char *const *argv) {
    (void)argc; (void)argv;
    int64_t h[HILOS];
    sal_os_tls_set(&puerta);
    for (int i = 0; i < HILOS; i++) {
        h[i] = sal_os_thread_spawn(trabajo, &resultado[i], 2 * 1024 * 1024);
        if (h[i] <= 0) return 10;
    }
    __atomic_store_n(&puerta, 1, __ATOMIC_RELEASE);
    if (sal_os_futex_wake(&puerta, HILOS) < 0) return 11;
    for (int i = 0; i < HILOS; i++)
        if (sal_os_thread_join(h[i]) != 0) return 12;
    for (int i = 0; i < HILOS; i++)
        if (resultado[i] != 2) return 13;
    if (sal_os_tls_get() != &puerta) return 14;
    if (sal_os_thread_spawn(trabajo, NULL, (size_t)1 << 46) >= 0) return 15;
    if (sal_os_thread_join(0) >= 0) return 16;
    static const char ok[] = "hilos correctos\n";
    sal_os_fwrite(ok, 1, sizeof ok - 1, sal_os_stdout);
    return 0;
}
