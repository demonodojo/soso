#!/usr/bin/env bash
# Disposable, opt-in host transport/NV persistence fixture. No real TPM.
#
# With SOSO_BOOT_ROOT_DIR it only provisions the disks and the TPM of the QEMU
# test of the encrypted root. That directory gives pool-device, custody-device,
# boot-pcr4 and boot-pcr11 (32 bytes each), boot-blocks (size of the volume, in
# decimal) and boot-tree (what the root holds), and receives the result.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
for tool in swtpm tpm2_nvdefine tpm2_nvextend cargo; do
    command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 1; }
done
dir="$(mktemp -d /tmp/soso-swtpm.XXXXXXXX)"
pid=""
stop() {
    if [[ -n "$pid" ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" || true
        pid=""
    fi
}
cleanup() { stop; rm -rf -- "$dir"; }
trap cleanup EXIT
mkdir "$dir/state"
for name in identity auth-a auth-b init-a init-b pool-device data-key; do
    head -c 32 /dev/urandom > "$dir/$name"
done
start() {
    rm -f -- "$dir/tpm.sock" "$dir/tpm.sock.ctrl"
    swtpm socket --tpm2 --tpmstate "dir=$dir/state" \
      --server "type=unixio,path=$dir/tpm.sock" \
      --ctrl "type=unixio,path=$dir/tpm.sock.ctrl" \
      --flags not-need-init,startup-clear >"$dir/swtpm.log" 2>&1 &
    pid=$!
    for _ in $(seq 1 200); do
        kill -0 "$pid" || { cat "$dir/swtpm.log" >&2; exit 1; }
        if [[ -S "$dir/tpm.sock" && -S "$dir/tpm.sock.ctrl" ]]; then return; fi
        sleep 0.05
    done
    cat "$dir/swtpm.log" >&2
    exit 1
}
for i in {0..6}; do
    for kind in auth init; do head -c 32 /dev/urandom > "$dir/$kind-p$i"; done
done
# Independent disposable credentials for the full custody placement test.
for name in custody-device media-data-key media-sign-ed media-sign-pq; do
    head -c 32 /dev/urandom > "$dir/$name"
done
for i in {0..20}; do
    for kind in auth init; do head -c 32 /dev/urandom > "$dir/$kind-m$i"; done
done
# Mount, inventory and auxiliary selector of an OTA session, for each of
# the two tests which open one (x: selector, y: admission).
for set in x y; do for i in {0..8}; do
    for kind in auth init; do head -c 32 /dev/urandom > "$dir/$kind-$set$i"; done
done; done
for i in {0..10}; do
    for kind in root protector; do head -c 32 /dev/urandom > "$dir/media-$kind-$i"; done
    head -c 64 /dev/urandom > "$dir/media-seed-$i"
done
if [[ -n "${SOSO_BOOT_ROOT_DIR:-}" ]]; then
    for name in pool-device custody-device boot-pcr4 boot-pcr11; do
        [[ "$(stat -c %s "$SOSO_BOOT_ROOT_DIR/$name")" == 32 ]] || { echo "bad $name" >&2; exit 1; }
        cp -- "$SOSO_BOOT_ROOT_DIR/$name" "$dir/$name"
    done
    [[ -s "$SOSO_BOOT_ROOT_DIR/boot-tree/bin/init" ]] || { echo "bad boot-tree" >&2; exit 1; }
    cp -- "$SOSO_BOOT_ROOT_DIR/boot-blocks" "$dir/boot-blocks"
    # The modes say which files are programs and which are secrets.
    cp -r --preserve=mode -- "$SOSO_BOOT_ROOT_DIR/boot-tree" "$dir/boot-tree"
fi
start
# Every command explicitly addresses the private emulator; never default
# to a resource-manager device or discover hardware from the host.
tcti="swtpm:path=$dir/tpm.sock"
for role in a b; do
    case "$role" in a) index=0x01501234;; b) index=0x01501235;; esac
    auth="hex:$(od -An -v -tx1 "$dir/auth-$role" | tr -d ' \n')"
    tpm2_nvdefine -T "$tcti" -C o -s 32 -g sha256 \
        -a 'nt=extend|authread|authwrite' -p "$auth" "$index"
    tpm2_nvextend -T "$tcti" -C "$index" -P "$auth" -i "$dir/init-$role" "$index"
done
for i in {0..6}; do
    index=$(printf '0x%08x' "$((0x01501240+i))")
    auth="hex:$(od -An -v -tx1 "$dir/auth-p$i" | tr -d ' \n')"
    tpm2_nvdefine -T "$tcti" -C o -s 32 -g sha256 \
        -a 'nt=extend|authread|authwrite' -p "$auth" "$index"
    tpm2_nvextend -T "$tcti" -C "$index" -P "$auth" -i "$dir/init-p$i" "$index"
done
for i in {0..20}; do
    index=$(printf '0x%08x' "$((0x01501260+i))")
    auth="hex:$(od -An -v -tx1 "$dir/auth-m$i" | tr -d ' \n')"
    tpm2_nvdefine -T "$tcti" -C o -s 32 -g sha256 \
        -a 'nt=extend|authread|authwrite' -p "$auth" "$index"
    tpm2_nvextend -T "$tcti" -C "$index" -P "$auth" -i "$dir/init-m$i" "$index"
done
for set in x y; do for i in {0..8}; do
    case "$set" in x) base=0x01501280;; y) base=0x01501290;; esac
    index=$(printf '0x%08x' "$((base+i))")
    auth="hex:$(od -An -v -tx1 "$dir/auth-$set$i" | tr -d ' \n')"
    tpm2_nvdefine -T "$tcti" -C o -s 32 -g sha256 \
        -a 'nt=extend|authread|authwrite' -p "$auth" "$index"
    tpm2_nvextend -T "$tcti" -C "$index" -P "$auth" -i "$dir/init-$set$i" "$index"
done; done
export SOSO_SWTPM_FIXTURE_DIR="$dir"
# The custody test nests the largest unoptimized frames on a test thread.
export RUST_MIN_STACK=33554432
if [[ -n "${SOSO_BOOT_ROOT_DIR:-}" ]]; then
    SOSO_SWTPM_FIXTURE_PHASE=write cargo test --locked -p soso-secrets --features host-tpm,a2-confirmation \
        swtpm_custody_media_genesis_resumes_and_recovers -- --ignored --test-threads=1
    [[ -s "$dir/boot-custody.img" ]] || { echo "nothing was provisioned" >&2; exit 1; }
    tpm2_shutdown -T "$tcti" -c
    stop
    cp -r -- "$dir/state" "$SOSO_BOOT_ROOT_DIR/state"
    for name in boot-custody.img media-primary.img media-primary-before-write.img \
        boot-root-recovery; do
        cp -- "$dir/$name" "$SOSO_BOOT_ROOT_DIR/$name"
    done
    exit 0
fi
SOSO_SWTPM_FIXTURE_PHASE=write cargo test --locked -p soso-secrets --features host-tpm,a2-confirmation \
    swtpm_ -- --ignored --test-threads=1
stop
start
SOSO_SWTPM_FIXTURE_PHASE=recover cargo test --locked -p soso-secrets --features host-tpm,a2-confirmation \
    swtpm_ -- --ignored --test-threads=1
