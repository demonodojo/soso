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
from unittest import mock

spec = importlib.util.spec_from_file_location("oci", Path(__file__).with_name("socker-oci-import.py"))
oci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(oci)

pull_spec = importlib.util.spec_from_file_location(
    "pull_oci", Path(__file__).with_name("socker-oci-pull.py"))
registry = importlib.util.module_from_spec(pull_spec)
pull_spec.loader.exec_module(registry)


def tar(files):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as archive:
        for name, value in files.items():
            entry = tarfile.TarInfo(name)
            if isinstance(value,tuple):
                entry.type=tarfile.LNKTYPE if len(value)==2 and value[1]=='hard' else tarfile.SYMTYPE
                entry.linkname=value[0]
                archive.addfile(entry)
            else:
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

    def image(self, layers, os="soso", settings=None):
        descs = [self.blob(gzip.compress(layer), oci.LAYER + "+gzip") for layer in layers]
        config = self.blob(dict(os=os, architecture="amd64",
            config=(dict(Entrypoint=["/bin/echo"], Cmd=["hello world"], Env=["A=B"], WorkingDir="/") if settings is None else settings),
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

    def test_atomic_publication_does_not_replace_racing_directory(self):
        self.image([tar({"bin/echo": b"native"})])
        original = oci.publish_no_replace

        def race(stage, dest):
            dest.mkdir()
            before = dest.stat().st_ino
            with self.assertRaises(ValueError):
                original(stage, dest)
            self.assertEqual(dest.stat().st_ino, before)
            raise ValueError("destination already exists")

        with mock.patch.object(oci, "publish_no_replace", side_effect=race):
            with self.assertRaises(ValueError):
                oci.convert(self.layout, self.dest)
        self.assertTrue(self.dest.is_dir())
        self.assertEqual(list(self.dest.iterdir()), [])
        self.assertFalse(list(self.base.glob(".oci-*")))

    def test_publication_unavailable_fails_closed(self):
        self.image([tar({"bin/echo": b"native"})])
        with mock.patch.object(oci.ctypes, "CDLL", return_value=object()):
            with self.assertRaises(OSError):
                oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())
        self.assertFalse(list(self.base.glob(".oci-*")))

    def test_invalid_config_is_not_published(self):
        defaults = dict(Entrypoint=["/bin/echo"], Cmd=[], Env=[], WorkingDir="/")
        for settings in ([], False, "", dict(defaults, Cmd=""),
                         dict(defaults, Env={}), dict(defaults, WorkingDir=12),
                         dict(defaults, Env=["A=1", "A=2"]),
                         dict(defaults, Entrypoint=["/bin/echo", "x\x00y"])):
            with self.subTest(settings=settings):
                self.image([tar({"bin/echo": b"native"})], settings=settings)
                with self.assertRaises(ValueError):
                    oci.convert(self.layout, self.dest)
                self.assertFalse(self.dest.exists())

    def test_registry_pull_stages_and_verifies(self):
        self.image([tar({"bin/echo": b"native"})])
        index = json.loads((self.layout / "index.json").read_text())
        desc = index["manifests"][0]
        digest = desc["digest"]
        desc["annotations"] = {"org.opencontainers.image.ref.name": "socker"}
        (self.layout / "index.json").write_text(json.dumps(index))

        def copy(command, **kwargs):
            self.assertEqual(command[:6], ["skopeo", "--override-os", "soso",
                                           "--override-arch", "amd64", "copy"])
            self.assertIn("--src-tls-verify=true", command)
            self.assertIn("--preserve-digests", command)
            self.assertIn("--src-authfile", command)
            self.assertIn("docker://registry.example/team/app@" + digest, command)
            self.assertEqual(kwargs, {"check": True, "timeout": 600})
            destination = command[-1].removeprefix("oci:").removesuffix(":socker")
            registry.oci.shutil.copytree(self.layout, destination)

        with mock.patch.object(registry.subprocess, "run", side_effect=copy):
            result = registry.pull("registry.example/team/app@" + digest,
                                   self.dest, authfile=self.base / "auth.json")
        self.assertEqual(result, digest)
        self.assertEqual((self.dest / "rootfs/bin/echo").read_bytes(), b"native")
        self.assertFalse(list(self.base.glob(".oci-pull-*")))

    def test_signature_policy_requires_digest_and_fails_before_download(self):
        key = self.base / "trusted.pub"
        key.write_text("test key fixture")
        reference = "registry.example/team/app@sha256:" + "a" * 64
        with mock.patch.object(registry.subprocess, "run") as run:
            with self.assertRaises(ValueError):
                registry.pull("registry.example/team/app:latest", self.dest, verify_key=key)
            run.assert_not_called()
        with mock.patch.object(registry.subprocess, "run", side_effect=
                registry.subprocess.CalledProcessError(1, ["cosign"])) as run:
            with self.assertRaises(registry.subprocess.CalledProcessError):
                registry.pull(reference, self.dest, verify_key=key)
            run.assert_called_once_with(["cosign", "verify", "--key", str(key.resolve()), reference],
                check=True, timeout=120, stdout=registry.subprocess.DEVNULL)
        self.assertFalse(self.dest.exists())

    def test_signature_success_still_requires_verified_manifest(self):
        self.image([tar({"bin/echo": b"native"})])
        index = json.loads((self.layout / "index.json").read_text())
        desc = index["manifests"][0]
        desc["annotations"] = {"org.opencontainers.image.ref.name": "socker"}
        (self.layout / "index.json").write_text(json.dumps(index))
        key = self.base / "trusted.pub"
        key.write_text("test key fixture")
        reference = "registry.example/team/app@" + desc["digest"]
        commands = []

        def run(command, **kwargs):
            commands.append(command)
            if command[0] == "skopeo":
                self.assertIn("--preserve-digests", command)
                self.assertIn("docker://" + reference, command)
                registry.oci.shutil.copytree(self.layout,
                    command[-1].removeprefix("oci:").removesuffix(":socker"))

        with mock.patch.object(registry.subprocess, "run", side_effect=run):
            self.assertEqual(registry.pull(reference, self.dest, verify_key=key), desc["digest"])
        self.assertEqual([cmd[0] for cmd in commands], ["cosign", "skopeo"])
        self.assertEqual(commands[0][-1], reference)

    def test_registry_pull_rejects_bad_reference_and_failed_copy(self):
        for reference in ["--help", "docker://alpine", "oci:/tmp/layout", "../app",
                          "app@sha256:bad", "app\nother", "host//app"]:
            with self.subTest(reference=reference), mock.patch.object(
                    registry.subprocess, "run") as run:
                with self.assertRaises(ValueError):
                    registry.pull(reference, self.dest)
                run.assert_not_called()
        with mock.patch.object(registry.subprocess, "run", side_effect=
                registry.subprocess.CalledProcessError(1, ["skopeo"])):
            with self.assertRaises(registry.subprocess.CalledProcessError):
                registry.pull("alpine:3.22", self.dest, allow_linux=True)
        self.assertFalse(self.dest.exists())
        self.assertFalse(list(self.base.glob(".oci-pull-*")))

    def test_registry_pull_digest_mismatch_is_not_published(self):
        self.image([tar({"bin/echo": b"native"})])
        index = json.loads((self.layout / "index.json").read_text())
        index["manifests"][0]["annotations"] = {
            "org.opencontainers.image.ref.name": "socker"}
        (self.layout / "index.json").write_text(json.dumps(index))

        def copy(command, **kwargs):
            registry.oci.shutil.copytree(self.layout,
                command[-1].removeprefix("oci:").removesuffix(":socker"))

        with mock.patch.object(registry.subprocess, "run", side_effect=copy):
            with self.assertRaises(ValueError):
                registry.pull("alpine@sha256:" + "0" * 64, self.dest)
        self.assertFalse(self.dest.exists())
        self.assertFalse(list(self.base.glob(".oci-pull-*")))

    def test_manifest_digest_pin_and_provenance(self):
        layers = self.image([tar({"bin/echo": b"native"})])
        index = json.loads((self.layout / "index.json").read_text())
        desc = index["manifests"][0]
        digest = desc["digest"]
        desc["annotations"] = {"org.opencontainers.image.ref.name": "release"}
        (self.layout / "index.json").write_text(json.dumps(index))
        for tag, pin in [(None, "sha256:" + "0" * 64), ("other", digest),
                         (None, "sha256:bad")]:
            with self.subTest(tag=tag, pin=pin), self.assertRaises(ValueError):
                oci.convert(self.layout, self.dest, tag=tag, expected_digest=pin)
            self.assertFalse(self.dest.exists())
        self.assertEqual(oci.convert(self.layout, self.dest, tag="release",
                                     expected_digest=digest), digest)
        p = json.loads((self.dest / "socker-oci-provenance.json").read_text())
        self.assertEqual(p["manifest_digest"], digest)
        self.assertEqual(p["layer_digests"], [x["digest"] for x in layers])
        self.assertEqual(p["platform"], {"os": "soso", "architecture": "amd64"})
        self.assertFalse(p["linux_elf_marked"])

    def test_manifest_digest_cannot_be_forged_in_index(self):
        self.image([tar({"bin/echo": b"native"})])
        desc = json.loads((self.layout / "index.json").read_text())["manifests"][0]
        p = self.layout / "blobs/sha256" / desc["digest"][7:]
        p.write_bytes(b"x" * desc["size"])
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest, expected_digest=desc["digest"])
        self.assertFalse(self.dest.exists())

    def test_digest_selects_one_manifest(self):
        self.image([tar({"bin/echo": b"first"})])
        first = json.loads((self.layout / "index.json").read_text())["manifests"][0]
        self.image([tar({"bin/echo": b"second"})])
        second = json.loads((self.layout / "index.json").read_text())["manifests"][0]
        (self.layout / "index.json").write_text(json.dumps(
            dict(schemaVersion=2, manifests=[first, second])))
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest)
        oci.convert(self.layout, self.dest, expected_digest=first["digest"])
        self.assertEqual((self.dest / "rootfs/bin/echo").read_bytes(), b"first")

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

    def test_file_modes(self):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w") as archive:
            for name, mode in (("bin/echo", 0o4777), ("secret", 0o400)):
                info = tarfile.TarInfo(name)
                info.mode, info.size = mode, 1
                archive.addfile(info, io.BytesIO(b"x"))
            for name, mode in (("private", 0o500), ("tmp", 0o1777)):
                info = tarfile.TarInfo(name)
                info.type, info.mode = tarfile.DIRTYPE, mode
                archive.addfile(info)
        self.image([stream.getvalue()])
        oci.convert(self.layout, self.dest)
        for name, mode in (("bin/echo", 0o755), ("secret", 0o600), ("private", 0o700), ("tmp", 0o755)):
            self.assertEqual((self.dest / "rootfs" / name).stat().st_mode & 0o7777, mode)

    def test_linux_invalid_entrypoint(self):
        self.image([tar({"bin/echo": b"#!/bin/sh"})], os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest, allow_linux=True)
        self.assertFalse(self.dest.exists())

    def hardlinks(self):
        manifest = self.dest / "socker-hardlinks.txt"
        if not manifest.exists():
            return {}
        lines = manifest.read_text().splitlines()
        self.assertEqual(lines[0], "SOCKER-HARDLINKS v1")
        return {bytes.fromhex(a).decode(): bytes.fromhex(b).decode()
                for a, b in (line.split() for line in lines[1:])}

    def test_hardlink_groups_and_chains(self):
        self.image([tar({"bin/echo": b"native", "bin/b": ("bin/echo", "hard"),
                         "bin/c": ("bin/b", "hard"), "bin/s": ("echo",)})])
        oci.convert(self.layout, self.dest)
        self.assertEqual(self.hardlinks(), {"bin/c": "bin/b", "bin/echo": "bin/b"})
        self.assertEqual((self.dest/"rootfs/bin/b").read_bytes(), b"native")
        self.assertFalse((self.dest/"rootfs/bin/echo").exists())
        self.assertTrue((self.dest/"socker-links.txt").exists())

    def test_hardlink_layers_replacement_whiteout(self):
        self.image([tar({"original": b"old", "a": ("original", "hard"),
                         "b": ("original", "hard"), "d/c": ("original", "hard")}),
                    tar({"original": b"new", ".wh.b": b"", "d/.wh..wh..opq": b"",
                         "e": ("a", "hard")})])
        oci.convert(self.layout, self.dest)
        self.assertEqual(self.hardlinks(), {"e": "a"})
        root = self.dest/"rootfs"
        self.assertEqual((root/"a").read_bytes(), b"old")
        self.assertEqual((root/"original").read_bytes(), b"new")
        self.assertFalse((root/"b").exists())
        self.assertFalse((root/"d/c").exists())

    def test_hardlink_only_surviving_name_is_regular(self):
        self.image([tar({"a": b"x", "b": ("a", "hard")}), tar({".wh.a": b""})])
        oci.convert(self.layout, self.dest)
        self.assertEqual(self.hardlinks(), {})
        self.assertEqual((self.dest/"rootfs/b").read_bytes(), b"x")

    def test_hardlink_bad_targets(self):
        for target in ("../escape", "/escape", "missing", "self", "d", "s", "s/file",
                       "large", "models/private"):
            with self.subTest(target=target):
                self.image([tar({"d/file": b"x", "s": ("d",), "large": b"x"*(1024*1024+1),
                                 "self": (target, "hard")})])
                with self.assertRaises(ValueError):
                    oci.convert(self.layout, self.dest)
                self.assertFalse(self.dest.exists())

    def test_hardlink_linux_entrypoint(self):
        elf=bytearray(64)
        elf[:7]=b"\x7fELF\x02\x01\x01"
        elf[16:20]=b"\x02\x00\x3e\x00"
        self.image([tar({"bin/real": bytes(elf), "bin/echo": ("bin/real", "hard")})],
                   os="linux")
        oci.convert(self.layout, self.dest, allow_linux=True)
        elf[7]=3
        self.assertEqual(self.hardlinks(), {"bin/real": "bin/echo"})
        self.assertEqual((self.dest/"rootfs/bin/echo").read_bytes(), bytes(elf))

    def test_symlink_transport_and_whiteouts(self):
        self.image([tar({"bin/echo":b"native","bin/alias":("echo",),"dangling":("/missing",),"cycle":("cycle",),"gone":("bin/echo",),"d/old":("../bin/echo",)}),
                    tar({".wh.gone":b"","d/.wh..wh..opq":b"","d/new":("../bin/echo",)})])
        oci.convert(self.layout,self.dest)
        lines=(self.dest/"socker-links.txt").read_text().splitlines()
        self.assertEqual(lines[0],"SOCKER-LINKS v1")
        links={bytes.fromhex(p).decode():bytes.fromhex(t).decode() for p,t in (line.split() for line in lines[1:])}
        self.assertEqual(links,{"bin/alias":"echo","dangling":"/missing","cycle":"cycle","d/new":"../bin/echo"})
        self.assertFalse((self.dest/"rootfs/bin/alias").exists())
        self.assertFalse((self.dest/"rootfs/bin/alias").is_symlink())

    def test_link_parent_cannot_escape_host(self):
        outside=self.base/"outside"
        outside.mkdir()
        (outside/"marker").write_bytes(b"untouched")
        self.image([tar({"escape":(str(outside),),"escape/marker":b"changed"})])
        with self.assertRaises(ValueError):
            oci.convert(self.layout,self.dest)
        self.assertEqual((outside/"marker").read_bytes(),b"untouched")
        self.assertFalse(self.dest.exists())

    def test_linux_symlink_entrypoint(self):
        elf=bytearray(64)
        elf[:7]=b"\x7fELF\x02\x01\x01"
        elf[16:20]=b"\x02\x00\x3e\x00"
        self.image([tar({"bin/echo":("/bin/busybox",),"bin/busybox":bytes(elf)})],os="linux")
        oci.convert(self.layout,self.dest,allow_linux=True)
        elf[7]=3
        self.assertEqual((self.dest/"rootfs/bin/busybox").read_bytes(),bytes(elf))
        self.assertIn("62696e2f6563686f 2f62696e2f62757379626f78",(self.dest/"socker-links.txt").read_text())

    def test_linux_symlink_cycle_entrypoint_rejected(self):
        self.image([tar({"bin/echo":("loop",),"bin/loop":("echo",)})],os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout,self.dest,allow_linux=True)
        self.assertFalse(self.dest.exists())

    def test_global_image_budgets(self):
        one = tar({"a": b"x"})
        two = tar({"b": b"y"})
        descs = self.image([one, two])
        for setting, limit in [
            ("MAX_LAYERS", 1),
            ("MAX_IMAGE_COMPRESSED", sum(d["size"] for d in descs) - 1),
            ("MAX_IMAGE_EXPANDED", len(one) + len(two) - 1),
            ("MAX_IMAGE_ENTRIES", 1),
            ("MAX_IMAGE_COMPONENTS", 1),
        ]:
            with self.subTest(setting=setting), mock.patch.object(oci, setting, limit):
                with self.assertRaises(ValueError):
                    oci.convert(self.layout, self.dest)
                self.assertFalse(self.dest.exists())

    def test_metadata_and_depth_limits(self):
        self.image([tar({"a/b/c": b"x"})])
        with mock.patch.object(oci, "MAX_METADATA", 16):
            with self.assertRaises(ValueError):
                oci.convert(self.layout, self.dest)
        with mock.patch.object(oci, "MAX_DEPTH", 2):
            with self.assertRaises(ValueError):
                oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())

    def test_layout_symlink_not_followed(self):
        desc = self.image([tar({"a": b"x"})])[0]
        path = self.layout / "blobs/sha256" / desc["digest"][7:]
        outside = self.base / "outside-blob"
        path.rename(outside)
        path.symlink_to(outside)
        with self.assertRaises((ValueError, OSError)):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())
        path.unlink()
        outside.rename(path)
        directory = self.layout / "blobs/sha256"
        moved = self.base / "outside-directory"
        directory.rename(moved)
        directory.symlink_to(moved, target_is_directory=True)
        with self.assertRaises((ValueError, OSError)):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())

    def test_layout_special_file_rejected(self):
        import os
        desc = self.image([tar({"a": b"x"})])[0]
        path = self.layout / "blobs/sha256" / desc["digest"][7:]
        path.unlink()
        os.mkfifo(path)
        with self.assertRaises((ValueError, OSError)):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())

    def test_linux_rejected(self):
        self.image([], os="linux")
        with self.assertRaises(ValueError):
            oci.convert(self.layout, self.dest)
        self.assertFalse(self.dest.exists())


if __name__ == "__main__":
    unittest.main()
