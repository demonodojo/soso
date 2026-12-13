#include "raw.h"
static volatile long private_data=17;
int test_main(void){
    long parent=sc(39,0,0,0,0,0,0);
    int status=0;
    long child=sc(57,0,0,0,0,0,0);
    CHECK(child>=0);
    if(!child){
        CHECK(sc(110,0,0,0,0,0,0)==parent);
        CHECK(private_data==17);
        private_data=42;
        return 7;
    }
    CHECK(sc(61,child,(long)&status,0,0,0,0)==child);
    CHECK(status==(7<<8) && private_data==17);
    CHECK(sc(61,child,(long)&status,1,0,0,0)==-10);
    child=sc(56,17,0,0,0,0,0);
    CHECK(child>=0);
    if(!child)return 9;
    CHECK(sc(61,-1,(long)&status,0,0,0,0)==child);
    CHECK(status==(9<<8));
    SAY("L9_FORK_OK\n");
    return 0;
}
