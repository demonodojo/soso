# SEC44 — operator hardware evidence bundle

Use a dedicated sacrificial test machine and disposable storage. Follow
`docs/SOSOFS-MIGRATION.md` for offline preparation and reboot/rollback.
Never run destructive tests on production storage.

Place these files in a new evidence directory: `prepared.json`,
`verified.json` from the migration harness, `boot.log` (native Soso boot
transcript), `isolation.log` (actual guest security test results), and
`smp.log` (the actual guest SMP security test transcript). Run the tests
on hardware before collecting; do not generate or edit success markers.

From the same clean Git revision:

```sh
python3 scripts/container-hardware-evidence.py /safe/evidence \
  --machine "disposable test host" --storage nvme --cpus 4
```

The command creates a new `container-evidence.json` without overwriting
an existing report. It checks revision, migration reboot and rollback
metadata, baseline security and CPU-count-specific SMP markers, and
records SHA-256 and sizes for all input artifacts. It does not run
tests, verify the physical hardware identity, prove the logs are
authentic, or validate arbitrary power loss. Review original transcripts
and artifact hashes, independently confirm hardware and build provenance,
and repeat for SATA/NVMe as available. SEC44 remains open until actual
operator-reviewed runs and supervised power-loss recovery are recorded.
