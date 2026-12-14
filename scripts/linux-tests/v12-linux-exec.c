/* Test denied and successful execve against a secondary SosoFS12 volume. */
typedef long I;
static I sc(I nr,I a,I b,I c) {
    I ret; __asm__ volatile("syscall":"=a"(ret):"a"(nr),"D"(a),"S"(b),"d"(c):"rcx","r11","memory");
    return ret;
}
static void fail(void) { sc(60,1,0,0); for (;;) {} }
void _start(void) {
    static const char *args[]={"/@v12/bin/linux-static",0};
    static const char *env[]={0};
    char buf[9];
    I fd=sc(257,-100,(I)"/@v12/probe",0);
    if(fd<0) fail();
    if(sc(59,(I)"/@v12/bin/linux-noexec",(I)args,(I)env)!=-13) fail();
    if(sc(59,(I)"/@v12/bin/linux-interp",(I)args,(I)env)!=-38) fail();
    if(sc(0,fd,(I)buf,9)!=9 || buf[0]!='v') fail();
    static const char marker[]="V12_LINUX_EXEC_READY\n";
    sc(1,1,(I)marker,sizeof(marker)-1);
    // Successful exec never returns. The new image prints LINUX_OK.
    sc(59,(I)args[0],(I)args,(I)env);
    fail();
}
