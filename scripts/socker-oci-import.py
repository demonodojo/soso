#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Convert a local OCI image layout into a native Socker image (host tool)."""
import argparse
import ctypes
import errno
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import stat
import tarfile
import tempfile
from pathlib import Path

MAX_BLOB = 512 * 1024 * 1024
MAX_EXPANDED = 1024 * 1024 * 1024
MAX_METADATA = 8 * 1024 * 1024
MAX_IMAGE_COMPRESSED = 1024 * 1024 * 1024
MAX_IMAGE_EXPANDED = 2 * 1024 * 1024 * 1024
MAX_IMAGE_ENTRIES = 100_000
MAX_IMAGE_COMPONENTS = 1_000_000
MAX_LAYERS = 128
MAX_DEPTH = 64
MAX_PATH_BYTES = 4096
MAX_LINKS = 16_384
MAX_LINK_SCANS = 10_000_000
MANIFEST = "application/vnd.oci.image.manifest.v1+json"
CONFIG = "application/vnd.oci.image.config.v1+json"
LAYER = "application/vnd.oci.image.layer.v1.tar"


def read_layout_file(layout, components, limit):
    # OCI layouts are untrusted local inputs. Refuse symlinks in every
    # relative component and special files (including blocking FIFOs).
    directory = os.open(layout, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for component in components[:-1]:
            child = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW,
                            dir_fd=directory)
            os.close(directory)
            directory = child
        fd = os.open(components[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                     dir_fd=directory)
        with os.fdopen(fd, "rb") as stream:
            st = os.fstat(stream.fileno())
            if not stat.S_ISREG(st.st_mode) or st.st_size > limit:
                raise ValueError("OCI layout entry is not a bounded regular file")
            data = stream.read(limit + 1)
            if len(data) > limit:
                raise ValueError("OCI layout entry exceeds limit")
            return data
    finally:
        os.close(directory)


def blob(layout, desc, limit=None):
    digest = desc["digest"]
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("unsupported digest")
    size = desc["size"]
    limit = MAX_BLOB if limit is None else min(limit, MAX_BLOB)
    if type(size) is not int or not 0 <= size <= limit:
        raise ValueError("invalid blob size")
    data = read_layout_file(layout, ("blobs", "sha256", digest[7:]), size)
    if len(data) != size or hashlib.sha256(data).hexdigest() != digest[7:]:
        raise ValueError("blob integrity failure: " + digest)
    return data


def parts(name):
    if name.startswith("/") or "\x00" in name or len(name.encode()) > MAX_PATH_BYTES:
        raise ValueError("unsafe path")
    p = tuple(x for x in name.split("/") if x not in ("", "."))
    if len(p) > MAX_DEPTH:
        raise ValueError("OCI path nesting limit")
    if any(x == ".." or x == ".socker-ocultos" or
           len(x.encode()) > 255 or any(ord(c) < 32 for c in x) for x in p):
        raise ValueError("unsafe path: " + name)
    if p and p[0] == "models":
        raise ValueError("/models is reserved by Soso")
    return p


def remove(path):
    if path.is_dir():
        shutil.rmtree(path)
    elif path.exists():
        path.unlink()


def ensure_dir(path, root):
    if path == root:
        return
    ensure_dir(path.parent, root)
    if path.exists() and not path.is_dir():
        path.unlink()
    path.mkdir(exist_ok=True)


def charge(budget, key, amount, limit):
    budget[key] = budget.get(key, 0) + amount
    if budget[key] > limit:
        raise ValueError("OCI image budget exceeded: " + key)


def apply_layer(root, data, media, diff_id, links=None, budget=None):
    if budget is None:
        budget = {}
    remaining = min(MAX_EXPANDED, MAX_IMAGE_EXPANDED - budget.get("expanded", 0))
    if media == LAYER + "+gzip":
        with gzip.GzipFile(fileobj=io.BytesIO(data)) as stream:
            data = stream.read(remaining + 1)
    elif media != LAYER:
        raise ValueError("unsupported layer media type: " + media)
    if len(data) > remaining:
        raise ValueError("expanded layer or image too large")
    charge(budget, "expanded", len(data), MAX_IMAGE_EXPANDED)
    if diff_id != "sha256:" + hashlib.sha256(data).hexdigest():
        raise ValueError("layer diff_id mismatch")
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as archive:
        entries = []
        seen = set()
        for member in archive:
            charge(budget, "entries", 1, MAX_IMAGE_ENTRIES)
            p = parts(member.name)
            charge(budget, "components", len(p), MAX_IMAGE_COMPONENTS)
            if member.size < 0 or member.issparse():
                raise ValueError("sparse or invalid tar entry")
            if member.isreg():
                if member.size > MAX_EXPANDED:
                    raise ValueError("oversized tar entry")
                charge(budget, "payload", member.size, MAX_IMAGE_EXPANDED)
            if not p:
                if not member.isdir():
                    raise ValueError("non-directory root entry")
                continue
            if p in seen:
                raise ValueError("duplicate tar path")
            seen.add(p)
            if not (member.isdir() or member.isreg() or (links is not None and (member.issym() or member.islnk()))):
                raise ValueError("unsupported link or special file: " + member.name)
            if p[-1].startswith(".wh.") and (not member.isreg() or member.size != 0):
                raise ValueError("invalid whiteout")
            entries.append((p, member))
        def forget(p):
            if links is not None:
                charge(budget, "link scans", len(links), MAX_LINK_SCANS)
                for key in list(links):
                    if key[:len(p)] == p:
                        del links[key]
        def check_parent(p):
            if links is not None and any(p[:n] in links for n in range(1,len(p))):
                raise ValueError("layer path traverses symbolic link")
        # Whiteouts only hide LOWER layers, regardless of tar entry order.
        for p, member in entries:
            if not p[-1].startswith(".wh."):
                continue
            check_parent(p)
            parent = root.joinpath(*p[:-1])
            if p[-1] == ".wh..wh..opq":
                if links is not None:
                    charge(budget, "link scans", len(links), MAX_LINK_SCANS)
                    for key in list(links):
                        if key[:len(p)-1] == p[:-1] and len(key) >= len(p):
                            del links[key]
                if parent.is_dir():
                    for child in parent.iterdir():
                        remove(child)
            else:
                target = p[-1][4:]
                if target in ("", ".", "..", ".socker-ocultos"):
                    raise ValueError("invalid whiteout target")
                forget(p[:-1]+(target,))
                remove(parent / target)
        for p, member in entries:
            if p[-1].startswith(".wh."):
                continue
            check_parent(p)
            path = root.joinpath(*p)
            if links is not None:
                if member.isdir():
                    links.pop(p,None)
                else:
                    forget(p)
            if member.islnk():
                target = parts(member.linkname)
                if (not target or target[:len(p)] == p or p[:len(target)] == target
                        or target in links):
                    raise ValueError('invalid hard link target')
                check_parent(target)
                source = root.joinpath(*target)
                if not source.is_file() or source.stat().st_size > 1024 * 1024:
                    raise ValueError('hard link target must be an existing regular file <= 1 MiB')
                ensure_dir(path.parent, root)
                remove(path)
                os.link(source, path)
                continue
            if member.issym():
                target=member.linkname
                if not target or len(target.encode())>4096 or '\x00' in target:
                    raise ValueError('invalid symbolic link target')
                ensure_dir(path.parent,root)
                remove(path)
                links[p]=target
                if len(links) > MAX_LINKS:
                    raise ValueError("too many symbolic links")
                continue
            if member.isdir():
                ensure_dir(path, root)
                if path != root:
                    path.chmod(member.mode & 0o755 | 0o700)
            else:
                ensure_dir(path.parent, root)
                remove(path)
                with archive.extractfile(member) as src, path.open("xb") as dst:
                    shutil.copyfileobj(src, dst)
                    # SosoFS v12 honours the execute bits. Never setuid, setgid
                    # or writable by others; the owner can always rewrite it.
                    os.fchmod(dst.fileno(), member.mode & 0o755 | 0o600)


def write_hardlinks(root, stage):
    # Recalculate groups from surviving inodes after whiteouts and replacements.
    groups = {}
    for path in sorted(root.rglob("*")):
        if path.is_file():
            st = path.stat()
            if st.st_nlink > 1:
                groups.setdefault((st.st_dev, st.st_ino), []).append(path)
    records = []
    for group in groups.values():
        if len(group) < 2:
            continue
        target = group[0].relative_to(root).as_posix()
        for alias in group[1:]:
            name = alias.relative_to(root).as_posix()
            if max(len(name.encode()), len(target.encode())) > 256:
                raise ValueError("hard link path exceeds guest limit")
            records.append(name.encode().hex() + " " + target.encode().hex())
            alias.unlink()
    if records:
        payload = "\n".join(["SOCKER-HARDLINKS v1"] + sorted(records)) + "\n"
        if len(payload) > 16 * 1024 * 1024:
            raise ValueError("hard link manifest too large")
        (stage / "socker-hardlinks.txt").write_text(payload, encoding="ascii")


def metadata(name, config):
    c = config.get("config")
    if c is None:
        c = {}
    if not isinstance(c, dict):
        raise ValueError("invalid OCI config object")
    if c.get("User") not in (None, "", "0", "0:0", "root"):
        raise ValueError("Soso does not support OCI users")
    if c.get("Volumes"):
        raise ValueError("OCI volumes require explicit Socker configuration")
    def strings(key):
        value = c.get(key)
        if value is None:
            value = []
        if not isinstance(value, list) or not all(isinstance(s, str) for s in value):
            raise ValueError("invalid " + key)
        return value
    argv = strings("Entrypoint") + strings("Cmd")
    env = strings("Env")
    cwd = c.get("WorkingDir")
    if cwd is None or cwd == "":
        cwd = "/"
    if not isinstance(cwd, str):
        raise ValueError("invalid WorkingDir")
    if not argv or not argv[0].startswith("/") or not cwd.startswith("/"):
        raise ValueError("absolute command and working directory required")
    for path in (argv[0], cwd):
        if path != "/" and ("/" + "/".join(parts(path[1:]))) != path:
            raise ValueError("non-normalized configuration path")
    if any(not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*=.*", e) for e in env):
        raise ValueError("invalid environment")
    keys = [e.split("=", 1)[0] for e in env]
    if len(set(keys)) != len(keys):
        raise ValueError("duplicate environment key")
    if any(any(ch in s for ch in "\r\n\x00") for s in argv + env + [cwd]):
        raise ValueError("configuration cannot be represented in Socker manifest")
    return "\n".join(["SOCKER v1", "nombre=" + name, "base=vacia",
                      "comando=" + argv[0]] +
                     ["arg=" + a for a in argv[1:]] +
                     ["env=" + e for e in env] + ["cwd=" + cwd, ""])


def resolve_link(root, path, links):
    pending=list(path)
    done=[]
    count=0
    while pending:
        comp=pending.pop(0)
        if comp in ("","."):
            continue
        if comp=="..":
            if done:
                done.pop()
            continue
        done.append(comp)
        key=tuple(done)
        if key in links:
            count+=1
            if count>40:
                raise ValueError("symbolic link cycle")
            target=links[key]
            done.pop()
            if target.startswith("/"):
                done=[]
            pending=target.split("/")+pending
        elif pending and not root.joinpath(*done).is_dir():
            raise ValueError("non-directory link component")
        if len("/".join(done))>4096 or sum(len(s)+1 for s in pending)>4096:
            raise ValueError("expanded link path too long")
    parts("/".join(done))
    return root.joinpath(*done)


def mark_linux_elfs(root, command, links):
    # OCI platform is the explicit opt-in; do not infer ABI for native images.
    # No links or special files have been admitted by apply_layer.
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        with path.open("r+b") as f:
            head = f.read(64)
            if not head.startswith(b"\x7fELF"):
                continue
            if (len(head) != 64 or head[4:7] != b"\x02\x01\x01"
                    or head[18:20] != b"\x3e\x00"
                    or head[7] not in (0, 3)):
                raise ValueError("unsupported Linux ELF: " + str(path.relative_to(root)))
            if head[16:18] in (b"\x02\x00", b"\x03\x00"):
                f.seek(7)
                f.write(b"\x03")
    entry = resolve_link(root, parts(command[1:]), links)
    if not entry.is_file():
        raise ValueError("Linux entrypoint absent")
    with entry.open("rb") as f:
        h = f.read(64)
    if not h.startswith(b"\x7fELF\x02\x01\x01\x03") or h[16:18] not in (b"\x02\x00", b"\x03\x00"):
        raise ValueError("Linux entrypoint must be a marked ELF executable")


def publish_no_replace(stage, dest):
    """Atomic no-clobber publication on Linux; never fall back to rename."""
    libc = ctypes.CDLL(None, use_errno=True)
    rename = getattr(libc, "renameat2", None)
    if rename is None:
        raise OSError(errno.ENOSYS, "atomic no-replace publication unavailable")
    rename.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int,
                       ctypes.c_char_p, ctypes.c_uint]
    rename.restype = ctypes.c_int
    # AT_FDCWD and RENAME_NOREPLACE. Both names are on the same filesystem.
    if rename(-100, os.fsencode(stage), -100, os.fsencode(dest), 1) != 0:
        code = ctypes.get_errno()
        if code == errno.EEXIST:
            raise ValueError("destination already exists")
        raise OSError(code, os.strerror(code), str(dest))


def convert(layout, dest, tag=None, allow_linux=False, expected_digest=None):
    if expected_digest is not None and not re.fullmatch(r"sha256:[0-9a-f]{64}", expected_digest):
        raise ValueError("invalid expected manifest digest")
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}", dest.name):
        raise ValueError("invalid Socker image name")
    if dest.exists() or dest.is_symlink():
        raise ValueError("destination already exists")
    if json.loads(read_layout_file(layout, ("oci-layout",), MAX_METADATA))["imageLayoutVersion"] != "1.0.0":
        raise ValueError("unsupported OCI layout")
    index = json.loads(read_layout_file(layout, ("index.json",), MAX_METADATA))
    if index.get("schemaVersion") != 2:
        raise ValueError("invalid OCI index")
    candidates = [d for d in index["manifests"] if
                  (tag is None or d.get("annotations", {}).get("org.opencontainers.image.ref.name") == tag)
                  and (expected_digest is None or d.get("digest") == expected_digest)]
    if len(candidates) != 1 or candidates[0]["mediaType"] != MANIFEST:
        raise ValueError("select exactly one OCI image manifest (nested indexes unsupported)")
    manifest_bytes = blob(layout, candidates[0], MAX_METADATA)
    verified_digest = "sha256:" + hashlib.sha256(manifest_bytes).hexdigest()
    manifest = json.loads(manifest_bytes)
    if manifest.get("schemaVersion") != 2 or manifest["config"]["mediaType"] != CONFIG:
        raise ValueError("unsupported manifest")
    config = json.loads(blob(layout, manifest["config"], MAX_METADATA))
    platform = (config.get("os"), config.get("architecture"))
    linux = platform == ("linux", "amd64")
    if platform != ("soso", "amd64") and not (linux and allow_linux):
        raise ValueError("native soso/amd64 or explicit --allow-linux linux/amd64 required")
    meta = metadata(dest.name, config)
    rootfs = config["rootfs"]
    layers = manifest["layers"]
    if rootfs["type"] != "layers" or len(rootfs["diff_ids"]) != len(layers):
        raise ValueError("invalid rootfs")
    if len(layers) > MAX_LAYERS:
        raise ValueError("too many OCI layers")
    budget = {}
    for desc in layers:
        size = desc["size"]
        if type(size) is not int or not 0 <= size <= MAX_BLOB:
            raise ValueError("invalid layer size")
        charge(budget, "compressed", size, MAX_IMAGE_COMPRESSED)
    # Stage beside destination; do not publish partial or failed imports.
    with tempfile.TemporaryDirectory(prefix=".oci-", dir=dest.parent) as tmp:
        stage = Path(tmp) / "image"
        root = stage / "rootfs"
        root.mkdir(parents=True)
        links = {}
        for desc, diff in zip(layers, rootfs["diff_ids"]):
            apply_layer(root, blob(layout, desc), desc["mediaType"], diff, links, budget)
        if linux:
            settings = config.get("config") or {}
            command = (settings.get("Entrypoint") or []) + (settings.get("Cmd") or [])
            mark_linux_elfs(root, command[0], links)
        if links:
            # Regular-file transport: guest installer recreates actual inodes.
            lines=["SOCKER-LINKS v1"]
            for p,target in sorted(links.items()):
                lines.append("/".join(p).encode().hex()+" "+target.encode().hex())
            payload = "\n".join(lines) + "\n"
            if len(payload) > 16 * 1024 * 1024:
                raise ValueError("symbolic link manifest too large")
            (stage/"socker-links.txt").write_text(payload,encoding="ascii")
        write_hardlinks(root, stage)
        (stage / "socker-image.txt").write_text(meta, encoding="utf-8")
        # Host provenance only: the flattened/ELF-marked tree is not an OCI
        # blob. A guest must not trust a copied provenance file as proof.
        provenance = dict(version=1, manifest_digest=verified_digest,
                          config_digest=manifest["config"]["digest"],
                          layer_digests=[d["digest"] for d in layers],
                          layer_sizes=[d["size"] for d in layers],
                          platform=dict(os=platform[0], architecture=platform[1]),
                          linux_elf_marked=linux)
        (stage / "socker-oci-provenance.json").write_text(
            json.dumps(provenance, sort_keys=True) + "\n", encoding="utf-8")
        publish_no_replace(stage, dest)
    return verified_digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--tag")
    parser.add_argument("--digest", help="require this exact verified OCI manifest sha256 digest")
    parser.add_argument("--allow-linux", action="store_true", help="experimental marked Linux ELF import")
    args = parser.parse_args()
    try:
        convert(args.layout, args.destination, args.tag, args.allow_linux, args.digest)
    except (OSError, ValueError, KeyError, TypeError, tarfile.TarError, EOFError) as exc:
        parser.exit(1, f"OCI import: {exc}\n")


if __name__ == "__main__":
    main()
