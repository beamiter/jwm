#!/usr/bin/env python3
"""Run the six real remote regressions concurrently on Linux.

Use taskset externally to constrain all builds, workers and their children:
  taskset -c 0-3 scripts/test-remote-concurrency.py --workers 2 --rounds 3
The tests require headless EGL/GL. Only test names and aggregate results are printed.
"""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
HOST = "remote::host::"
VIEWER = HOST + "wayland_viewer_integration::"
POINTER = VIEWER + "host_pointer_integration::"
TESTS = (
    HOST + "host_pointer_integration::actual_tcp_pointer_host_requires_new_drawn_frame_for_every_action",
    HOST + "host_pointer_integration::actual_tcp_pointer_request_before_ack_cannot_be_authorized_retroactively",
    VIEWER + "host_control_integration::actual_wayland_control_scroll_tcp_click_type_both_directions_and_no_waiting_replay",
    VIEWER + "host_lossless_integration::actual_static_lossless_tcp_blinking_tile_does_not_starve_exact_text",
    POINTER + "pointer_lossless_integration::actual_pointer_lossless_800x600_multibatch_reaches_exact_and_remains_clickable",
    POINTER + "popup_action_integration::authenticated_popup_click_before_refresh_is_accepted_exactly_once",
)


def cleanup(process):
    # waitid leaves the leader unreaped, so its group ID cannot be reused.
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


def run_batch(command, count, timeout):
    env = dict(os.environ, JWM_REQUIRE_HEADLESS_GL="1")
    env.pop("RUST_TEST_NOCAPTURE", None)
    deadline = time.monotonic() + timeout
    with ExitStack() as stack:
        workers = []
        for _ in range(count):
            # Separate stdout from renderer diagnostics. A file also prevents
            # one worker blocking another on a full output pipe.
            output = stack.enter_context(tempfile.TemporaryFile())
            process = subprocess.Popen(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                                       stdout=output, stderr=subprocess.DEVNULL,
                                       start_new_session=True)
            stack.callback(cleanup, process)
            workers.append((process, output))
        pending = {p.pid for p, _ in workers}
        while pending and time.monotonic() < deadline:
            for pid in list(pending):
                if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT):
                    pending.remove(pid)
            if pending:
                time.sleep(0.05)
        results = []
        for process, output in workers:
            if process.pid in pending:
                results.append((None, ""))
                continue
            status = os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
            code = status.si_status if status.si_code == os.CLD_EXITED else -status.si_status
            output.seek(0)
            results.append((code, output.read().decode("utf-8", "replace")))
        return results


def build():
    command = ["cargo", "test", "--locked", "--lib", "--no-run", "--message-format=json"]
    (code, output), = run_batch(command, 1, 1800)
    if code != 0:
        raise ValueError("build failed")
    found = set()
    for line in output.splitlines():
        event = json.loads(line)
        target = event.get("target", {})
        if (event.get("reason") == "compiler-artifact" and target.get("name") == "jwm"
                and "lib" in target["kind"] and event["profile"]["test"] and event.get("executable")):
            found.add(Path(event["executable"]))
    if len(found) != 1:
        raise ValueError("expected one jwm library test executable")
    return found.pop()


def check(code, output):
    lines = output.splitlines()
    failed = []
    for name in TESTS:
        prefix = f"test {name} ... "
        if [line for line in lines if line.startswith(prefix)] != [prefix + "ok"]:
            failed.append(name)
    summaries = [line for line in lines if line.startswith("test result:")]
    expected = f"test result: ok. {len(TESTS)} passed; 0 failed; 0 ignored; 0 measured;"
    success = (code == 0 and not failed and len(summaries) == 1
               and summaries[0].startswith(expected))
    return success, failed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="existing jwm libtest executable, skipping Cargo")
    parser.add_argument("--workers", type=int, choices=range(1, 9), default=2)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=1)
    args = parser.parse_args()
    binary = args.binary.resolve() if args.binary else build()
    command = [binary, "--color=never", "--format=pretty", f"--test-threads={len(TESTS)}", "--exact", *TESTS]
    all_ok = True
    for iteration in range(1, args.rounds + 1):
        start = time.monotonic()
        results = run_batch(command, args.workers, 180)
        passed = clean = 0
        for worker, (code, output) in enumerate(results, 1):
            ok, failed = check(code, output)
            passed += len(TESTS) - len(failed)
            clean += int(ok)
            if not ok:
                reason = "timeout" if code is None else f"exit={code}"
                print(f"round={iteration} worker={worker} {reason} "
                      f"failed_or_missing={','.join(failed) or 'harness'}", flush=True)
        all_ok &= clean == args.workers
        print(f"round={iteration} workers_ok={clean}/{args.workers} "
              f"tests_ok={passed}/{args.workers * len(TESTS)} "
              f"elapsed={time.monotonic() - start:.2f}s", flush=True)
    return 0 if all_ok else 1


def interrupt(*_):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, ValueError, KeyError) as error:
        sys.exit(f"Could not build or run the JWM library tests ({type(error).__name__}).")
