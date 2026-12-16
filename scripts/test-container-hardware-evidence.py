import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("evidence",
    Path(__file__).with_name("container-hardware-evidence.py"))
ev = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ev)


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.rev = "a" * 40
        self.machine = {"git": self.rev, "git_status": ""}
        self.prepared = {"machine": self.machine, "source_sha256": "b" * 64,
                         "candidate_sha256": "c" * 64, "legacy_check": "old"}
        self.verified = {"machine": self.machine, "reboot_observed": True,
                         "original_sha256": "b" * 64, "recovered_sha256": "d" * 64,
                         "legacy_check": "old"}
        self.write_reports()
        (self.root / "boot.log").write_text("operator boot transcript\n")
        (self.root / "isolation.log").write_text("\n".join(sorted(ev.MARKERS)))
        (self.root / "smp.log").write_text("SEC_SMP_OK cpus=4 workers=4 rounds=32\n")

    def write_reports(self):
        for name, report in [("prepared.json", self.prepared), ("verified.json", self.verified)]:
            (self.root / name).write_text(json.dumps(report))

    def collect(self):
        return ev.collect(self.root, self.rev, "disposable test machine", "nvme", 4)

    def test_hashes_and_review_status(self):
        result = self.collect()
        self.assertEqual(result["status"], "operator_evidence_needs_review")
        self.assertEqual(set(result["artifacts"]), ev.REQUIRED)
        self.assertEqual(result, self.collect())

    def test_invalid_revision_reboot_and_hash(self):
        for key, invalid in [("reboot_observed", False), ("original_sha256", "e" * 64),
                             ("machine", {"git": "f" * 40, "git_status": ""})]:
            with self.subTest(key=key):
                original = self.verified[key]
                self.verified[key] = invalid
                self.write_reports()
                with self.assertRaises(ValueError):
                    self.collect()
                self.verified[key] = original

    def test_missing_markers_and_symlinks(self):
        path = self.root / "smp.log"
        path.write_text("SEC_SMP_OK cpus=2 workers=4 rounds=32\n")
        with self.assertRaises(ValueError):
            self.collect()
        path.unlink()
        path.symlink_to(self.root / "boot.log")
        with self.assertRaises(OSError):
            self.collect()


if __name__ == "__main__":
    unittest.main()
