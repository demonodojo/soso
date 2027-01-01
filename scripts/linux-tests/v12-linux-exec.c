/* Test denied and successful execve against a secondary SosoFS12 volume. */
typedef long I;
static I sc(I nr,I a,I b,I c) {
    I ret; __asm__ volatile("syscall":"=a"(ret):"a"(nr),"D"(a),"S"(b),"d"(c):"rcx","r11","memory");
    return ret;
}
static void fail(void) { sc(60,1,0,0); for (;;) {} }
void _start(void) {
    static const char *args[]={"/@v12/bin/linux-exec-inherited",0};
    static const char *env[]={0};
    char buf[9];
    I fd=sc(257,-100,(I)"/@v12/probe",0);
    I closing=sc(257,-100,(I)"/@v12/probe",0x80000);
    if(fd<0 || closing<0 || sc(72,closing,1,0)!=1
        || sc(33,closing,10,0)!=10 || sc(72,10,1,0)!=0
        || sc(72,10,2,1)!=0 || sc(33,10,10,0)!=10 || sc(72,10,1,0)!=1
        || sc(33,closing,12,0)!=12 || sc(72,12,1,0)!=0
        || sc(3,closing,0,0)!=0) fail();
    // Legacy stdio uses a separate per-slot CLOEXEC flag.
    if(sc(72,1,1030,20)!=20 || sc(72,1,0,21)!=21
        || sc(72,20,1,0)!=1 || sc(72,21,1,0)!=0
        || sc(72,21,2,1)!=0 || sc(72,21,2,0)!=0) fail();
    // Closing fd 10 at exec must not invalidate its unmarked duplicate 12.
    if(sc(59,(I)"/@v12/bin/linux-noexec",(I)args,(I)env)!=-13) fail();
    if(sc(72,10,1,0)!=1 || sc(72,12,1,0)!=0 || sc(0,10,(I)buf,1)!=1 || buf[0]!='v') fail();
    // Interpreters are allowed, but this one is absent: ENOEXEC.
    if(sc(59,(I)"/@v12/bin/linux-interp",(I)args,(I)env)!=-8) fail();
    // Failed exec must leave both legacy descriptors and their flags intact.
    if(sc(72,20,1,0)!=1 || sc(72,21,1,0)!=0) fail();
    if(sc(0,fd,(I)buf,4)!=4 || buf[0]!='v' || sc(33,fd,9,0)!=9) fail();
    static const char marker[]="V12_LINUX_EXEC_READY\n";
    sc(1,1,(I)marker,sizeof(marker)-1);
    // Successful exec never returns; the new image reads from inherited fd 9.
    sc(59,(I)args[0],(I)args,(I)env);
    fail();
}
