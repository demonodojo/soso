#include "raw.h"

/* Linux x86-64 timespec; use guest monotonic time, not host wall time.
 * This regression must run before Alpine OCI acceptance: BusyBox sleep
 * must keep its service alive rather than silently return on ENOSYS. */
struct ts { long sec, nsec; };
static u64 ns(struct ts t) {
    return (u64)t.sec * 1000000000UL + (u64)t.nsec;
}
static struct ts from_ns(u64 n) {
    return (struct ts){(long)(n / 1000000000UL), (long)(n % 1000000000UL)};
}

int test_main(void) {
    struct ts before, after, req = {0, 25000000}, rem = {-7, -7};
    CHECK(sc(228,1,(long)&before,0,0,0,0)==0);
    CHECK(sc(35,(long)&req,(long)&rem,0,0,0,0)==0);
    CHECK(sc(228,1,(long)&after,0,0,0,0)==0);
    CHECK(ns(after) >= ns(before) + ns(req));
    CHECK(rem.sec == -7 && rem.nsec == -7);

    /* musl nanosleep uses clock_nanosleep(CLOCK_REALTIME, 0). */
    before = after;
    CHECK(sc(230,0,0,(long)&req,0,0,0)==0);
    CHECK(sc(228,1,(long)&after,0,0,0,0)==0);
    CHECK(ns(after) >= ns(before) + ns(req));

    /* Absolute monotonic deadlines must not use the remainder pointer. */
    req = from_ns(ns(after) + 25000000UL);
    CHECK(sc(230,1,1,(long)&req,1,0,0)==0);
    CHECK(sc(228,1,(long)&after,0,0,0,0)==0);
    CHECK(ns(after) >= ns(req));

    CHECK(sc(228,0,(long)&before,0,0,0,0)==0);
    req = from_ns(ns(before) + 25000000UL);
    CHECK(sc(230,0,1,(long)&req,1,0,0)==0);
    CHECK(sc(228,0,(long)&after,0,0,0,0)==0);
    CHECK(ns(after) >= ns(req));

    /* Zero durations and past deadlines return immediately. */
    req = (struct ts){0,0};
    CHECK(sc(35,(long)&req,0,0,0,0,0)==0);
    CHECK(sc(230,1,1,(long)&req,0,0,0)==0);
    CHECK(sc(230,0,1,(long)&req,0,0,0)==0);

    req.nsec = 1000000000;
    CHECK(sc(35,(long)&req,0,0,0,0,0)==-22);
    req = (struct ts){-1,0};
    CHECK(sc(35,(long)&req,0,0,0,0,0)==-22);
    req = (struct ts){0,1000000};
    CHECK(sc(230,1,2,(long)&req,0,0,0)==-22);
    CHECK(sc(230,99,0,(long)&req,0,0,0)==-22);
    CHECK(sc(35,0,0,0,0,0,0)==-14);
    /* rem is unused on successful completion, even if unmapped. */
    CHECK(sc(35,(long)&req,1,0,0,0,0)==0);
    SAY("LINUX_SLEEP_OK\n");
    return 0;
}
