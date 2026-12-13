#include "raw.h"
static int same(const char *a,const char *b){while(*a&&*b&&*a==*b){a++;b++;}return *a==*b;}
int test_main(void){
    char buf[512];
    long fd=sc(2,(long)"/dev",0x10000,0,0,0,0);
    CHECK(fd>=0);
    CHECK(sc(217,fd,(long)buf,8,0,0,0)==-22);
    long n=sc(217,fd,(long)buf,sizeof(buf),0,0,0);
    CHECK(n>0);
    int seen=0;
    for(long i=0;i<n;){
        unsigned short reclen=(unsigned char)buf[i+16]|((unsigned char)buf[i+17]<<8);
        CHECK(reclen>=24 && !(reclen&7) && i+reclen<=n);
        if(same(buf+i+19,"urandom")){CHECK(buf[i+18]==2);seen=1;}
        i+=reclen;
    }
    CHECK(seen && sc(217,fd,(long)buf,sizeof(buf),0,0,0)==0);
    CHECK(sc(3,fd,0,0,0,0,0)==0);
    fd=sc(2,(long)"/dev/urandom",0,0,0,0,0);
    CHECK(fd>=0 && sc(0,fd,(long)buf,32,0,0,0)==32);
    CHECK(sc(3,fd,0,0,0,0,0)==0);
    fd=sc(2,(long)"/proc/self/comm",0,0,0,0,0);
    CHECK(fd>=0 && sc(0,fd,(long)buf,sizeof(buf),0,0,0)>0);
    CHECK(sc(3,fd,0,0,0,0,0)==0);
    fd=sc(2,(long)"/proc/self",0x10000,0,0,0,0);
    CHECK(fd>=0 && sc(217,fd,(long)buf,sizeof(buf),0,0,0)>0);
    CHECK(sc(3,fd,0,0,0,0,0)==0);
    CHECK(sc(2,(long)"/proc/self/environ",1,0,0,0,0)==-13);
    SAY("L11_PROC_DEV_OK\n");
    return 0;
}
