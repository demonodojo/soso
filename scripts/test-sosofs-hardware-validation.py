#!/usr/bin/env python3
"""Safety tests for the physical-storage evidence harness; no real disks."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("hw", Path(__file__).with_name("sosofs-hardware-validation.py"))
hw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hw)


class HarnessTests(unittest.TestCase):
    def test_copy_no_clobber_and_symlink_refusal(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            dst = Path(tmp) / "copy.img"
            hw.copy_exclusive(src, dst)
            self.assertEqual(hw.digest(src), hw.digest(dst))
            with self.assertRaises(FileExistsError):
                hw.copy_exclusive(src, dst)
            alias = Path(tmp) / "alias.img"
            alias.symlink_to(src)
            with self.assertRaises(ValueError):
                hw.regular_image(alias)
            self.assertEqual(src.read_bytes(), dst.read_bytes())

    def test_prepare_and_verify_preserve_original_and_require_reboot(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            expected = hw.digest(src)
            calls = []
            def fake(args):
                calls.append(args[0])
                return "legacy-generation" if args[0] == "--check" else "ok"
            with patch.object(hw, "command", side_effect=fake), patch.object(hw, "machine", return_value={"boot_id": "first", "git": "revision-a", "git_status": ""}):
                run = hw.prepare(src, tmp)
                with self.assertRaises(ValueError):
                    hw.verify(run, require_reboot=True)
                self.assertNotIn("--recover", calls)
            with patch.object(hw, "command", side_effect=fake), patch.object(hw, "machine", return_value={"boot_id": "second", "git": "revision-a", "git_status": ""}):
                hw.verify(run, require_reboot=True)
            result = json.loads((run / "verified.json").read_text())
            self.assertTrue(result["reboot_observed"])
            self.assertEqual(hw.digest(src), expected)
            self.assertEqual(hw.digest(run / "backup.img"), expected)

    def test_tampered_candidate_never_recovered(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            with patch.object(hw, "command", return_value="ok"), patch.object(hw, "machine", return_value={"boot_id": "first", "git": "revision-a", "git_status": ""}):
                run = hw.prepare(src, tmp)
            (run / "target.img").write_bytes(b"b" * (4 * hw.BLOCK))
            with patch.object(hw, "command") as cmd, patch.object(hw, "machine", return_value={"boot_id": "second", "git": "revision-a", "git_status": ""}):
                with self.assertRaises(RuntimeError):
                    hw.verify(run)
                cmd.assert_not_called()


    def test_prepare_refuses_dirty_or_unavailable_checkout(self):
        for info in ({"git": "revision-a", "git_status": " M tracked"},
                     {"git": None, "git_status": ""},
                     {"git": "revision-a", "git_status": None}):
            with self.subTest(info=info), tempfile.TemporaryDirectory() as tmp:
                src = Path(tmp) / "original.img"
                src.write_bytes(b"a" * (4 * hw.BLOCK))
                with patch.object(hw, "machine", return_value=info), patch.object(hw, "command") as cmd:
                    with self.assertRaises(ValueError):
                        hw.prepare(src, tmp)
                    cmd.assert_not_called()
                self.assertEqual(list(Path(tmp).iterdir()), [src])

    def test_verify_refuses_revision_change_or_dirty_checkout_before_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            initial = {"boot_id": "first", "git": "revision-a", "git_status": ""}
            with patch.object(hw, "machine", return_value=initial), patch.object(hw, "command", return_value="ok"):
                run = hw.prepare(src, tmp)
            candidate = hw.digest(run / "target.img")
            for current in ({"boot_id": "second", "git": "revision-b", "git_status": ""},
                            {"boot_id": "second", "git": "revision-a", "git_status": " M tracked"}):
                with self.subTest(current=current), patch.object(hw, "machine", return_value=current), patch.object(hw, "command") as cmd:
                    with self.assertRaises(ValueError):
                        hw.verify(run, require_reboot=True)
                    cmd.assert_not_called()
                self.assertEqual(hw.digest(run / "target.img"), candidate)
                self.assertFalse((run / "verified.json").exists())

    def test_prepare_does_not_publish_evidence_if_revision_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            before = {"boot_id": "first", "git": "revision-a", "git_status": ""}
            after = {"boot_id": "first", "git": "revision-b", "git_status": ""}
            with patch.object(hw, "machine", side_effect=[before, after]), patch.object(hw, "command", return_value="ok"):
                with self.assertRaises(RuntimeError):
                    hw.prepare(src, tmp)
            self.assertEqual(list(Path(tmp).glob("sosofs-hw-*/prepared.json")), [])
            self.assertEqual(src.read_bytes(), b"a" * (4 * hw.BLOCK))


if __name__ == "__main__":
    unittest.main()
