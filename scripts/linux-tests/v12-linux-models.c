/* Linux x86-64 ABI, static ET_EXEC, no libc. The native fixture passes
 * a discovered immutable model shard as argv[1]. */
typedef long I;
typedef unsigned long U;
static I sc(I nr, I a, I b, I c, I d, I e, I f) {
    register I r10 __asm__("r10") = d;
    register I r8 __asm__("r8") = e;
    register I r9 __asm__("r9") = f;
    I ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(nr),"D"(a),"S"(b),"d"(c),
        "r"(r10),"r"(r8),"r"(r9) : "rcx","r11","memory");
    return ret;
}
static __attribute__((noreturn)) void finish(I code) {
    sc(60,code,0,0,0,0,0); for (;;) {}
}
static I open_model(const char *path) { return sc(257,-100,(I)path,0,0,0,0); }
static I map(I hint,I len,I prot,I flags,I fd,I off) {
    return sc(9,hint,len,prot,flags,fd,off);
}
static int same(const volatile unsigned char *a, const unsigned char *b, U n) {
    for (U i=0;i<n;i++) if (a[i]!=b[i]) return 0;
    return 1;
}
/* Read linux_dirent64 using byte copies: the wire buffer is not required
 * to be naturally aligned. Compare the synthetic inode against fstat. */
static U load_le(const unsigned char *p, U n) {
    U v=0; for(U i=0;i<n;i++) v|=(U)p[i]<<(8*i); return v;
}
static int root_models_listing(void) {
    I m=open_model("/models"), root=open_model("/");
    unsigned char st[144], buf[256];
    if(m<0 || root<0 || sc(5,m,(I)st,0,0,0,0)!=0) return 0;
    /* x86-64 Linux struct stat: st_dev at 0, st_ino at 8. */
    U ino=load_le(st+8,8), seen=0;
    for(U round=0;round<4096;round++) {
        I n=sc(217,root,(I)buf,sizeof(buf),0,0,0);
        if(n<0) return 0;
        if(n==0) {
            I dot=sc(257,m,(I)".",0x10000,0,0,0);
            if(dot<0 || sc(257,m,(I)"..",0x10000,0,0,0)!=-13
                || sc(3,dot,0,0,0,0,0)!=0
                || sc(3,m,0,0,0,0,0)!=0 || sc(3,root,0,0,0,0,0)!=0) return 0;
            return seen==1;
        }
        for(I i=0;i<n;) {
            if(n-i<24) return 0;
            U reclen=load_le(buf+i+16,2);
            if(reclen<24 || (reclen&7) || reclen>(U)(n-i)) return 0;
            if(reclen>=26 && same(buf+i+19,(const unsigned char*)"models",7)) {
                if(load_le(buf+i,8)!=ino || buf[i+18]!=4) return 0;
                seen++;
            }
            i+=(I)reclen;
        }
    }
    return 0;
}
/* Read argc/argv from the actual Linux initial stack, before any C prologue. */
__asm__(".global _start\n"
        "_start:\n"
        "mov %rsp,%rdi\n"
        "and $-16,%rsp\n"
        "call model_main\n"
        "ud2\n");

__attribute__((used,noreturn)) void model_main(const U *stack) {
    if (stack[0]!=2 || !stack[2]) finish(1);
    if (!root_models_listing()) finish(17);
    const char *path=(const char *)stack[2];
    I fd=open_model(path);
    unsigned char first[32], second[32], tail[32];
    if (fd<0 || sc(17,fd,(I)first,32,0,0,0)!=32
        || sc(17,fd,(I)second,32,4096,0,0)!=32
        || sc(17,fd,(I)tail,32,8192,0,0)!=32) finish(2);
    /* No writable/shared/executable/replacing model mappings. */
    if (map(0,4096,3,2,fd,0)>=0 || map(0,4096,5,2,fd,0)>=0
        || map(0,4096,1,1,fd,0)>=0 || map(0,4096,1,2,fd,1)>=0
        || map(0,0,1,2,fd,0)>=0) finish(3);
    I va=map(0,8192,1,2,fd,4096);
    if (va<=0) finish(4);
    if (map(va,4096,1,0x12,fd,0)>=0
        || map(va,4096,1,0x100002,fd,0)>=0
        || map(va,4096,3,0x32,-1,0)>=0
        || sc(10,va,4096,3,0,0,0)>=0
        || sc(10,va,4096,5,0,0,0)>=0
        || sc(25,va,8192,12288,0,0,0)>=0) finish(5);
    /* Nonfixed hint is advisory and must not overwrite the live mapping.
     * Linux exposes the whole rounded page, even with a short length. */
    I hinted=map(va,1,1,2,fd,0);
    if (hinted<=0 || hinted==va || !same((unsigned char*)hinted,first,32)) finish(6);
    /* Both lazy and resident copyout must reject immutable user pages.
     * Failed read must not advance the open-file-description offset. */
    if (sc(5,fd,va,0,0,0,0)!=-14 || sc(0,fd,va,1,0,0,0)!=-14
        || !same((unsigned char*)va,second,32)
        || sc(5,fd,va,0,0,0,0)!=-14 || sc(0,fd,va,1,0,0,0)!=-14
        || sc(8,fd,0,1,0,0,0)!=0
        || !same((unsigned char*)va,second,32)) finish(7);
    if (sc(3,fd,0,0,0,0,0)!=0) finish(8);
    /* Independent of the descriptor, including a split before first fault. */
    if (sc(11,va,4096,0,0,0,0)!=0
        || !same((unsigned char*)(va+4096),tail,32)
        || sc(11,va+4096,4096,0,0,0,0)!=0
        || sc(11,hinted,4096,0,0,0,0)!=0) finish(9);
    fd=open_model(path);
    if (fd<0) finish(10);
    I end=sc(8,fd,0,2,0,0,0);
    if (end<12288) finish(11);
    I last=(end-1)&~4095L;
    I n=end-last;
    unsigned char page[4096];
    if (sc(17,fd,(I)page,n,last,0,0)!=n) finish(12);
    I eof=map(0,4096,1,2,fd,last);
    if (eof<=0 || map(0,8192,1,2,fd,last)>=0
        || map(0,4096,1,2,fd,last+4096)>=0) finish(13);
    if (sc(3,fd,0,0,0,0,0)!=0 || !same((unsigned char*)eof,page,n)) finish(14);
    for (I i=n;i<4096;i++) if (((volatile unsigned char*)eof)[i]) finish(15);
    if (sc(11,eof,4096,0,0,0,0)!=0) finish(16);
    finish(0);
}
