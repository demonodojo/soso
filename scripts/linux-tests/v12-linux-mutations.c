/* Standalone Linux x86-64 ABI regression, no libc. */
typedef long I;
static I sc(I nr, I a, I b, I c) {
    I ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(nr),"D"(a),"S"(b),"d"(c)
        : "rcx","r11","memory");
    return ret;
}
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
    static const char ok[]="V12_LINUX_MUTATIONS_OK\n";
    sc(1,1,(I)ok,sizeof(ok)-1);
    finish(0);
}
