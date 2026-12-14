#include "raw.h"
static volatile long received;
static volatile long inside;
static void handle(long sig){
    u64 mask=0;
    received=sig;
    if(sc(14,0,0,(long)&mask,8,0,0)==0)inside=mask;
}
extern void restorer(void);
__asm__(".global restorer\nrestorer:\n mov $15,%eax\n syscall\n ud2\n");
struct action {u64 handler,flags,restorer,mask;};
int test_main(void){
    struct action a={(u64)handle,0x04000000,(u64)restorer,1UL<<11},old={0};
    long pid=sc(39,0,0,0,0,0,0);
    CHECK(sc(13,10,(long)&a,(long)&old,8,0,0)==0);
    CHECK(old.handler==0);
    CHECK(sc(62,pid,10,0,0,0,0)==0);
    CHECK(received==10 && inside==((1UL<<9)|(1UL<<11)));
    u64 mask=99;
    CHECK(sc(14,0,0,(long)&mask,8,0,0)==0 && mask==0);
    CHECK(sc(13,10,0,(long)&old,8,0,0)==0);
    CHECK(old.handler==(u64)handle && old.restorer==(u64)restorer && old.mask==a.mask);
    a.handler=1;a.flags=0;a.restorer=0;
    CHECK(sc(13,10,(long)&a,0,8,0,0)==0);
    received=0;
    CHECK(sc(62,pid,10,0,0,0,0)==0 && received==0);
    SAY("L10_HANDLER_OK\n");
    return 0;
}
