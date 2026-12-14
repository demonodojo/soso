#include "raw.h"
int test_main(void){
    const long base=0x1000000000L;
    volatile unsigned char *p=(void*)base;
    CHECK(sc(9,base,12288,3,0x100022,-1,0)==base);
    p[0]=7;p[4096]=8;p[8192]=9;
    CHECK(sc(9,base+4096,4096,3,0x32,-1,0)==base+4096);
    CHECK(p[0]==7 && p[4096]==0 && p[8192]==9);
    p[4096]=42;
    CHECK(sc(9,base+4096,4096,3,0x100022,-1,0)==-17);
    CHECK(p[4096]==42);
    CHECK(sc(9,base+1,4096,3,0x32,-1,0)==-22);
    CHECK(p[0]==7);
    CHECK(sc(11,base,12288,0,0,0,0)==0);
    SAY("L7_FIXED_OK\n");
    return 0;
}
