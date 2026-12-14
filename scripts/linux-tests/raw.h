/* Linux x86-64 ABI acceptance, no libc. */
typedef unsigned long u64;
static inline long sc(long n,long a,long b,long c,long d,long e,long f){
    register long r10 __asm__("r10")=d;
    register long r8 __asm__("r8")=e;
    register long r9 __asm__("r9")=f;
    long ret;
    __asm__ volatile("syscall":"=a"(ret):"a"(n),"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8),"r"(r9):"rcx","r11","memory");
    return ret;
}
#define CHECK(x) do { if(!(x)) return __LINE__; } while(0)
#define SAY(s) sc(1,1,(long)(s),sizeof(s)-1,0,0,0)
__asm__(".global _start\n_start:\n andq $-16,%rsp\n call test_main\n mov %eax,%edi\n mov $60,%eax\n syscall\n ud2\n");
