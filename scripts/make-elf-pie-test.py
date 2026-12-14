#!/usr/bin/env python3
"""Generate minimal ELF64 Soso ABI fixtures (no compiler dependency)."""
import pathlib
import struct
import sys

out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

def fixture(kind):
    data = bytearray(0x1100)
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    struct.pack_into("<16sHHIQQQIHHHHHH", data, 0, ident, 3, 62, 1,
                     0x200, 64, 0, 0, 64, 56, 3, 0, 0, 0)
    def ph(i, typ, flags, off, va, size, align):
        struct.pack_into("<IIQQQQQQ", data, 64+i*56, typ, flags, off, va,
                         va, size, size, align)
    ph(0, 1, 5, 0, 0, 0x1000, 4096)
    ph(1, 1, 6, 0x1000, 0x1000, 0x100, 4096)
    ph(2, 2, 6, 0x1010, 0x1010, 64, 8)
    # mov rsi,[rip+disp32]; write(1, relocated_pointer, 7); exit(0).
    code = bytes.fromhex("488b35") + struct.pack("<i", 0x1000-0x207)
    code += bytes.fromhex("b802000000bf01000000ba070000004531d20f0531c031ff0f050f0b")
    data[0x200:0x200+len(code)] = code
    data[0x300:0x307] = b"PIE_OK\n"
    tags = [(7, 0x1050), (8, 24), (9, 24), (0, 0)]
    if kind == "needed":
        tags[0] = (1, 1)
    for i, (tag, val) in enumerate(tags):
        struct.pack_into("<QQ", data, 0x1010+i*16, tag, val)
    struct.pack_into("<QQq", data, 0x1050,
                     0x200 if kind == "textrel" else 0x1000,
                     1 if kind == "symbol" else 8, 0x300)
    if kind == "large":
        data.extend(bytes(70000))
    return data

for kind in ("ok", "large", "needed", "textrel", "symbol"):
    (out / ("pie-" + kind)).write_bytes(fixture(kind))

# Shared object and caller use real ELF dynamic tables and a JUMP_SLOT.
def linked(library=False, missing=False):
    data = bytearray(0x1400)
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    struct.pack_into("<16sHHIQQQIHHHHHH", data, 0, ident, 3, 62, 1,
                     0 if library else 0x200, 64, 0, 0, 64, 56, 3, 0, 0, 0)
    def ph(i, typ, flags, off, size, align):
        struct.pack_into("<IIQQQQQQ", data, 64+i*56, typ, flags, off, off,
                         off, size, size, align)
    ph(0, 1, 5, 0, 0x1000, 4096)
    ph(1, 1, 6, 0x1000, 0x400, 4096)
    strings = b"\0answer\0libpie-test.so\0libpie-absent.so\0"
    data[0x1200:0x1200+len(strings)] = strings
    struct.pack_into("<IIIII", data, 0x1250, 1, 2, 1, 0, 0)
    struct.pack_into("<IBBHQQ", data, 0x1280+24, 1, 0x12, 0,
                     1 if library else 0, 0x200 if library else 0, 6 if library else 0)
    tags = [(4,0x1250),(5,0x1200),(6,0x1280),(10,len(strings)),(11,24)]
    if library:
        data[0x200:0x206] = bytes.fromhex("b82a000000c3")
    else:
        tags += [(1,23 if missing else 8),(23,0x1300),(2,24),(20,7)]
        struct.pack_into("<QQq", data, 0x1300, 0x1000, (1<<32)|7, 0)
        # call [rip+disp32], compare eax with 42, write message only on success.
        code = bytes.fromhex("ff15") + struct.pack("<i",0x1000-0x206)
        code += bytes.fromhex("83f82a7521")
        code += bytes.fromhex("b802000000bf01000000488d35") + struct.pack("<i",0x300-(0x200+11+17))
        code += bytes.fromhex("ba070000004531d20f0531c031ff0f05")
        code += bytes.fromhex("31c0bf010000000f050f0b")
        data[0x200:0x200+len(code)] = code
        data[0x300:0x307] = b"DSO_OK\n"
    tags.append((0,0))
    ph(2,2,6,0x1010,len(tags)*16,8)
    for i,(tag,val) in enumerate(tags):
        struct.pack_into("<QQ",data,0x1010+i*16,tag,val)
    return data

(out / "libpie-test.so").write_bytes(linked(library=True))
(out / "pie-linked").write_bytes(linked())
(out / "pie-missing").write_bytes(linked(missing=True))

# Replace SysV hash in the provider with a GNU-only hash.
gnu = linked(library=True)
struct.pack_into("<QQ", gnu, 0x1010, 0x6ffffef5, 0x1250)
struct.pack_into("<IIIIQII", gnu, 0x1250, 1, 1, 1, 5, 0xffffffffffffffff, 1, 1)
(out / "libpie-gnu.so").write_bytes(gnu)
# Keep the requested library name unchanged; the test swaps the provider.
bad_gnu = bytearray(gnu)
struct.pack_into("<I", bad_gnu, 0x1250+24, 65536)
(out / "libpie-bad-gnu.so").write_bytes(bad_gnu)

# Full-page RELRO: library function writes to its own sealed data.
# The same image without RELRO must execute successfully.
def relro_library(sealed):
    data = linked(library=True)
    data.extend(bytes(0x2000-len(data)))
    struct.pack_into("<QQ", data, 64+56+32, 0x1000, 0x1000)
    # mov byte ptr [rip+disp32], 1; mov eax,42; ret
    code = bytes.fromhex("c605") + struct.pack("<i",0x1400-0x207) + b"\x01" + bytes.fromhex("b82a000000c3")
    data[0x200:0x200+len(code)] = code
    if sealed:
        struct.pack_into("<H",data,56,4)
        struct.pack_into("<IIQQQQQQ",data,64+3*56,0x6474e552,4,0x1000,0x1000,0x1000,0x1000,0x1000,1)
    return data

(out / "libpie-relro.so").write_bytes(relro_library(True))
(out / "libpie-unsealed.so").write_bytes(relro_library(False))

# Versioned caller/provider: indexes deliberately differ between objects.
def versioned(library, mismatch=False, malformed=False):
    data = linked(library=library)
    strings = b"\0answer\0libpie-test.so\0libpie-absent.so\0VER_1\0VER_2\0"
    data[0x1200:0x1200+len(strings)] = strings
    tags = []
    pos = 0x1010
    while True:
        tag, val = struct.unpack_from("<QQ", data, pos)
        if not tag:
            break
        tags.append((tag, len(strings) if tag == 10 else val))
        pos += 16
    index = 3 if library else 2
    struct.pack_into("<HH", data, 0x1350, 0, index)
    tags.append((0x6ffffff0, 0x1350))
    name = strings.index(b"VER_2" if mismatch else b"VER_1")
    if library:
        struct.pack_into("<HHHHIII", data, 0x1360, 1, 0, index, 1, 0, 20, 0)
        struct.pack_into("<II", data, 0x1374, name, 0)
        tags += [(0x6ffffffc, 0x1360), (0x6ffffffd, 1)]
    else:
        struct.pack_into("<HHIII", data, 0x1360, 1, 1, 8, 16, 0)
        struct.pack_into("<IHHII", data, 0x1370, 0, 0, index, name, 0)
        tags += [(0x6ffffffe, 0x1360), (0x6fffffff, 2 if malformed else 1)]
    tags.append((0,0))
    for i,(tag,val) in enumerate(tags):
        struct.pack_into("<QQ",data,0x1010+i*16,tag,val)
    struct.pack_into("<QQ",data,64+2*56+32,len(tags)*16,len(tags)*16)
    return data

(out / "pie-versioned").write_bytes(versioned(False))
(out / "pie-bad-version").write_bytes(versioned(False, malformed=True))
(out / "libpie-versioned.so").write_bytes(versioned(True))
(out / "libpie-wrong-version.so").write_bytes(versioned(True, mismatch=True))

# Native lifecycle ABI: RDX/RCX point to zero-terminated init/fini vectors.
# This freestanding entry exercises them without depending on the host CRT.
def lifecycle_fixture(library=False, bad=False):
    data = linked(library=library)
    tags = []
    pos = 0x1010
    while True:
        tag,val = struct.unpack_from("<QQ",data,pos)
        if not tag:
            break
        tags.append((tag,val))
        pos += 16
    # Each callback writes a distinct marker to stdout.
    def callback(at, marker):
        msg = at + 32
        code = bytes.fromhex("b802000000bf01000000488d35")
        code += struct.pack("<i",msg-(at+17))
        code += bytes.fromhex("ba") + struct.pack("<I",len(marker))
        code += bytes.fromhex("4531d20f05c3")
        data[at:at+len(code)] = code
        data[msg:msg+len(marker)] = marker
    callback(0x500,b"LIB_INIT\n" if library else b"APP_INIT\n")
    callback(0x580,b"LIB_FINI\n" if library else b"APP_FINI\n")
    tags += [(12,0x1000 if bad else 0x500),(13,0x580),(0,0)]
    for i,(tag,val) in enumerate(tags):
        struct.pack_into("<QQ",data,0x1010+i*16,tag,val)
    struct.pack_into("<QQ",data,64+2*56+32,len(tags)*16,len(tags)*16)
    if not library:
        struct.pack_into("<Q",data,24,0x400)
        # save init/fini vectors in callee-saved registers, walk both.
        # call helper (0x440) with r12 = vector; helper preserves r13.
        code = bytes.fromhex("4989d44989cd")
        code += b"\xe8"+struct.pack("<i",0x440-(0x400+len(code)+5))
        code += bytes.fromhex("4d89ec")
        code += b"\xe8"+struct.pack("<i",0x440-(0x400+len(code)+5))
        code += bytes.fromhex("31c031ff0f050f0b")
        data[0x400:0x400+len(code)] = code
        # helper: align stack, load callback, call, increment, repeat.
        helper = bytes.fromhex("4883ec08498b04244885c07408ffd04983c408ebef4883c408c3")
        data[0x440:0x440+len(helper)] = helper
    return data

(out / "pie-lifecycle").write_bytes(lifecycle_fixture())
(out / "pie-bad-lifecycle").write_bytes(lifecycle_fixture(bad=True))
(out / "libpie-lifecycle.so").write_bytes(lifecycle_fixture(library=True))

# PT_INTERP startup: the native loader receives app entry in RDX and
# metadata in RCX. It checks the metadata, relocates the fixture's pointer,
# then jumps to the app (not a kernel-side relocation).
def interpreted(path=b"/lib/ld-soso-test.so\0", malformed=False):
    data = fixture("ok")
    struct.pack_into("<H",data,56,4)
    data[0x380:0x380+len(path)] = path
    struct.pack_into("<IIQQQQQQ",data,64+3*56,3,4,0x380,0x380,0x380,len(path),len(path),1)
    if malformed:
        struct.pack_into("<H",data,56,5)
        data[64+4*56:64+5*56] = data[64+3*56:64+4*56]
    return data

def native_loader():
    data = bytearray(0x1000)
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    struct.pack_into("<16sHHIQQQIHHHHHH",data,0,ident,3,62,1,0x200,64,0,0,64,56,1,0,0,0)
    struct.pack_into("<IIQQQQQQ",data,64,1,5,0,0,0,0x1000,0x1000,4096)
    # cmp [rcx], magic; cmp [rcx+16],rdx; verify unrelocated app pointer.
    code = bytes.fromhex("48b8") + struct.pack("<Q",0x534f534f494e5450)
    code += bytes.fromhex("483901")
    branches = []
    def reject_if(op):
        branches.append(len(code)+1)
        return op+b"\0"
    code += reject_if(b"\x75")
    code += bytes.fromhex("48395110")
    code += reject_if(b"\x75")
    # rax = app bias; require zero pointer before relocation; patch pointer.
    code += bytes.fromhex("488b41384883b80010000000")
    code += reject_if(b"\x75")
    code += bytes.fromhex("4c8d80000300004c898000100000")
    # Jump to app, clearing lifecycle registers (native CRT contract).
    code += bytes.fromhex("4989d031d231c941ffe0")
    failure = len(code)
    code += bytes.fromhex("31c0bf010000000f050f0b")
    code = bytearray(code)
    for pos in branches:
        code[pos] = failure-(pos+1)
    data[0x200:0x200+len(code)] = code
    return data

(out/"ld-soso-test.so").write_bytes(native_loader())
(out/"pie-interp").write_bytes(interpreted())
(out/"pie-interp-missing").write_bytes(interpreted(b"/lib/ld-soso-missing.so\0"))
(out/"pie-interp-linux").write_bytes(interpreted(b"/lib64/ld-linux-x86-64.so.2\0"))
(out/"pie-interp-duplicate").write_bytes(interpreted(malformed=True))

# Initial-exec TLS fixture: main mutates its variable, then a new thread
# must see the original template value. Main must retain its own value.
def tls_fixture(bad=False):
    data = linked(library=True)
    data.extend(bytes(0x4000-len(data)))
    struct.pack_into("<Q",data,24,0x200)
    struct.pack_into("<H",data,56,4)
    struct.pack_into("<QQ",data,64+56+32,0x3000,0x3000)
    struct.pack_into("<IIQQQQQQ",data,64+3*56,7,4,0x1400,0x1400,0x1400,8,16,8)
    struct.pack_into("<Q",data,0x1400,42)
    # STT_TLS global defined, value is offset in TLS template.
    struct.pack_into("<IBBHQQ",data,0x1280+24,1,0x16,0,1,16 if bad else 0,8)
    tags=[(4,0x1250),(5,0x1200),(6,0x1280),(10,38),(11,24),(7,0x1300),(8,24),(9,24),(0,0)]
    for i,(tag,val) in enumerate(tags):
        struct.pack_into("<QQ",data,0x1010+i*16,tag,val)
    struct.pack_into("<QQ",data,64+2*56+32,len(tags)*16,len(tags)*16)
    struct.pack_into("<QQq",data,0x1300,0x1000,(1<<32)|18,0)
    # Assemble code with local rel32 labels.
    def code_at(base, child):
        code=bytearray()
        fix=[]
        def emit(s): code.extend(bytes.fromhex(s))
        def rip(s,target):
            emit(s)
            code.extend(struct.pack("<i",target-(base+len(code)+4)))
        def fail(s):
            emit(s); fix.append(len(code)); code.extend(bytes(4))
        rip("488b1d",0x1000) # rbx = TPOFF
        emit("6448833b2a") # cmp qword fs:[rbx],42
        fail("0f85")
        if child:
            emit("6448c70363000000") # child TLS = 99
            rip("c605",0x1410-1); emit("01") # shared flag
            emit("31c031ff0f050f0b")
        else:
            emit("6448c7034d000000") # main TLS = 77
            rip("488d3d",0x400)
            emit("31f6")
            rip("488d15",0x4000) # stack top
            emit("4531d2b8190000000f054885c0")
            fail("0f88")
            # bounded spin with sched_yield; counter in r12d
            emit("41bc10270000")
            loop=len(code)
            rip("803d",0x1410-1); emit("01")
            emit("7415") # jump past yield/dec/jnz/failure to check
            emit("b84d0000000f0541ffcc")
            emit("0f85"); code.extend(struct.pack("<i",loop-(len(code)+4)))
            fail("e9")
            emit("6448833b4d"); fail("0f85")
            emit("b802000000bf01000000"); rip("488d35",0x600)
            emit("ba070000004531d20f0531c031ff0f050f0b")
        failure=len(code)
        emit("31c0bf010000000f050f0b")
        for pos in fix: struct.pack_into("<i",code,pos,failure-(pos+4))
        return code
    # Use a simpler main-only check if the child test is being generated:
    # actual main and child both exercise FS and thread_spawn.
    for at,child in [(0x200,False),(0x400,True)]:
        code=code_at(at,child)
        data[at:at+len(code)]=code
    data[0x600:0x607]=b"TLS_OK\n"
    return data

(out/"pie-tls").write_bytes(tls_fixture())
(out/"pie-tls-bad").write_bytes(tls_fixture(True))

# D7: exercise native syscall ABI with a local DSO exporting answer() = 42.
def dl_fixture():
    data=fixture("ok")
    # No PT_DYNAMIC is needed for this caller.
    struct.pack_into("<H",data,56,2)
    code=bytearray()
    fixes=[]
    base=0x200
    def emit(s): code.extend(bytes.fromhex(s))
    def imm(reg,v): emit(reg);code.extend(struct.pack("<I",v))
    def lea(reg,target):
        emit(reg);code.extend(struct.pack("<i",target-(base+len(code)+4)))
    def check(op):
        emit(op);fixes.append(len(code));code.extend(bytes(4))
    def call_open():
        lea("488d3d",0x600);imm("be",14);imm("b8",123);emit("0f05")
    def call_sym(name=0x620,n=6):
        emit("4c89e7");lea("488d35",name);imm("ba",n);imm("b8",124);emit("0f05")
    def close():
        emit("4c89e7");imm("b8",125);emit("0f0585c0");check("0f85")
    call_open();emit("4885c0");check("0f8e");emit("4989c4")
    call_open();emit("4c39e0");check("0f85")
    call_sym();emit("4885c0");check("0f8e");emit("ffd083f82a");check("0f85")
    call_sym(0x630,7);emit("4885c0");check("0f89")
    close()
    call_sym();emit("4885c0");check("0f8e")
    close()
    call_sym();emit("4885c0");check("0f89")
    call_open();emit("4885c0");check("0f8e");emit("4c39e0");check("0f84");emit("4989c4")
    call_sym();emit("4885c0");check("0f8e");emit("ffd083f82a");check("0f85")
    close()
    imm("b8",2);imm("bf",1);lea("488d35",0x640);imm("ba",6);emit("4531d20f0531c031ff0f050f0b")
    failure=len(code)
    emit("31c0bf010000000f050f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,failure-pos-4)
    assert base+len(code)<0x600
    data[base:base+len(code)]=code
    data[0x600:0x60e]=b"libpie-test.so"
    data[0x620:0x626]=b"answer"
    data[0x630:0x637]=b"missing"
    data[0x640:0x646]=b"DL_OK\n"
    return data

(out/"pie-dlopen").write_bytes(dl_fixture())

# Print the actual PIE code address in hexadecimal, not a random token.
def aslr_fixture():
    data=fixture("ok")
    struct.pack_into("<H",data,56,2)
    # lea rax,[rip+0]; convert address into 16 hex digits on writable stack.
    # Rotate left four bits each iteration, emit low nibble.
    code=bytes.fromhex(
        "488d05000000004883ec204989c0"
        "31c9"
        "49c1c0044c89c283e20f80fa09760380c20780c23088140c"
        "ffc183f91075e1"
        "c64424100ab802000000bf010000004889e6ba110000004531d20f05"
        "31c031ff0f050f0b")
    data[0x200:0x200+len(code)]=code
    return data

(out/"pie-aslr").write_bytes(aslr_fixture())

# L1: genuine Linux syscall numbers and process-entry stack, no Soso CRT.
def linux_static():
    data=fixture("ok")
    data[7]=3 # ELFOSABI_LINUX (explicit opt-in)
    struct.pack_into("<H",data,16,2)
    struct.pack_into("<Q",data,24,0x400200)
    struct.pack_into("<H",data,56,2)
    for i in range(2):
        struct.pack_into("<Q",data,64+i*56+16,0x400000+i*4096)
        struct.pack_into("<Q",data,64+i*56+24,0x400000+i*4096)
    code=bytearray()
    fixes=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n))
    def fail(op):emit(op);fixes.append(len(code));code.extend(bytes(4))
    # argc >= 1, argv[0] nonempty, 16-byte aligned rsp.
    emit("488b04244885c0");fail("0f84")
    emit("488b442408803800");fail("0f84")
    emit("4889e083e00f");fail("0f85")
    # Linux getpid and unknown syscalls must not enter native ABI.
    # Linux preserves all six argument registers even across a reschedule.
    # getpid covers immediate SYSRET; sched_yield covers the saved context.
    regs = (("bf","4881ff",0x11223344), ("be","4881fe",0x22334455),
            ("ba","4881fa",0x33445566), ("41ba","4981fa",0x44556677),
            ("41b8","4981f8",0x55667711), ("41b9","4981f9",0x66771122))
    for nr in (39,24):
        for mov,cmp,value in regs:
            imm(mov,value)
        imm("b8",nr);emit("0f05")
        if nr==39:
            emit("4885c0");fail("0f8e")
        else:
            emit("4885c0");fail("0f85")
        for mov,cmp,value in regs:
            imm(cmp,value);fail("0f85")
    for nr in (999,16):
        imm("b8",nr);emit("31ff31f631d24531d20f054883f8da");fail("0f85")
    # Invalid Linux rt_sigprocmask size must not enter native HALT.
    imm("b8",14);emit("31ff31f631d24531d20f054883f8ea");fail("0f85")
    # Linux write(1, message, 9); Linux exit_group(0).
    imm("b8",1);imm("bf",1);emit("488d35")
    code.extend(struct.pack("<i",0x600-(0x200+len(code)+4)))
    imm("ba",9);emit("0f054883f809");fail("0f85")
    imm("b8",231);emit("31ff0f050f0b")
    end=len(code)
    imm("b8",60);imm("bf",1);emit("0f050f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,end-pos-4)
    data[0x200:0x200+len(code)]=code
    data[0x600:0x609]=b"LINUX_OK\n"
    return data

(out/"pie-linux-static").write_bytes(linux_static())
bad_linux=fixture("ok")
bad_linux[7]=3
(out/"pie-linux-invalid").write_bytes(bad_linux)

# L2: synthetic Linux interpreter validates AT_BASE and AT_ENTRY, then jumps
# to the application. This is a bootstrap test, not a real musl acceptance.
def linux_interp_app():
    data=linux_static()
    name=b"/lib/ld-musl-x86_64.so.1\0"
    data[0x680:0x680+len(name)]=name
    struct.pack_into("<H",data,56,3)
    struct.pack_into("<IIQQQQQQ",data,64+2*56,3,4,0x680,0x400680,0x400680,len(name),len(name),1)
    return data

def linux_interp_stub():
    data=fixture("ok")
    struct.pack_into("<H",data,56,2)
    # Walk argc, argv, envp, then auxv. Extract AT_ENTRY and AT_BASE.
    code=bytearray()
    labels={}
    jumps=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def label(n):labels[n]=len(code)
    def jump(op,n):emit(op);jumps.append((len(code),n));code.extend(bytes(4))
    emit("488b0424488d74c410") # rsi = envp
    label("env");emit("48ad4885c0");jump("0f85","env")
    emit("4531c04531c9")
    label("aux");emit("48ad4885c0");jump("0f84","done")
    emit("488b164883c6084883f809");jump("0f85","base")
    emit("4989d0")
    label("base");emit("4883f807");jump("0f85","aux")
    emit("4989d1");jump("e9","aux")
    label("done");emit("4d85c0");jump("0f84","bad")
    emit("4d85c9");jump("0f84","bad")
    emit("41ffe0")
    label("bad");emit("b83c000000bf010000000f050f0b")
    for pos,n in jumps:struct.pack_into("<i",code,pos,labels[n]-pos-4)
    data[0x200:0x200+len(code)]=code
    return data

(out/"pie-linux-interp").write_bytes(linux_interp_app())
(out/"ld-musl-x86_64.so.1").write_bytes(linux_interp_stub())

# L4: synthetic interpreter with glibc's canonical path.
glibc_app=linux_interp_app()
name=b"/lib64/ld-linux-x86-64.so.2\0"
glibc_app[0x680:0x680+len(name)]=name
struct.pack_into("<IIQQQQQQ",glibc_app,64+2*56,3,4,0x680,0x400680,0x400680,len(name),len(name),1)
(out/"pie-linux-glibc").write_bytes(glibc_app)

# L5: direct Linux writev, checking the byte count and vector order.
app=linux_static()
code=bytearray()
def l5emit(s):code.extend(bytes.fromhex(s))
def l5imm(op,n):l5emit(op);code.extend(struct.pack("<I",n))
l5imm("b8",20);l5imm("bf",1);l5imm("be",0x401200);l5imm("ba",2)
l5emit("0f054883f80b7509")
l5imm("b8",60);l5emit("31ff0f05")
l5imm("b8",60);l5imm("bf",1);l5emit("0f050f0b")
# Keep vectors and text within the original writable/readable segments.
app[0x200:0x200+len(code)]=code
app[0x700:0x70b]=b"LINUX_VEC!\n"
app.extend(bytes(max(0,0x1220-len(app))))
struct.pack_into("<QQQQ",app,0x1200,0x400700,5,0x400705,6)
struct.pack_into("<QQ",app,64+56+32,len(app)-0x1000,len(app)-0x1000)
(out/"pie-linux-writev").write_bytes(app)

# L6: run inside a fresh Socker root. Check actual syscall results and bytes,
# not just that the process started. Host has a different /tmp/l6-host-only.
def linux_symlink_fixture(mode='scope'):
    data=linux_static()
    data.extend(bytes(max(0,0x2000-len(data))))
    struct.pack_into("<QQ",data,64+56+32,0x1000,0x1000)
    code=bytearray()
    fixes=[]
    strings={}
    pos=0xa00
    def ptr(s):
        nonlocal pos
        if s not in strings:
            v=s.encode()+b"\0"
            strings[s]=0x400000+pos
            data[pos:pos+len(v)]=v
            pos+=len(v)
        return strings[s]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n&0xffffffff))
    def fail(op):emit(op);fixes.append(len(code));code.extend(bytes(4))
    def call(n,a=0,b=0,c=0):
        imm("b8",n);imm("bf",a);imm("be",b);imm("ba",c);emit("0f05")
    def eq(n):
        emit("483d");code.extend(struct.pack("<i",n));fail("0f85")
    def link(target,name):
        call(88,ptr(target),ptr(name));eq(0)
    def opencheck(name,expected):
        call(2,ptr(name),0,0)
        if expected is None:
            eq(-2);return
        emit("4885c0");fail("0f88")
        emit("4989c4") # save fd in r12
        imm("b8",0);emit("4489e7");imm("be",0x401000);imm("ba",4);emit("0f05");eq(4)
        emit("813c2500104000");code.extend(expected);fail("0f85")
        imm("b8",3);emit("4489e70f05");eq(0)
    def scope():
        link("/tmp/l6-guest","/bin/absolute")
        link("../tmp/l6-guest","/bin/relative")
        link("../../../../tmp/l6-guest","/bin/clamped")
        link("/tmp/l6-host-only","/bin/hostabs")
        link("../../../../tmp/l6-host-only","/bin/hostrel")
        link("/bin/cycle-b","/bin/cycle-a")
        link("/bin/cycle-a","/bin/cycle-b")
        link("/tmp","/bin/dirlink")
        link("/tmp","/bin/rm-dirlink")
        for name in ("/bin/absolute","/bin/relative","/bin/clamped","/bin/dirlink/l6-guest"):
            opencheck(name,b"GUES")
        for name in ("/bin/hostabs","/bin/hostrel"):
            opencheck(name,None)
        call(2,ptr("/bin/cycle-a"));eq(-40)
        # readlink returns exact target bytes, no terminating NUL.
        call(89,ptr("/bin/relative"),0x401000,64);eq(len("../tmp/l6-guest"))
        emit("813c2500104000");code.extend(b"../t");fail("0f85")
        call(6,ptr("/bin/relative"),0x401080);eq(0)
        emit("8b04259810400025") # st_mode at +24
        code.extend(struct.pack("<I",0o170000))
        emit("3d");code.extend(struct.pack("<I",0o120000));fail("0f85")
        call(87,ptr("/bin/relative"));eq(0)
        opencheck("/bin/relative",None)
        opencheck("/tmp/l6-guest",b"GUES")
    if mode=="seed":
        link("/tmp/l6-guest","/var/imagenes/l6-layer/base-link")
        link("/tmp/l6-guest","/var/imagenes/l6-layer/rename-link")
        link("/tmp/l6-guest","/var/imagenes/l6-layer/delete-link")
        link("/tmp/l6-guest","/var/imagenes/l6-layer/upper-link")
    elif mode=="layer":
        opencheck("/base-link",b"GUES")
        call(82,ptr("/rename-link"),ptr("/renamed"));eq(0)
        call(89,ptr("/renamed"),0x401000,64);eq(len("/tmp/l6-guest"))
        opencheck("/renamed",b"GUES")
        opencheck("/rename-link",None)
        call(87,ptr("/delete-link"));eq(0)
        opencheck("/delete-link",None)
        call(87,ptr("/upper-link"));eq(0)
        link("/tmp/l6-upper","/upper-link")
        opencheck("/upper-link",b"UPPE")
    elif mode=="sibling":
        for name in ("/base-link","/rename-link","/delete-link","/upper-link"):
            opencheck(name,b"GUES")
        opencheck("/renamed",None)
    elif mode=="volume":
        link("/datos/marker","/bin/vol-link")
        opencheck("/bin/vol-link",b"VOLU")
        link("/tmp/l6-guest","/datos/back")
        opencheck("/datos/back",b"GUES")
        link("../../tmp/l6-host-only","/datos/escape")
        opencheck("/datos/escape",None)
        link("marker","/datos/local")
        opencheck("/datos/local",b"VOLU")
    elif mode=="oci-hardlink":
        call(4,ptr("/bin/real"),0x401080);eq(0)
        call(4,ptr("/bin/hard"),0x401180);eq(0)
        emit("488b042588104000483b042588114000");fail("0f85")
        emit("48833c259010400002");fail("0f85")
        emit("48833c259011400002");fail("0f85")
        opencheck("/bin/real",b"GUES")
        opencheck("/bin/hard",b"GUES")
    elif mode=="hardlink":
        call(86,ptr("/tmp/l6-guest"),ptr("/bin/hard"));eq(0)
        call(4,ptr("/tmp/l6-guest"),0x401080);eq(0)
        call(4,ptr("/bin/hard"),0x401180);eq(0)
        emit("488b042588104000483b042588114000");fail("0f85")
        emit("48833c259010400002");fail("0f85")
        emit("48833c259011400002");fail("0f85")
        call(2,ptr("/bin/hard"),513,0)
        emit("4885c0");fail("0f88");emit("4989c4")
        imm("b8",1);emit("4489e7");imm("be",ptr("EDIT"));imm("ba",4);emit("0f05");eq(4)
        imm("b8",74);emit("4489e70f05");eq(0)
        imm("b8",3);emit("4489e70f05");eq(0)
        opencheck("/tmp/l6-guest",b"EDIT")
        call(87,ptr("/bin/hard"));eq(0)
        opencheck("/tmp/l6-guest",b"EDIT")
        call(4,ptr("/tmp/l6-guest"),0x401080);eq(0)
        emit("48833c259010400001");fail("0f85")
        call(86,ptr("/tmp"),ptr("/bin/baddir"));eq(-1)
        call(86,ptr("/tmp/l6-host-only"),ptr("/bin/escape"));eq(-2)
    elif mode=="volume-reopen":
        opencheck("/nuevo/local",b"VOLU")
        opencheck("/nuevo/escape",None)
        call(89,ptr("/nuevo/back"),0x401000,64);eq(len("/tmp/l6-guest"))
    else:
        scope()
    msg="SYMLINK_"+mode.upper().replace("-","_")+"_OK\n"
    call(1,1,ptr(msg),len(msg));eq(len(msg))
    call(60,0)
    failure=len(code)
    call(60,1)
    emit("0f0b")
    for p in fixes:struct.pack_into("<i",code,p,failure-p-4)
    assert 0x200+len(code)<0xa00, len(code)
    assert pos<0x1000
    data[0x200:0x200+len(code)]=code
    return data

(out/"pie-linux-symlink").write_bytes(linux_symlink_fixture())
for mode in ("seed","layer","sibling","volume","volume-reopen","hardlink","oci-hardlink"):
    (out/("pie-linux-symlink-"+mode)).write_bytes(linux_symlink_fixture(mode))

# L7: private mapping, exact placement, collision and unmap.
def linux_mmap_fixture():
    data=linux_static()
    code=bytearray()
    fixes=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n&0xffffffff))
    def fail(op="0f85"):emit(op);fixes.append(len(code));code.extend(bytes(4))
    def eq(n):emit("483d");code.extend(struct.pack("<i",n));fail()
    def mmap(flags,fd,fixed=False):
        imm("b8",9)
        if fixed:emit("48bf");code.extend(struct.pack("<Q",0x1000000000))
        else:emit("31ff")
        imm("be",4096);imm("ba",3);imm("41ba",flags)
        if fd=="saved":emit("4d89e0")
        else:emit("49c7c0ffffffff")
        emit("4531c90f05")
    mmap(0x100022,-1,True)
    emit("48b900000000100000004839c8");fail()
    emit("c6005a")
    mmap(0x100022,-1,True);eq(-17)
    emit("48bf0000000010000000");imm("b8",11);imm("be",4096);emit("0f05");eq(0)
    imm("b8",2);imm("bf",0x400800);emit("31f631d20f054885c0");fail("0f88");emit("4989c4")
    mmap(2,"saved")
    emit("4885c0");fail("0f88")
    emit("4989c5813847554553");fail()
    emit("80781000");fail()
    emit("c60058")
    imm("b8",3);emit("4489e70f05");eq(0)
    imm("b8",11);emit("4c89ef");imm("be",4096);emit("0f05");eq(0)
    imm("b8",1);imm("bf",1);imm("be",0x400820);imm("ba",14);emit("0f05");eq(14)
    imm("b8",60);emit("31ff0f05")
    end=len(code);imm("b8",60);imm("bf",1);emit("0f050f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,end-pos-4)
    assert 0x200+len(code)<0x800
    data[0x200:0x200+len(code)]=code
    path=b"/tmp/l7-mmap\0"
    data[0x800:0x800+len(path)]=path
    data[0x820:0x82e]=b"L7_MMAP_OK!!!\n"
    return data
(out/"pie-linux-mmap").write_bytes(linux_mmap_fixture())

# L9: exec failure must leave the original process intact; a successful exec
# replaces the image and never returns. The new image validates argv and envp.
def linux_exec_fixture(target):
    data=linux_static()
    data.extend(bytes(max(0,0x1400-len(data))))
    struct.pack_into("<QQ",data,64+56+32,len(data)-0x1000,len(data)-0x1000)
    code=bytearray()
    fixes=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n&0xffffffff))
    def fail():emit("0f85");fixes.append(len(code));code.extend(bytes(4))
    if target:
        emit("48833c2402");fail() # argc
        emit("488b4424108138534f534f");fail() # argv[1] = SOSO
        emit("488b44242081384b3d4f4b");fail() # env[0] = K=OK
        imm("b8",1);imm("bf",1);imm("be",0x400900);imm("ba",11);emit("0f05")
        imm("b8",60);emit("31ff0f05")
        data[0x900:0x90b]=b"L9_EXEC_OK\n"
    else:
        imm("b8",59);imm("bf",0x400900);imm("be",0x401200);imm("ba",0x401220);emit("0f054883f8fe");fail()
        imm("b8",59);imm("bf",0x400940);imm("be",0x401200);imm("ba",0x401220);emit("0f05")
        for off,value in [(0x900,b"/tmp/no-l9\0"),(0x940,b"/tmp/pie-linux-exec-target\0"),
                          (0x980,b"SOSO\0"),(0x990,b"K=OK\0")]:
            data[off:off+len(value)]=value
        struct.pack_into("<QQQ",data,0x1200,0x400940,0x400980,0)
        struct.pack_into("<QQ",data,0x1220,0x400990,0)
    end=len(code);imm("b8",60);imm("bf",1);emit("0f050f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,end-pos-4)
    data[0x200:0x200+len(code)]=code
    return data
(out/"pie-linux-exec").write_bytes(linux_exec_fixture(False))
(out/"pie-linux-exec-target").write_bytes(linux_exec_fixture(True))

# L10: Linux wire signal mask, pending default signal, ignore and unblock.
def linux_signal_fixture():
    data=linux_static()
    data.extend(bytes(max(0,0x1400-len(data))))
    struct.pack_into("<QQ",data,64+56+32,len(data)-0x1000,len(data)-0x1000)
    struct.pack_into("<Q",data,0x1200,1<<9) # SIGUSR1 = 10
    struct.pack_into("<QQQQ",data,0x1240,1,0,0,0) # SIG_IGN
    code=bytearray()
    fixes=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n&0xffffffff))
    def fail():emit("0f85");fixes.append(len(code));code.extend(bytes(4))
    def call(n,a=0,b=0,c=0,d=0):
        imm("b8",n);imm("bf",a);imm("be",b);imm("ba",c);imm("41ba",d);emit("0f05")
    def eq(n):emit("483d");code.extend(struct.pack("<i",n));fail()
    call(14,0,0x401200,0x401208,8);eq(0)
    emit("48833c250812400000");fail() # previous mask zero
    call(39);emit("4989c4")
    imm("b8",62);emit("4489e7");imm("be",10);emit("0f05");eq(0)
    call(127,0x401210,8);eq(0)
    emit("48813c251012400000020000");fail() # pending SIGUSR1
    call(13,10,0x401240,0x401260,8);eq(0)
    call(127,0x401210,8);eq(0)
    emit("48833c251012400000");fail() # ignore clears pending
    call(14,1,0x401200,0x401208,8);eq(0)
    emit("48813c250812400000020000");fail()
    imm("b8",62);emit("4489e7");imm("be",10);emit("0f05");eq(0)
    call(13,9,0x401240,0,8);eq(-22)
    call(1,1,0x400900,14);eq(14)
    call(60)
    end=len(code);call(60,1);emit("0f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,end-pos-4)
    data[0x200:0x200+len(code)]=code
    data[0x900:0x90e]=b"L10_SIGNAL_OK\n"
    return data
(out/"pie-linux-signal").write_bytes(linux_signal_fixture())

# L11: null EOF, zero data, discarded writes, proc self only, stat wire mode.
def linux_virtual_fixture():
    data=linux_static()
    data.extend(bytes(max(0,0x1400-len(data))))
    struct.pack_into("<QQ",data,64+56+32,len(data)-0x1000,len(data)-0x1000)
    code=bytearray()
    fixes=[]
    def emit(s):code.extend(bytes.fromhex(s))
    def imm(op,n):emit(op);code.extend(struct.pack("<I",n&0xffffffff))
    def fail(op="0f85"):emit(op);fixes.append(len(code));code.extend(bytes(4))
    def call(n,a=0,b=0,c=0):
        imm("b8",n);imm("bf",a);imm("be",b);imm("ba",c);emit("0f05")
    def eq(n):emit("483d");code.extend(struct.pack("<i",n));fail()
    def op(path,acc):
        call(2,path,acc);emit("4885c0");fail("0f88");emit("4989c4")
    def fdcall(n,b=0,c=0):
        imm("b8",n);emit("4489e7");imm("be",b);imm("ba",c);emit("0f05")
    op(0x400900,2)
    fdcall(0,0x401200,16);eq(0)
    fdcall(1,0x400900,9);eq(9)
    fdcall(5,0x401240);eq(0)
    emit("813c2558124000b6210000");fail() # character device 020666
    fdcall(3);eq(0)
    op(0x400920,0)
    emit("c7042500124000ffffffff")
    fdcall(0,0x401200,4);eq(4)
    emit("833c250012400000");fail()
    fdcall(1,0x400920,4);eq(-9)
    fdcall(3);eq(0)
    op(0x400940,0)
    fdcall(0,0x401200,16);eq(16)
    emit("813c25001240004e616d65");fail()
    fdcall(3);eq(0)
    call(2,0x400940,1);eq(-13)
    call(1,1,0x400980,15);eq(15)
    call(60)
    end=len(code);call(60,1);emit("0f0b")
    for pos in fixes:struct.pack_into("<i",code,pos,end-pos-4)
    data[0x200:0x200+len(code)]=code
    for off,value in [(0x900,b"/dev/null\0"),(0x920,b"/dev/zero\0"),
                      (0x940,b"/proc/self/status\0"),(0x980,b"L11_VIRTUAL_OK\n")]:
        data[off:off+len(value)]=value
    return data
(out/"pie-linux-virtual").write_bytes(linux_virtual_fixture())
