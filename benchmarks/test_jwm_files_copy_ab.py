import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest


DRIVER = Path(__file__).with_name("jwm-files-copy-ab")


class CopyBenchmarkContract(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="jwm-copy-ab-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.fixtures = self.root / "fixtures"
        self.fixtures.mkdir()
        self.fixtures.chmod(0o775)
        self.report = self.root / "report"
        self.worker = self.root / "worker"
        self.worker.write_text(textwrap.dedent(f"""\
            #!{sys.executable}
            import json
            import os
            from pathlib import Path
            import shutil
            import sys

            mode = os.environ.get("JWM_COPY_BENCH_TEST_MODE")
            arm, source, destination, state = sys.argv[1:]
            source, destination, state = map(Path, (source, destination, state))
            if mode == "fail-late" and destination.parent.name.startswith("3-"):
                sys.exit(4)
            assert not any(state.iterdir())
            assert not state.parent.stat().st_mode & 0o022
            assert not state.parent.parent.stat().st_mode & 0o022
            output = destination / source.name
            if mode == "alias":
                os.link(source, output)
            else:
                shutil.copyfile(source, output)
            if mode == "corrupt":
                with output.open("r+b") as file:
                    original = file.read(1)[0]
                    file.seek(0)
                    file.write(bytes([original ^ 0xff]))
            reversible = arm == "reversible"
            if mode == "missing-reference-proof" and Path(sys.argv[0]).name == "reference":
                reversible = False
            if mode == "missing-candidate-proof" and Path(sys.argv[0]).name == "worker":
                reversible = False
            if mode == "corrupt-reference" and Path(sys.argv[0]).name == "reference":
                output.write_bytes(b"x" * source.stat().st_size)
            if mode == "corrupt-candidate" and Path(sys.argv[0]).name == "worker":
                output.write_bytes(b"x" * source.stat().st_size)
            if reversible:
                (destination / ".jwm-files-copy-undo-v1").mkdir(mode=0o700)
            proof_time = 300 if reversible else 0
            elapsed = 1000 + proof_time
            if mode == "invalid-timings":
                elapsed += 1
            print(json.dumps({{
                "bytes": source.stat().st_size,
                "elapsed_ns": elapsed,
                "preparing_ns": 100,
                "staging_ns": 700,
                "finalizing_ns": 100,
                "proof_ns": proof_time,
                "closing_ns": 100,
                "operation_id": 1,
                "proof_available": reversible,
            }}))
            """))
        self.worker.chmod(0o700)

    def run_smoke(self, mode="valid", reference=False):
        extra = []
        if reference:
            reference_path = self.root / "reference"
            reference_path.write_bytes(self.worker.read_bytes())
            reference_path.chmod(0o700)
            extra = ["--reference-binary", str(reference_path), "--reference-revision", "pinned-older-revision"]
        process = subprocess.run(
            [
                sys.executable, str(DRIVER), "--binary", str(self.worker),
                "--output", str(self.report), "--fixture-root", str(self.fixtures),
                "--state-root", str(self.root),
                "--fixture-bytes", "262144", "--samples", "5", "--cache-state", "warm",
            ] + extra,
            env={**os.environ, "JWM_COPY_BENCH_TEST_MODE": mode},
            capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(list(self.fixtures.iterdir()), [], process.stderr)
        evidence = self.report / "report.json"
        self.assertTrue(evidence.is_file(), process.stdout + process.stderr)
        return process, json.loads(evidence.read_text())

    def test_smoke_success_has_a_separate_size_unit(self):
        process, report = self.run_smoke()
        self.assertEqual(process.returncode, 0, process.stdout + process.stderr)
        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["mode"], "proof-off-vs-proof-on")
        self.assertTrue(all(item["success"] for item in report["cleanup"]))
        series, = report["series"]
        self.assertEqual(series["size_unit"], "bytes_smoke")
        self.assertIsNone(series["decimal_gb"])
        self.assertEqual(len(report["raw_commands"]), 10)
        self.assertEqual(series["pairs"][0]["reversible"]["output_identity"]["sha256"],
                         series["source_sha256"])
        self.assertIn("cpu_seconds", series["summary"])
        throughput = series["summary"]["throughput_bytes_per_second"]
        self.assertEqual(throughput["improvement_direction"], "higher")
        self.assertEqual(throughput["candidate_improved_pairs"], 0)

    def test_reference_mode_runs_both_workers_reversible(self):
        process, report = self.run_smoke(reference=True)
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(report["mode"], "reference-reversible-vs-candidate-reversible")
        self.assertEqual(report["arms"], {"baseline": "reference", "reversible": "candidate"})
        self.assertEqual(report["reference_revision"], "pinned-older-revision")
        for label in ("binary", "reference_binary"):
            expected = hashlib.sha256(Path(report[label]).read_bytes()).hexdigest()
            self.assertEqual(report[label + "_sha256"], expected)
            self.assertEqual(report[label + "_sha256_after"], expected)
        series, = report["series"]
        for index, pair in enumerate(series["pairs"]):
            self.assertEqual(list(pair), ["baseline", "reversible"] if index % 2 == 0 else ["reversible", "baseline"])
            for arm, receipt in pair.items():
                self.assertTrue(receipt["proof_available"])
                self.assertEqual(receipt["output_identity"]["sha256"], series["source_sha256"])
                command = receipt["evidence"]["command"]
                self.assertEqual(command[1], "reversible")
                self.assertEqual(command[0], report["reference_binary" if arm == "baseline" else "binary"])

    def test_reference_mode_requires_reference_proof(self):
        process, report = self.run_smoke("missing-reference-proof", reference=True)
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        self.assertIn("proof", report["error"])

    def test_reference_mode_requires_candidate_proof(self):
        process, report = self.run_smoke("missing-candidate-proof", reference=True)
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        self.assertIn("proof", report["error"])

    def test_reference_mode_verifies_reference_digest(self):
        process, report = self.run_smoke("corrupt-reference", reference=True)
        self.assertNotEqual(process.returncode, 0)
        self.assertIn("SHA256", report["error"])

    def test_reference_mode_verifies_candidate_digest(self):
        process, report = self.run_smoke("corrupt-candidate", reference=True)
        self.assertNotEqual(process.returncode, 0)
        self.assertIn("SHA256", report["error"])

    def test_corrupt_output_preserves_a_failed_report_and_raw_child_log(self):
        process, report = self.run_smoke("corrupt")
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        self.assertRegex(str(report.get("error", "")).lower(), "hash|digest|sha")
        self.assertTrue(list(self.report.rglob("*.stdout")))

    def test_invalid_timing_sum_cannot_pass(self):
        process, report = self.run_smoke("invalid-timings")
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        self.assertRegex(str(report.get("error", "")).lower(), "stage|elapsed|timing")

    def test_link_to_source_is_not_a_copy(self):
        process, report = self.run_smoke("alias")
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        self.assertIn("source inode", report["error"])

    def test_late_failure_summarizes_only_completed_pairs(self):
        process, report = self.run_smoke("fail-late")
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(report["status"], "failed")
        series, = report["series"]
        self.assertEqual(series["validated_pairs"], 2)
        self.assertEqual(len(series["pairs"]), 3)
        self.assertEqual(len(report["raw_commands"]), 5)
        self.assertEqual(series["summary"]["elapsed_ns"]["candidate"]["p50"], 1300)


if __name__ == "__main__":
    unittest.main()
