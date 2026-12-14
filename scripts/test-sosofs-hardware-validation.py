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
            with patch.object(hw, "command", side_effect=fake), patch.object(hw, "machine", return_value={"boot_id": "first"}):
                run = hw.prepare(src, tmp)
                with self.assertRaises(ValueError):
                    hw.verify(run, require_reboot=True)
                self.assertNotIn("--recover", calls)
            with patch.object(hw, "command", side_effect=fake), patch.object(hw, "machine", return_value={"boot_id": "second"}):
                hw.verify(run, require_reboot=True)
            result = json.loads((run / "verified.json").read_text())
            self.assertTrue(result["reboot_observed"])
            self.assertEqual(hw.digest(src), expected)
            self.assertEqual(hw.digest(run / "backup.img"), expected)

    def test_tampered_candidate_never_recovered(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "original.img"
            src.write_bytes(b"a" * (4 * hw.BLOCK))
            with patch.object(hw, "command", return_value="ok"), patch.object(hw, "machine", return_value={"boot_id": "first"}):
                run = hw.prepare(src, tmp)
            (run / "target.img").write_bytes(b"b" * (4 * hw.BLOCK))
            with patch.object(hw, "command") as cmd, patch.object(hw, "machine", return_value={"boot_id": "second"}):
                with self.assertRaises(RuntimeError):
                    hw.verify(run)
                cmd.assert_not_called()


if __name__ == "__main__":
    unittest.main()
