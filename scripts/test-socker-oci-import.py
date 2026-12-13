# SPDX-License-Identifier: GPL-2.0-only
import gzip
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("oci", Path(__file__).with_name("socker-oci-import.py"))
oci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(oci)


def tar(files):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as archive:
        for name, value in files.items():
            entry = tarfile.TarInfo(name)
            entry.size = len(value)
            archive.addfile(entry, io.BytesIO(value))
    return out.getvalue()


class ImportTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.layout = self.base / "layout"
        (self.layout / "blobs/sha256").mkdir(parents=True)
        (self.layout / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
        self.dest = self.base / "demo"

    def blob(self, data, media):
        if not isinstance(data, bytes):
            data = json.dumps(data).encode()
        digest = hashlib.sha256(data).hexdigest()
        (self.layout / "blobs/sha256" / digest).write_bytes(data)
        return dict(digest="sha256:" + digest, size=len(data), mediaType=media)

    def image(self, layers, os="soso"):
        descs = [self.blob(gzip.compress(layer), oci.LAYER + "+gzip") for layer in layers]
        config = self.blob(dict(os=os, architecture="amd64",
            config=dict(Entrypoint=["/bin/echo"], Cmd=["hello world"], Env=["A=B"], WorkingDir="/"),
            rootfs=dict(type="layers", diff_ids=["sha256:" + hashlib.sha256(x).hexdigest() for x in layers])), oci.CONFIG)
        manifest = self.blob(dict(schemaVersion=2, config=config, layers=descs), oci.MANIFEST)
        (self.layout / "index.json").write_text(json.dumps(dict(schemaVersion=2, manifests=[manifest])))
        return descs

    def test_layers_and_defaults(self):
        self.image([tar({"bin/echo": b"native", "old": b"x", "d/old": b"x"}),
                    tar({"new": b"y", ".wh.old": b"", "d/new": b"z", "d/.wh..wh..opq": b""})])
        oci.convert(self.layout, self.dest)
        root = self.dest / "rootfs"
        self.assertFalse((root / "old").exists())
        self.assertFalse((root / "d/old").exists())
        self.assertEqual((root / "d/new").read_bytes(), b"z")
        self.assertIn("arg=hello world\n", (self.dest / "socker-image.txt").read_text())

    def test_integrity(self):
        desc = self.image([tar({"a": b"x"})])[0]
        (self.layout / "blobs/sha256" / desc["digest"][7:]).write_bytes(b"bad")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())

    def test_traversal(self):
        self.image([tar({"../escape": b"x"})])
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())
        self.assertFalse((self.base / "escape").exists())

    def test_linux_opt_in_marks_elf(self):
        elf = bytearray(64)
        elf[:7] = b"\x7fELF\x02\x01\x01"
        elf[16:20] = b"\x02\x00\x3e\x00"
        self.image([tar({"bin/echo": bytes(elf), "data": b"unchanged"})], os="linux")
        oci.convert(self.layout, self.dest, allow_linux=True)
        elf[7] = 3
        self.assertEqual((self.dest / "rootfs/bin/echo").read_bytes(), bytes(elf))
        self.assertEqual((self.dest / "rootfs/data").read_bytes(), b"unchanged")

    def test_linux_invalid_entrypoint(self):
        self.image([tar({"bin/echo": b"#!/bin/sh"})], os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest, allow_linux=True)
        self.assertFalse(self.dest.exists())

    def test_linux_copy_links(self):
        elf = bytearray(64)
        elf[:7] = b"\x7fELF\x02\x01\x01"
        elf[16:20] = b"\x02\x00\x3e\x00"
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w") as archive:
            entry = tarfile.TarInfo("bin/busybox")
            entry.size = len(elf)
            archive.addfile(entry, io.BytesIO(elf))
            for name, target, kind in [
                ("bin/echo", "busybox", tarfile.SYMTYPE),
                ("bin/cat", "bin/busybox", tarfile.LNKTYPE),
            ]:
                entry = tarfile.TarInfo(name)
                entry.type = kind
                entry.linkname = target
                archive.addfile(entry)
        self.image([data.getvalue()], os="linux")
        oci.convert(self.layout, self.dest, allow_linux=True, copy_links=True)
        elf[7] = 3
        for name in ("busybox", "echo", "cat"):
            p = self.dest / "rootfs/bin" / name
            self.assertFalse(p.is_symlink())
            self.assertEqual(p.read_bytes(), bytes(elf))

    def test_copy_links_reject_escape(self):
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w") as archive:
            entry = tarfile.TarInfo("bin/echo")
            entry.type = tarfile.SYMTYPE
            entry.linkname = "../../outside"
            archive.addfile(entry)
        self.image([data.getvalue()], os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest, allow_linux=True, copy_links=True)
        self.assertFalse(self.dest.exists())

    def test_linux_rejected(self):
        self.image([], os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())


if __name__ == "__main__":
    unittest.main()
