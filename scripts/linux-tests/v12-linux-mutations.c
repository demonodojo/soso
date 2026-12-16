/* Standalone Linux x86-64 ABI regression, no libc. */
typedef long I;
static I sc5(I nr, I a, I b, I c, I d, I e) {
    register I r10 __asm__("r10") = d;
    register I r8 __asm__("r8") = e;
    I ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(nr),"D"(a),"S"(b),"d"(c),
        "r"(r10),"r"(r8) : "rcx","r11","memory");
    return ret;
}
static I sc(I nr, I a, I b, I c) { return sc5(nr,a,b,c,0,0); }
static void finish(I code) { sc(60,code,0,0); for (;;) {} }
void _start(void) {
    static const char a[]="/@v12/linux-tree", sub[]="/@v12/linux-tree/sub",
        b[]="/@v12/linux-empty", moved[]="/@v12/linux-empty/sub",
        cycle[]="/@v12/linux-tree/sub/cycle", probe[]="/@v12/probe";
    unsigned char stat[144];
    if (sc(83,(I)a,0755,0)!=0 || sc(83,(I)sub,0700,0)!=0
        || sc(83,(I)b,0700,0)!=0) finish(1);
    if (sc(82,(I)a,(I)cycle,0)>=0 || sc(84,(I)a,0,0)!=-39
        || sc(87,(I)a,0,0)>=0 || sc(84,(I)probe,0,0)>=0) finish(2);
    if (sc(82,(I)a,(I)b,0)!=0 || sc(90,(I)moved,0750,0)!=0
        || sc(4,(I)moved,(I)stat,0)!=0) finish(3);
    if (stat[24]!=0xe8 || stat[25]!=0x41) finish(4);
    if (sc(92,(I)moved,-1,0)!=0 || sc(92,(I)moved,1000,-1)>=0
        || sc(92,(I)moved,-1,1000)>=0 || sc(90,(I)"/@v12/private",0777,0)>=0)
        finish(5);
    if (sc(76,(I)"/@v12/positioned",8,0)!=0
        || sc(76,(I)"/@v12/positioned",4,0)!=0
        || sc(84,(I)moved,0,0)!=0 || sc(84,(I)b,0,0)!=0) finish(6);
    static const char at[]="/@v12/linux-at", at2[]="/@v12/linux-at-moved";
    if (sc(258,-100,(I)at,0700)!=0
        || sc5(316,-100,(I)at,-100,(I)at2,1)>=0
        || sc5(264,-100,(I)at,-100,(I)at2,0)!=0
        || sc(268,-100,(I)at2,0750)!=0
        || sc5(260,-100,(I)at2,-1,0,0)!=0
        || sc(263,-100,(I)at2,0x200)!=0
        || sc(258,9999,(I)"relative",0700)>=0) finish(7);
    I fd=sc(257,-100,(I)"/@v12",0x10000);
    if (fd<0 || sc(258,fd,(I)"dirfd-a",0700)!=0
        || sc5(264,fd,(I)"dirfd-a",fd,(I)"dirfd-b",0)!=0
        || sc(268,fd,(I)"dirfd-b",0750)!=0
        || sc5(260,fd,(I)"dirfd-b",-1,0,0)!=0
        || sc(263,fd,(I)"dirfd-b",0x200)!=0) finish(8);
    if (sc(258,fd,(I)"dirfd-anchor",0700)!=0) finish(9);
    I movedfd=sc(257,fd,(I)"dirfd-anchor",0x10000);
    if (movedfd<0 || sc5(264,fd,(I)"dirfd-anchor",fd,(I)"dirfd-moved",0)!=0
        || sc(258,fd,(I)"dirfd-anchor",0700)!=0
        || sc(81,movedfd,0,0)!=0
        || sc(258,movedfd,(I)"inside",0700)!=0
        || sc(83,(I)"cwd-child",0700,0)!=0
        || sc(263,fd,(I)"dirfd-anchor",0x200)!=0
        || sc(263,movedfd,(I)"inside",0x200)!=0
        || sc(84,(I)"cwd-child",0,0)!=0
        || sc(263,fd,(I)"dirfd-moved",0x200)!=0
        || sc(83,(I)"must-not-rebind",0700,0)>=0
        || sc(80,(I)"/",0,0)!=0
        || sc(3,movedfd,0,0)!=0) finish(13);
    if (sc(258,fd,(I)"dirfd-stale",0700)!=0) finish(9);
    I stale=sc(257,fd,(I)"dirfd-stale",0x10000);
    if (stale<0 || sc(263,fd,(I)"dirfd-stale",0x200)!=0
        || sc(258,fd,(I)"dirfd-stale",0700)!=0
        || sc(258,stale,(I)"must-not-exist",0700)>=0
        || sc(263,fd,(I)"dirfd-stale",0x200)!=0
        || sc(3,stale,0,0)!=0 || sc(3,fd,0,0)!=0) finish(10);
    static const char file[]="/@v12/linux-created", payload[]="linux";
    fd=sc5(257,-100,(I)file,0x4c1,0600,0);
    if (fd<0 || sc(1,fd,(I)payload,5)!=5 || sc(74,fd,0,0)!=0
        || sc(3,fd,0,0)!=0 || sc5(257,-100,(I)file,0x4c1,0600,0)!=-17) finish(11);
    fd=sc(257,-100,(I)file,2);
    char bytes[8];
    if (fd<0 || sc5(18,fd,(I)"X",1,2,0)!=1
        || sc5(17,fd,(I)bytes,5,0,0)!=5 || bytes[2]!='X'
        || sc(8,fd,0,1)!=0 || sc(77,fd,8,0)!=0
        || sc(0,fd,(I)bytes,8)!=8 || bytes[5] || bytes[6] || bytes[7]
        || sc(3,fd,0,0)!=0 || sc(87,(I)file,0,0)!=0) finish(12);
    static const char ok[]="V12_LINUX_MUTATIONS_OK\n";
    sc(1,1,(I)ok,sizeof(ok)-1);
    finish(0);
}
