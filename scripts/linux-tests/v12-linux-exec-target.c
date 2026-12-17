/* Exec target must receive a re-authorized FD at the same offset. */
typedef long I;
static I sc(I nr,I a,I b,I c) {
    I ret; __asm__ volatile("syscall":"=a"(ret):"a"(nr),"D"(a),"S"(b),"d"(c):"rcx","r11","memory");
    return ret;
}
void _start(void) {
    char buf[5];
    // The marked legacy descriptor is closed; its unmarked sibling survives.
    if (sc(72,20,1,0)!=-9 || sc(72,21,1,0)!=0
        || sc(72,1,0,20)!=20 || sc(72,20,1,0)!=0
        || sc(3,20,0,0)!=0 || sc(3,21,0,0)!=0) {
        sc(60,1,0,0); for (;;) {}
    }
    if (sc(72,10,1,0)!=-9 || sc(0,10,(I)buf,1)!=-9
        || sc(72,12,1,0)!=0 || sc(0,12,(I)buf,1)!=1 || buf[0]!='1'
        || sc(3,12,0,0)!=0) {
        sc(60,1,0,0); for (;;) {}
    }
    if (sc(0,9,(I)buf,5)!=5 || buf[0]!='p' || buf[1]!='r' || buf[2]!='o'
        || buf[3]!='b' || buf[4]!='e' || sc(3,9,0,0)!=0) {
        sc(60,1,0,0); for (;;) {}
    }
    static const char ok[]="V12_LINUX_EXEC_INHERITED_OK\nLINUX_OK\n";
    sc(1,1,(I)ok,sizeof(ok)-1);
    sc(60,0,0,0); for (;;) {}
}
