/* Linux ABI regression inside a v12 single-root namespace, without libc. */
typedef long I;
static I sc5(I nr,I a,I b,I c,I d,I e) {
    register I r10 __asm__("r10")=d;
    register I r8 __asm__("r8")=e;
    I ret;
    __asm__ volatile("syscall":"=a"(ret):"a"(nr),"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8):"rcx","r11","memory");
    return ret;
}
static I sc(I nr,I a,I b,I c) { return sc5(nr,a,b,c,0,0); }
static void finish(I code) { sc(60,code,0,0); for (;;) {} }
static I openat(I fd,const char *p,I flags,I mode) { return sc5(257,fd,(I)p,flags,mode,0); }
static unsigned long le64(const unsigned char *p) {
    unsigned long n=0;
    for (unsigned i=0;i<8;i++) n|=(unsigned long)p[i]<<(8*i);
    return n;
}
static int dots(I fd,unsigned long *self,unsigned long *parent) {
    unsigned char d[24];
    if (sc(8,fd,0,0)!=0 || sc(217,fd,(I)d,23)!=-22
        || sc(217,fd,(I)d,24)!=24 || d[16]!=24 || d[17]!=0 || d[18]!=4
        || d[19]!='.' || d[20]!=0 || le64(d+8)!=1) return 0;
    *self=le64(d);
    if (sc(217,fd,(I)d,24)!=24 || d[16]!=24 || d[17]!=0 || d[18]!=4
        || d[19]!='.' || d[20]!='.' || d[21]!=0 || le64(d+8)!=2) return 0;
    *parent=le64(d);
    return sc(8,fd,0,0)==0;
}
void _start(void) {
    const char *denied[]={"/outside","/../outside","/escape","/shared","/@v12/outside"};
    for (unsigned i=0;i<sizeof(denied)/sizeof(denied[0]);i++)
        if (openat(-100,denied[i],0,0)>=0) finish(1);
    char buf[6];
    I fd=openat(-100,"/absolute",0,0);
    if (fd<0 || sc(0,fd,(I)buf,6)!=6 || sc(3,fd,0,0)!=0) finish(2);
    for (unsigned i=0;i<6;i++) if (buf[i]!="inside"[i]) finish(3);
    I dir=openat(-100,"/",0x10000,0);
    if (dir<0 || sc(81,dir,0,0)!=0 || openat(dir,"../outside",0,0)>=0) finish(4);
    unsigned long root_ino, root_parent;
    if (!dots(dir,&root_ino,&root_parent) || !root_ino || root_parent!=root_ino) finish(36);
    if (sc(21,(I)"/inside",4,0)!=0 || sc(21,(I)"/inside",1,0)!=-13
        || sc(269,dir,(I)"inside",0)!=0
        || sc5(439,dir,(I)"absolute",4,0,0)!=0
        || sc(269,dir,(I)"shared",0)>=0 || sc(269,dir,(I)"../outside",0)>=0
        || sc(269,dir,(I)"inside",8)!=-22) finish(29);
    if (sc(72,dir,3,0)!=0x10000 || sc(72,dir,0,-1)!=-22) finish(26);
    if (openat(dir,"absolute",0x20000,0)!=-40
        || openat(-100,"/escape",0x20000,0)!=-40
        || openat(dir,"missing",0x20000,0)!=-2) finish(31);
    I source=openat(dir,"inside",0xa0000,0);
    if (source<0 || sc(72,source,1,0)!=1 || sc(72,source,3,0)!=0) finish(27);
    I copy=sc(72,source,0,20);
    I marked=sc(72,source,1030,20);
    if (copy!=20 || marked!=21 || sc(72,copy,1,0)!=0 || sc(72,marked,1,0)!=1
        || sc(0,source,(I)buf,1)!=1 || buf[0]!='i'
        || sc(0,copy,(I)buf,1)!=1 || buf[0]!='n'
        || sc5(17,marked,(I)buf,1,-1,0)!=-22
        || sc(0,marked,(I)buf,1)!=1 || buf[0]!='s'
        || sc(3,source,0,0)!=0 || sc(3,copy,0,0)!=0 || sc(3,marked,0,0)!=0) finish(28);
#ifdef READ_ONLY
    if (sc(269,dir,(I)"inside",2)!=-30 || sc(21,(I)"/missing",2,0)>=0) finish(30);
    if (openat(dir,"inside",2,0)!=-30 || openat(dir,"linux-denied",0x4c1,0600)!=-30
        || openat(dir,"inside",0x201,0)!=-30
        || openat(dir,"linux-denied",0x42,0600)!=-30
        || openat(dir,"inside",1,0)!=-30
        || openat(dir,"inside",0x402,0)!=-30
        || sc(258,dir,(I)"linux-denied",0700)!=-30
        || sc(268,dir,(I)"inside",0777)!=-30
        || sc(263,dir,(I)"inside",0)!=-30
        || sc5(264,dir,(I)"inside",dir,(I)"linux-denied",0)!=-30
        || sc5(265,dir,(I)"inside",dir,(I)"linux-denied",0)!=-30
        || sc(266,(I)"inside",dir,(I)"linux-denied")!=-30
        || sc(76,(I)"/inside",0,0)!=-30) finish(5);
#else
    if (sc(269,dir,(I)"inside",2)!=0) finish(30);
    if (openat(dir,"absolute",0x20201,0)!=-40
        || openat(dir,"absolute",0x200c1,0600)!=-17
        || sc(266,(I)"missing",dir,(I)"nofollow-dangling")!=0
        || openat(dir,"nofollow-dangling",0x20041,0600)!=-40
        || openat(dir,"missing",0,0)>=0
        || sc(263,dir,(I)"nofollow-dangling",0)!=0) finish(32);
    fd=openat(dir,"nofollow-new",0x20041,0600);
    if (fd<0 || sc(3,fd,0,0)!=0 || sc(263,dir,(I)"nofollow-new",0)!=0) finish(33);
    fd=openat(dir,"inside",0x20000,0);
    if (fd<0 || sc(0,fd,(I)buf,6)!=6 || sc(3,fd,0,0)!=0) finish(34);
    for (unsigned i=0;i<6;i++) if (buf[i]!="inside"[i]) finish(35);
    // Exercise normal POSIX opens through the pinned directory, without
    // granting the write-only descriptor read rights or dropping the tail.
    fd=openat(dir,"linux-open",0x41,0600);
    if (fd<0 || sc(1,fd,(I)"abcdef",6)!=6 || sc(3,fd,0,0)!=0) finish(16);
    fd=openat(dir,"linux-open",0x41,0600);
    if (fd<0 || sc(0,fd,(I)buf,6)>=0 || sc(1,fd,(I)"XY",2)!=2
        || sc(8,fd,0,1)!=2 || sc(3,fd,0,0)!=0) finish(17);
    fd=openat(dir,"linux-open",0,0);
    if (fd<0 || sc(0,fd,(I)buf,6)!=6 || sc(3,fd,0,0)!=0) finish(18);
    for (unsigned i=0;i<6;i++) if (buf[i]!="XYcdef"[i]) finish(19);
    if (openat(dir,"linux-open",0x2c1,0600)!=-17) finish(20);
    fd=openat(dir,"linux-open",0x242,0600);
    if (fd<0 || sc(0,fd,(I)buf,6)!=0 || sc(1,fd,(I)"z",1)!=1
        || sc(8,fd,0,0)!=0 || sc(0,fd,(I)buf,6)!=1 || buf[0]!='z'
        || sc(3,fd,0,0)!=0) finish(21);
    fd=openat(dir,"linux-open",0x402,0);
    if (fd<0 || sc(72,fd,3,0)!=0x402 || sc(8,fd,0,0)!=0 || sc(1,fd,(I)"!",1)!=1
        || sc(8,fd,0,1)!=2 || sc(8,fd,0,0)!=0
        || sc(0,fd,(I)buf,6)!=2 || buf[0]!='z' || buf[1]!='!'
        || sc5(18,fd,(I)"X",1,0,0)!=1
        || sc(8,fd,0,1)!=2 || sc(0,fd,(I)buf,1)!=1 || buf[0]!='X'
        || sc5(18,fd,(I)"Y",1,-1,0)!=-22
        || sc(3,fd,0,0)!=0) finish(22);
    fd=openat(dir,"linux-open",0x401,0);
    if (fd<0 || sc(8,fd,0,0)!=0 || sc5(18,fd,(I)"W",1,0,0)!=1
        || sc(8,fd,0,1)!=0 || sc(0,fd,(I)buf,1)>=0
        || sc(3,fd,0,0)!=0) finish(23);
    fd=openat(dir,"linux-open",0,0);
    if (fd<0 || sc5(18,fd,(I)"Q",1,0,0)>=0 || sc(0,fd,(I)buf,6)!=4
        || sc(3,fd,0,0)!=0 || sc(263,dir,(I)"linux-open",0)!=0) finish(24);
    for (unsigned i=0;i<4;i++) if (buf[i]!="z!XW"[i]) finish(25);
    if (sc(258,dir,(I)"linux-child",0700)!=0) finish(6);
    I child=openat(dir,"linux-child",0x10000,0);
    if (child<0 || sc(81,child,0,0)!=0) finish(7);
    fd=openat(child,"result",0x4c1,0600);
    if (fd<0 || sc(1,fd,(I)"linux!",6)!=6 || sc(74,fd,0,0)!=0
        || sc(3,fd,0,0)!=0) finish(8);
    if (sc5(264,dir,(I)"linux-child",dir,(I)"linux-moved",0)!=0
        || sc(258,dir,(I)"linux-child",0700)!=0) finish(9);
    unsigned long child_ino, child_parent;
    if (!dots(child,&child_ino,&child_parent) || child_ino==root_ino || child_parent!=root_ino) finish(37);
    fd=openat(child,"result",0,0);
    if (fd<0 || sc(0,fd,(I)buf,6)!=6 || sc(3,fd,0,0)!=0) finish(10);
    for (unsigned i=0;i<6;i++) if (buf[i]!="linux!"[i]) finish(11);
    fd=openat(-100,"result",2,0);
    if (fd<0 || sc(3,fd,0,0)!=0 || openat(dir,"linux-child/result",0,0)>=0
        || sc(263,dir,(I)"linux-child",0x200)!=0 || sc(3,child,0,0)!=0) finish(12);
#endif
    unsigned char stat[144];
    if (sc5(262,dir,(I)"absolute",(I)stat,0x100,0)!=0
        || (stat[25]&0xf0)!=0xa0
        || sc5(262,dir,(I)"absolute",(I)stat,0,0)!=0
        || (stat[25]&0xf0)!=0x80
        || sc5(267,dir,(I)"absolute",(I)buf,sizeof(buf),0)!=6
        || buf[0]!='/' || buf[5]!='d') finish(14);
#ifndef READ_ONLY
    if (sc5(265,dir,(I)"linux-moved/result",dir,(I)"linux-alias",0)!=0
        || sc(266,(I)"linux-alias",dir,(I)"linux-sym")!=0
        || sc5(267,dir,(I)"linux-sym",(I)buf,sizeof(buf),0)!=6
        || buf[0]!='l'
        || sc(263,dir,(I)"linux-sym",0)!=0
        || sc(263,dir,(I)"linux-alias",0)!=0) finish(15);
#endif
    if (sc(3,dir,0,0)!=0) finish(13);
    finish(0);
}
