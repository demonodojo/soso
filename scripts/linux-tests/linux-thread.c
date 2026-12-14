#include "raw.h"
static volatile int child_tid,parent_tid,done;
static long pid;
static u64 tls_area[16] __attribute__((aligned(16)));
int child_main(void){
    u64 fs=0;
    if(sc(39,0,0,0,0,0,0)!=pid || sc(186,0,0,0,0,0,0)!=child_tid)return 1;
    if(sc(158,0x1003,(long)&fs,0,0,0,0)!=0 || fs!=(u64)tls_area)return 2;
    done=1;
    return 0;
}
extern long spawn_thread(long flags,long stack,long ptid,long ctid,long tls);
__asm__(".global spawn_thread\nspawn_thread:\n mov %rcx,%r10\n mov $56,%eax\n syscall\n test %rax,%rax\n jnz 1f\n xor %ebp,%ebp\n call child_main\n mov %eax,%edi\n mov $60,%eax\n syscall\n ud2\n1: ret\n");
int test_main(void){
    pid=sc(39,0,0,0,0,0,0);
    long stack=sc(9,0,65536,3,0x22,-1,0);
    CHECK(stack>0);
    long flags=0x100|0x400|0x800|0x10000|0x80000|0x100000|0x200000|0x1000000;
    long tid=spawn_thread(flags,stack+65536,(long)&parent_tid,(long)&child_tid,(long)tls_area);
    CHECK(tid>0 && tid!=pid && parent_tid==tid);
    while(child_tid){
        int value=child_tid;
        if(!value)break;
        long r=sc(202,(long)&child_tid,128,value,0,0,0);
        CHECK(r==0 || r==-11);
    }
    CHECK(done==1);
    CHECK(sc(11,stack,65536,0,0,0,0)==0);
    SAY("L9_THREAD_OK\n");
    return 0;
}
