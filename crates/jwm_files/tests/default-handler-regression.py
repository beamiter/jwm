#!/usr/bin/env python3
"""Run private-profile association regressions and emit their actual results.

This runner records unittest outcomes, including individual subtests. The suites
own the temporary HOME/XDG fixtures; no desktop preference is queried outside
those fixtures. The version probes below also receive a disposable environment.
"""

import argparse
from collections import Counter
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import traceback
import unittest


TESTS = Path(__file__).resolve().parent
REPOSITORY = TESTS.parents[2]
SUITES = ("test-default-handler.py", "test-session-choice.py")
SOURCES = (
    "crates/jwm_files/scripts/jwm-files-default",
    "crates/jwm_files/tests/test-default-handler.py",
    "crates/jwm_files/tests/test-session-choice.py",
    "crates/jwm_files/tests/default-handler-regression.py",
    "crates/jwm_files/data/org.jwm.Files.desktop",
    "scripts/set-jwm-defaults.py",
    "bridge/dist/jwm-player.desktop",
    "bridge/dist/jwm-video.desktop",
    "crates/jwm_apps/dist/org.jwm.Notes.desktop",
    "crates/jwm_apps/dist/org.jwm.ImageViewer.desktop",
)


def source_hashes():
    return {name: hashlib.sha256((REPOSITORY / name).read_bytes()).hexdigest()
            for name in SOURCES}


def utc_now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def tool_versions():
    result = {"python": platform.python_version(), "platform": platform.platform()}
    with tempfile.TemporaryDirectory(prefix="jwm-default-versions-") as temporary:
        root = Path(temporary)
        env = {"HOME": str(root), "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
               "LC_ALL": "C", "XDG_CONFIG_HOME": str(root / "config"),
               "XDG_CONFIG_DIRS": str(root / "system-config"),
               "XDG_DATA_HOME": str(root / "data"), "XDG_DATA_DIRS": str(root / "system-data"),
               "XDG_STATE_HOME": str(root / "state"), "XDG_CACHE_HOME": str(root / "cache"),
               "XDG_RUNTIME_DIR": str(root), "DBUS_SESSION_BUS_ADDRESS": "unix:path=" + str(root / "no-bus")}
        for name, arguments in (("gio", ["version"]), ("xdg-mime", ["--version"]),
                                ("update-desktop-database", ["--version"])):
            executable = shutil.which(name)
            if executable is None:
                result[name] = {"available": False}
                continue
            try:
                completed = subprocess.run([executable, *arguments], env=env, cwd=root,
                                           stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           text=True, timeout=5, check=False)
                result[name] = {"available": True, "exit_code": completed.returncode,
                                "version": (completed.stdout + completed.stderr).strip()}
            except (OSError, subprocess.TimeoutExpired) as error:
                result[name] = {"available": True, "error": str(error)}
    return result


class RecordedResult(unittest.TextTestResult):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.records = []
        self.active = {}
        self.started = {}

    def record_for(self, test):
        identity = test.id()
        if identity not in self.active:
            record = {"id": identity, "status": "running", "subtests": []}
            self.active[identity] = record
            self.records.append(record)
        return self.active[identity]

    def startTest(self, test):
        super().startTest(test)
        self.record_for(test)
        self.started[test.id()] = time.monotonic()

    def stopTest(self, test):
        record = self.record_for(test)
        if record["status"] == "running":
            outcomes = {subtest["status"] for subtest in record["subtests"]}
            record["status"] = ("error" if "error" in outcomes else
                                "failed" if "failed" in outcomes else "passed")
        record["duration_seconds"] = round(time.monotonic() - self.started.pop(test.id()), 6)
        super().stopTest(test)

    def addSuccess(self, test):
        super().addSuccess(test)
        self.record_for(test)["status"] = "passed"

    def addFailure(self, test, error):
        super().addFailure(test, error)
        self.record_for(test).update(status="failed", traceback=self._exc_info_to_string(error, test))

    def addError(self, test, error):
        super().addError(test, error)
        self.record_for(test).update(status="error", traceback=self._exc_info_to_string(error, test))

    def addSkip(self, test, reason):
        super().addSkip(test, reason)
        parent = getattr(test, "test_case", None)
        if parent is not None:
            self.record_for(parent)["subtests"].append({"id": test.id(), "status": "skipped", "reason": reason})
        else:
            self.record_for(test).update(status="skipped", reason=reason)

    def addExpectedFailure(self, test, error):
        super().addExpectedFailure(test, error)
        self.record_for(test).update(status="expected_failure", traceback=self._exc_info_to_string(error, test))

    def addUnexpectedSuccess(self, test):
        super().addUnexpectedSuccess(test)
        self.record_for(test)["status"] = "unexpected_success"

    def addSubTest(self, test, subtest, error):
        super().addSubTest(test, subtest, error)
        status = ("passed" if error is None else
                  "failed" if issubclass(error[0], test.failureException) else "error")
        record = {"id": subtest.id(), "status": status}
        if error is not None:
            record["traceback"] = self._exc_info_to_string(error, subtest)
        self.record_for(test)["subtests"].append(record)


def write_report(path, report):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        fd, temporary = tempfile.mkstemp(prefix=".jwm-regression-", dir=path.parent)
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            json.dump(report, output, ensure_ascii=False, indent=2, sort_keys=True)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, path)
        temporary = None
    finally:
        if temporary is not None:
            os.unlink(temporary)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json-report", type=Path, required=True,
                        help="write machine-readable test results to this file")
    parser.add_argument("--verbosity", type=int, choices=(0, 1, 2), default=2)
    args = parser.parse_args(argv)
    started_at = utc_now()
    started = time.monotonic()
    before = source_hashes()
    suite = unittest.TestSuite()
    load_errors = []
    for filename in SUITES:
        try:
            name = Path(filename).stem.replace("-", "_")
            spec = importlib.util.spec_from_file_location(name, TESTS / filename)
            module = importlib.util.module_from_spec(spec)
            sys.modules[name] = module
            spec.loader.exec_module(module)
            suite.addTests(unittest.defaultTestLoader.loadTestsFromModule(module))
        except Exception:
            load_errors.append({"suite": filename, "traceback": traceback.format_exc()})
    result = unittest.TextTestRunner(verbosity=args.verbosity, resultclass=RecordedResult).run(suite)
    after = source_hashes()
    changed = [name for name in before if before[name] != after[name]]
    statuses = Counter(record["status"] for record in result.records)
    subtests = Counter(subtest["status"] for record in result.records for subtest in record["subtests"])
    incomplete = bool(changed or statuses["skipped"] or statuses["expected_failure"] or subtests["skipped"])
    success = result.wasSuccessful() and not load_errors and not incomplete and result.testsRun > 0
    report = {
        "schema_version": 1,
        "started_at_utc": started_at,
        "finished_at_utc": utc_now(),
        "duration_seconds": round(time.monotonic() - started, 6),
        "outcome": ("passed" if success else "incomplete" if incomplete and result.wasSuccessful()
                    and not load_errors else "failed"),
        "summary": {"tests_run": result.testsRun, "test_outcomes": dict(sorted(statuses.items())),
                    "subtest_outcomes": dict(sorted(subtests.items())), "suite_load_errors": len(load_errors)},
        "runtime": tool_versions(),
        "source_sha256": before,
        "source_files_changed_during_run": changed,
        "suites": list(SUITES),
        "validation_scope": {
            "profiles": "All MIME reads/writes use temporary HOME and XDG config/data/state/cache/runtime roots.",
            "session_bus": "The Python fixtures use an unavailable private bus address; they do not contact the user's session bus.",
            "restart_and_upgrade": "Fresh helper processes, a new private runtime directory, helper replacement and the real media defaults updater model restart, relogin and upgrade.",
            "limits": "No physical reboot, real login session, or compositor launch is claimed. Native GTK/D-Bus smoke tests are separate from this report.",
        },
        "tests": result.records,
        "load_errors": load_errors,
    }
    write_report(args.json_report, report)
    print(f"Regression result: {report['outcome']}; {result.testsRun} tests; report: {args.json_report}", file=sys.stderr)
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
