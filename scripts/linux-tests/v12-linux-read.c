/* Standalone Linux x86-64 ABI regression, no libc. */
typedef unsigned long U;
typedef long I;
static I sc(I nr, I a, I b, I c, I d, I e, I f) {
    register I r10 __asm__("r10") = d;
    register I r8 __asm__("r8") = e;
    register I r9 __asm__("r9") = f;
    I ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(nr),"D"(a),"S"(b),"d"(c),
        "r"(r10),"r"(r8),"r"(r9) : "rcx","r11","memory");
    return ret;
}
static void finish(I code) { sc(60,code,0,0,0,0,0); for (;;) {} }
static I open_ro(const char *p, I flags) { return sc(257,-100,(I)p,flags,0,0,0); }
static int same(const volatile char *a, const char *b, U n) {
    for (U i=0;i<n;i++) if (a[i]!=b[i]) return 0;
    return 1;
}
void _start(void) {
    char buf[16]; unsigned char stat[144];
    /* Legacy stdio duplication must preserve per-slot CLOEXEC semantics. */
    I saved=sc(72,1,1030,10,0,0,0);
    if (saved<10 || sc(72,saved,1,0,0,0,0)!=1) finish(19);
    I plain=sc(32,saved,0,0,0,0,0);
    if (plain<0 || sc(72,plain,1,0,0,0,0)!=0
        || sc(33,saved,saved,0,0,0,0)!=saved
        || sc(72,saved,1,0,0,0,0)!=1
        || sc(3,saved,0,0,0,0,0)!=0
        || sc(3,plain,0,0,0,0,0)!=0) finish(19);

    if (open_ro("/@v12/private",0)!=-13 || open_ro("/@v12/probe",1)>=0) finish(1);
    /* O_CLOEXEC is supported on v12 descriptors (see v12-linux-exec). */
    I cloexec=open_ro("/@v12/probe",0x80000);
    if (cloexec<0 || sc(3,cloexec,0,0,0,0,0)!=0) finish(1);
    I fd=open_ro("/@v12/probe",0);
    if (fd<0 || sc(5,fd,(I)stat,0,0,0,0)!=0) finish(2);
    if (stat[24]!=0xed || stat[25]!=0x81 || stat[28]!=0 || stat[32]!=0
        || stat[48]!=9) finish(3);
    if (sc(0,fd,(I)buf,9,0,0,0)!=9 || !same(buf,"v12 probe",9)
        || sc(8,fd,-5,2,0,0,0)!=4 || sc(0,fd,(I)buf,5,0,0,0)!=5
        || !same(buf,"probe",5)) finish(4);
    if (sc(9,0,9,5,2,fd,0)>=0 || sc(9,0,9,3,2,fd,0)>=0) finish(5);
    I va=sc(9,0,9,1,2,fd,0);
    if (va<=0 || sc(3,fd,0,0,0,0,0)!=0 || !same((char*)va,"v12 probe",9)
        || sc(10,va,4096,5,0,0,0)>=0 || sc(11,va,4096,0,0,0,0)!=0) finish(6);
    if (sc(84,(I)"/@v12/bin",0,0,0,0,0)!=-30
        || sc(90,(I)"/@v12/probe",0600,0,0,0,0)!=-30
        || sc(92,(I)"/@v12/probe",-1,0,0,0,0)!=-30
        || sc(76,(I)"/@v12/probe",0,0,0,0,0)!=-30
        || sc(82,(I)"/@v12/probe",(I)"/@v12/replaced",0,0,0,0)!=-30)
        finish(7);
    I dir=open_ro("/@v12",0x10000);
    if (dir<0 || open_ro("/@v12/probe",0x10000)!=-20
        || sc(5,dir,(I)stat,0,0,0,0)!=0 || stat[25]!=0x41) finish(8);
    unsigned char entries[512];
    int seen=0;
    for (int page=0;page<16;page++) {
        I n=sc(217,dir,(I)entries,sizeof(entries),0,0,0);
        if (n<0) finish(9);
        if (!n) break;
        for (I off=0;off<n;) {
            unsigned len=entries[off+16]|((unsigned)entries[off+17]<<8);
            if (len<24 || off+len>n) finish(10);
            if (len>=25 && entries[off+18]==8 && same((char*)entries+off+19,"probe",6)) seen=1;
            off+=len;
        }
    }
    if (!seen || sc(8,dir,0,0,0,0,0)!=0
        || sc(217,dir,(I)entries,sizeof(entries),0,0,0)<=0
        || sc(3,dir,0,0,0,0,0)!=0) finish(11);
    dir=open_ro("/@v12",0x10000);
    fd=sc(257,dir,(I)"./probe",0,0,0,0);
    if (dir<0 || fd<0 || sc(0,fd,(I)buf,9,0,0,0)!=9
        || !same(buf,"v12 probe",9) || sc(3,fd,0,0,0,0,0)!=0
        || sc(257,dir,(I)"../probe",0,0,0,0)>=0
        || sc(3,dir,0,0,0,0,0)!=0) finish(12);
    if (sc(80,(I)"/@v12/bin",0,0,0,0,0)!=0
        || sc(79,(I)entries,sizeof(entries),0,0,0,0)<=0
        || !same((char*)entries,"/@v12/bin",10)) finish(13);
    fd=open_ro("../probe",0);
    if (fd<0 || sc(0,fd,(I)buf,9,0,0,0)!=9
        || !same(buf,"v12 probe",9) || sc(3,fd,0,0,0,0,0)!=0
        || sc(80,(I)"../..",0,0,0,0,0)>=0
        || sc(80,(I)"/",0,0,0,0,0)!=0) finish(14);
    // Parent and child have distinct lease authorities but one offset.
    fd=open_ro("/@v12/probe",0);
    if (fd<0 || sc(0,fd,(I)buf,4,0,0,0)!=4) finish(15);
    I pid=sc(57,0,0,0,0,0,0);
    if (pid<0) finish(16);
    if (pid==0) {
        if (sc(0,fd,(I)buf,5,0,0,0)!=5 || !same(buf,"probe",5)
            || sc(3,fd,0,0,0,0,0)!=0) finish(17);
        finish(0);
    }
    int status=-1;
    if (sc(61,pid,(I)&status,0,0,0,0)!=pid || status!=0
        || sc(0,fd,(I)buf,1,0,0,0)!=0 || sc(3,fd,0,0,0,0,0)!=0) finish(18);
    static const char ok[]="V12_LINUX_READ_OK\n";
    sc(1,1,(I)ok,sizeof(ok)-1,0,0,0);
    finish(0);
}
