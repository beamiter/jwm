#!/usr/bin/env python3
"""Offline native-CI acquisition contracts; no package installation/network."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch, Mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("prefetch", ROOT / "scripts/ci-prefetch-cjk.py")
prefetch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prefetch)
DATA = b"synthetic archive bytes"
NAME = "fonts-noto-cjk_1%3a20230817+repack1-3_all.deb"
HASH = "SHA256:" + hashlib.sha256(DATA).hexdigest()
URL = "http://us-east-2.ec2.archive.ubuntu.com/ubuntu/pool/main/f/fonts-noto-cjk/" + "fonts-noto-cjk_20230817%2brepack1-3_all.deb"
RECORD = f"'{URL}' {NAME} {len(DATA)} {HASH}\n"


class PrefetchTests(unittest.TestCase):
    def test_same_signed_index_archive_and_hash(self):
        name, size, digest, primary, url = prefetch.archive_record(RECORD)
        self.assertEqual(primary, URL)
        self.assertEqual((name, size, digest), (NAME, len(DATA), HASH))
        self.assertEqual(url, URL.replace("http://us-east-2.ec2.archive.ubuntu.com", "https://archive.ubuntu.com"))

    def test_real_apt_epoch_and_encoded_archive_path(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            lists = folder / "lists"
            lists.mkdir()
            source = folder / "ubuntu.list"
            source.write_text("deb http://official.invalid/ubuntu noble main\n")
            (folder / "status").write_text("")
            config = folder / "apt.conf"
            config.write_text('Dir::Etc::parts "-";\nDir::Etc::main "-";\n')
            index = lists / "official.invalid_ubuntu_dists_noble_main_binary-amd64_Packages"
            index.write_text(
                "Package: fonts-noto-cjk\nVersion: 1:20230817+repack1-3\n"
                "Architecture: all\nDescription: offline test fixture\n"
                "Filename: pool/main/f/fonts-noto-cjk/fonts-noto-cjk_20230817+repack1-3_all.deb\n"
                f"Size: {len(DATA)}\nSHA256: {HASH.removeprefix('SHA256:')}\n"
                f"SHA512: {hashlib.sha512(DATA).hexdigest()}\n\n"
            )
            command = [
                "apt-get", "-o", f"Dir::Etc::sourcelist={source}",
                "-o", "Dir::Etc::sourceparts=-", "-o", f"Dir::State::lists={lists}",
                "-o", f"Dir::State::status={folder / 'status'}",
                "-o", "Dir::Cache::pkgcache=", "-o", "Dir::Cache::srcpkgcache=",
                "-o", "APT::Architecture=amd64", "--print-uris", "download", "fonts-noto-cjk",
            ]
            run_options = dict(cwd=folder, env=dict(os.environ, APT_CONFIG=str(config), LC_ALL="C"),
                               capture_output=True, text=True, timeout=5, check=True)
            default = subprocess.run(command, **run_options)
            self.assertIn("SHA512:", default.stdout)
            with self.assertRaises(ValueError):
                prefetch.archive_record(default.stdout)
            result = subprocess.run(command + ["-o", "Acquire::ForceHash=SHA256"], **run_options)
            name, size, digest, primary, fallback = prefetch.archive_record(result.stdout)
            self.assertEqual(name, NAME)
            self.assertEqual((size, digest), (len(DATA), HASH))
            self.assertTrue(primary.endswith("fonts-noto-cjk_20230817%2brepack1-3_all.deb"))
            self.assertEqual(fallback, primary.replace("http://official.invalid", "https://archive.ubuntu.com"))
            # Forcing SHA256 must not silently fall back to SHA512 or MD5 when
            # the authenticated record lacks the requested strong digest.
            index.write_text("\n".join(line for line in index.read_text().splitlines()
                                       if not line.startswith("SHA256:")) + "\n")
            missing = subprocess.run(command + ["-o", "Acquire::ForceHash=SHA256"],
                                     **dict(run_options, check=False))
            if missing.returncode == 0:
                with self.assertRaises(ValueError):
                    prefetch.archive_record(missing.stdout)


    def test_malformed_or_weak_metadata_fails_closed(self):
        for bad in ("", RECORD + RECORD, RECORD.replace("SHA256:", "MD5Sum:"),
                    RECORD.replace("fonts-noto-cjk_", "other_"), RECORD.replace("/pool/", "/../"),
                    RECORD.replace(f" {len(DATA)} ", " 0 ", 1)):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                prefetch.archive_record(bad)

    def exercise(self, statuses, data=DATA, record=RECORD):
        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory)
            calls = []
            def acquire(command, *, cwd):
                calls.append(command)
                status = statuses[len(calls) - 1]
                if not status:
                    target = Path(command[-2])
                    target.write_bytes(data)
                return status
            selected = subprocess.CompletedProcess([], 0, record, "")
            with patch.object(prefetch, "CACHE", cache), patch.object(prefetch, "bounded", acquire), \
                 patch.object(prefetch, "prepare_download_directory"), \
                 patch.object(prefetch.subprocess, "run", return_value=selected) as select:
                if statuses[-1] or data != DATA:
                    with self.assertRaises(RuntimeError):
                        prefetch.prefetch(["-o", "Dir::Etc::sourceparts=-"])
                    self.assertFalse((cache / NAME).exists())
                else:
                    prefetch.prefetch(["-o", "Dir::Etc::sourceparts=-"])
                    self.assertEqual((cache / NAME).read_bytes(), DATA)
                self.assertEqual(select.call_count, 1)  # no second index/version selection
                self.assertIn("Acquire::ForceHash=SHA256", select.call_args.args[0])
            return calls

    def test_primary_success_does_not_use_fallback(self):
        calls = self.exercise([0])
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][-3], URL)
        self.assertEqual(calls[0][-1], HASH)

    def test_timeout_or_failure_uses_exact_fallback_and_digest(self):
        for status in (124, 100):
            calls = self.exercise([status, 0])
            self.assertEqual(calls[1][-3], prefetch.archive_record(RECORD)[4])
            self.assertEqual(calls[1][-1], HASH)
            self.assertTrue(all("install" not in call for call in calls))

    def test_selected_official_archive_has_distinct_fallback(self):
        for primary_host in ("https://archive.ubuntu.com", "http://archive.ubuntu.com",
                             "https://ARCHIVE.ubuntu.com"):
            primary = URL.replace("http://us-east-2.ec2.archive.ubuntu.com", primary_host)
            record = RECORD.replace(URL, primary)
            name, size, digest, selected, fallback = prefetch.archive_record(record)
            self.assertEqual((name, size, digest, selected), (NAME, len(DATA), HASH, primary))
            self.assertEqual(fallback, URL.replace("http://us-east-2.ec2.archive.ubuntu.com",
                                                 "https://azure.archive.ubuntu.com"))
            calls = self.exercise([124, 0], record=record)
            self.assertEqual([call[-3] for call in calls], [primary, fallback])
            self.assertTrue(all(call[-1] == HASH for call in calls))
            self.assertEqual(calls[0][-2], calls[1][-2])
            self.exercise([124, 100], record=record)

    def test_both_mirrors_failed_never_populates_cache(self):
        self.exercise([124, 100])

    def test_hash_verification_failure_never_populates_cache(self):
        self.exercise([0], data=b"corrupt after apt verification")

    def test_symlink_and_changed_bytes_cannot_replace_existing_cache(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            cache = folder / "cache"
            cache.mkdir()
            existing = cache / NAME
            existing.write_bytes(b"previous verified cache")
            payload = folder / "payload"
            archive = folder / NAME
            archive.symlink_to(payload)
            with patch.object(prefetch, "CACHE", cache):
                for data in (b"x" * len(DATA), DATA + b"extra", DATA[:-1]):
                    payload.write_bytes(data)
                    with self.assertRaises(RuntimeError):
                        prefetch.cache_verified_archive(archive, len(DATA), HASH)
                    self.assertEqual(existing.read_bytes(), b"previous verified cache")
                    self.assertEqual(list(cache.iterdir()), [existing])
                payload.write_bytes(DATA)
                prefetch.cache_verified_archive(archive, len(DATA), HASH)
                payload.write_bytes(b"changed after copy")
                self.assertEqual(existing.read_bytes(), DATA)
                self.assertFalse(existing.is_symlink())

    def test_streamed_verification_covers_later_chunks_and_preserves_cache(self):
        data = b"CJK verification chunk\n" * 100_000 + b"tail"
        digest = "SHA256:" + hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            cache = folder / "cache"
            cache.mkdir()
            archive = folder / NAME
            archive.write_bytes(data)
            with patch.object(prefetch, "CACHE", cache):
                prefetch.cache_verified_archive(archive, len(data), digest)
                installed = cache / NAME
                self.assertEqual(installed.read_bytes(), data)
                self.assertEqual(installed.stat().st_mode & 0o777, 0o644)
                archive.write_bytes(data[:-1] + b"x")
                with self.assertRaisesRegex(RuntimeError, "verification failed"):
                    prefetch.cache_verified_archive(archive, len(data), digest)
                self.assertEqual(installed.read_bytes(), data)
                self.assertEqual(list(cache.iterdir()), [installed])

    def test_fifo_without_writer_is_rejected_without_blocking(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            cache = folder / "cache"
            cache.mkdir()
            fifo = folder / NAME
            os.mkfifo(fifo)
            # Run out of process so a regression cannot hang the test suite.
            code = (
                "import importlib.util; from pathlib import Path; "
                f"s=importlib.util.spec_from_file_location('p', {str(ROOT / 'scripts/ci-prefetch-cjk.py')!r}); "
                "p=importlib.util.module_from_spec(s); s.loader.exec_module(p); "
                f"p.CACHE=Path({str(cache)!r}); p.cache_verified_archive(Path({str(fifo)!r}), {len(DATA)}, {HASH!r})"
            )
            result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=2)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("archive must be a regular file", result.stderr)
            self.assertEqual(list(cache.iterdir()), [])

    def test_wall_clock_limit_interrupts_continuous_output(self):
        with tempfile.TemporaryDirectory() as directory:
            start = time.monotonic()
            status = prefetch.bounded([sys.executable, "-c", "import time\nwhile True:\n print('.', flush=True); time.sleep(.03)"],
                                      cwd=directory, seconds=.15)
            self.assertEqual(status, 124)
            self.assertLess(time.monotonic() - start, 2)

    def test_real_apt_helper_rejects_wrong_hash_without_network(self):
        with tempfile.TemporaryDirectory() as directory:
            source, target = Path(directory) / "source", Path(directory) / "target"
            source.write_bytes(DATA)
            for digest, success in ((HASH, True), ("SHA256:" + "0" * 64, False)):
                target.unlink(missing_ok=True)
                result = subprocess.run([prefetch.APT_HELPER, "download-file", source.as_uri(), str(target), digest],
                                        text=True, capture_output=True, timeout=5)
                self.assertEqual(result.returncode == 0, success, result.stderr)

    def test_opt_in_prefetch_is_after_strict_update_and_before_install(self):
        for prefetch_status in (0, 1):
            with tempfile.TemporaryDirectory() as directory:
                folder = Path(directory)
                source = folder / "ubuntu.sources"
                source.write_text("fixture")
                log = folder / "calls"
                sudo = folder / "sudo"
                sudo.write_text(
                    "#!/usr/bin/python3\nimport json, os, sys\n"
                    "with open(os.environ['LOG'], 'a') as f: f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                    "sys.exit(int(os.environ['FAIL']) if sys.argv[1] == '/usr/bin/python3' else 0)\n"
                )
                sudo.chmod(0o755)
                env = dict(os.environ, PATH=str(folder) + ":/usr/bin:/bin", LOG=str(log),
                           FAIL=str(prefetch_status), JWM_CI_APT_SOURCES=str(source), JWM_CI_PREFETCH_CJK="1")
                result = subprocess.run(["/bin/bash", str(ROOT / "scripts/ci-install-deps.sh"), "fonts-noto-cjk", "grim"],
                                        env=env, capture_output=True, text=True, timeout=5)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                self.assertEqual(result.returncode, prefetch_status, result.stderr)
                self.assertEqual(calls[0][-1], "update")
                self.assertIn("APT::Update::Error-Mode=any", calls[0])
                self.assertEqual(calls[1][0], "/usr/bin/python3")
                self.assertTrue(calls[1][1].endswith("/ci-prefetch-cjk.py"))
                self.assertEqual(calls[1][2:], calls[0][1:-3])
                self.assertEqual(len(calls), 3 if prefetch_status == 0 else 2)
                if not prefetch_status:
                    self.assertEqual(calls[2][-5:], ["install", "-y", "--no-install-recommends", "fonts-noto-cjk", "grim"])

    def test_download_directory_has_only_apt_owner_and_private_mode(self):
        folder = Mock()
        account = Mock(pw_uid=42, pw_gid=65534)
        with patch.object(prefetch.pwd, "getpwnam", return_value=account) as lookup, \
             patch.object(prefetch.os, "chown") as chown:
            prefetch.prepare_download_directory(folder)
        lookup.assert_called_once_with("_apt")
        chown.assert_called_once_with(folder, 42, 65534)
        folder.chmod.assert_called_once_with(0o700)

    def test_sandbox_setup_failure_stops_before_any_acquisition(self):
        for error in (KeyError("_apt"), PermissionError("chown")):
            selected = subprocess.CompletedProcess([], 0, RECORD, "")
            with patch.object(prefetch.subprocess, "run", return_value=selected), \
                 patch.object(prefetch, "prepare_download_directory", side_effect=error), \
                 patch.object(prefetch, "bounded") as acquire:
                with self.assertRaises(type(error)):
                    prefetch.prefetch([])
                acquire.assert_not_called()

    def test_root_runner_apt_helper_keeps_sandbox_for_local_verification(self):
        # CI invokes this test file as root as well as unprivileged. The normal
        # local suite cannot chown; the explicit runner mode below cannot skip.
        if "--root-sandbox" not in sys.argv:
            self.skipTest("requires explicit root-sandbox runner validation")
        self.assertEqual(os.geteuid(), 0, "root-sandbox validation requires root")
        with tempfile.TemporaryDirectory(prefix="jwm-cjk-test-", dir="/tmp") as directory:
            folder = Path(directory)
            prefetch.prepare_download_directory(folder)
            source = folder / "source"
            source.write_bytes(DATA)
            source.chmod(0o644)
            for digest, success in ((HASH, True), ("SHA256:" + "0" * 64, False)):
                target = folder / "target"
                target.unlink(missing_ok=True)
                result = subprocess.run([prefetch.APT_HELPER, "download-file", source.as_uri(), str(target), digest],
                                        capture_output=True, text=True, timeout=5)
                self.assertEqual(result.returncode == 0, success, result.stderr)
                self.assertNotIn("unsandboxed", result.stderr)
                self.assertNotIn("can not drop privileges", result.stderr)

    def test_chrome_focus_prefetch_default_has_narrow_scope(self):
        workflow = (ROOT / ".github/workflows/files-jwm-chrome-focus.yml").read_text()
        name = "Files Chrome focus on nested JWM"
        self.assertIn(f"name: {name}\n", workflow)
        self.assertIn("bash scripts/ci-install-deps.sh", workflow)
        self.assertIn("fonts-noto-cjk", workflow)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            source = folder / "ubuntu.sources"
            source.write_text("fixture")
            sudo = folder / "sudo"
            sudo.write_text('#!/bin/sh\necho "$1"\n')
            sudo.chmod(0o755)
            for actions, job, package, override, expected in [
                ("true", name, "fonts-noto-cjk", None, True),
                ("true", name, "fonts-noto-cjk", "0", False),
                ("true", name, "fonts-dejavu-core", None, False),
                ("true", "Other job", "fonts-noto-cjk", None, False),
                ("false", name, "fonts-noto-cjk", None, False),
            ]:
                with self.subTest(actions=actions, job=job, package=package, override=override):
                    env = dict(PATH=str(folder) + ":/usr/bin:/bin", GITHUB_ACTIONS=actions,
                               GITHUB_WORKFLOW=job, JWM_CI_APT_SOURCES=str(source))
                    if override is not None:
                        env["JWM_CI_PREFETCH_CJK"] = override
                    result = subprocess.run(
                        ["/bin/bash", str(ROOT / "scripts/ci-install-deps.sh"), "xvfb", package],
                        env=env, capture_output=True, text=True, check=True, timeout=5)
                    prefetch = ["/usr/bin/python3"] if expected else []
                    self.assertEqual(result.stdout.splitlines(), ["apt-get", *prefetch, "apt-get"])

    def test_only_native_job_opts_in_with_bounded_step_and_job_deadlines(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertEqual(workflow.count('JWM_CI_PREFETCH_CJK: "1"'), 1)
        native = workflow.split("\n  native-apps:\n", 1)[1].split("\n    steps:\n", 1)[0]
        self.assertIn("\n    timeout-minutes: 25\n", "\n" + native + "\n")
        self.assertIn('timeout-minutes: 15\n        env:\n          JWM_CI_PREFETCH_CJK: "1"', workflow)
        self.assertIn("fonts-noto-cjk sway wtype grim", workflow)


if __name__ == "__main__":
    unittest.main(argv=[arg for arg in sys.argv if arg != "--root-sandbox"])
