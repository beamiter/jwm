#!/usr/bin/env python3
"""Verify GitHub Actions acceptance for one full SHA on a push or manual dispatch."""

import argparse
from email.utils import parsedate_to_datetime
from http.client import IncompleteRead
import json
import os
import re
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen


PROFILES = (
    "no-backends", "x11rb", "xcb", "wayland-nested", "wayland-udev",
    "remote-x11", "xcb-remote", "all-backends-no-media",
)

# Job names are the Actions matrix display names. The selected steps distinguish
# an actual display/filesystem acceptance run from a successful job with skips.
REQUIRED = {
    "ci.yml": {
        **{f"Feature profile ({name})": ("Check all targets without default backends",) for name in PROFILES},
        "Enumerate Rust feature profiles": (),
        "Rustfmt": ("Check formatting",),
        "Check, Clippy, and test": ("Check all targets and run Clippy", "Run tests"),
        "Minimum supported Rust version": ("Check all targets on the MSRV",),
        "Native applications (Cairo/Pango)": (),
        "Portal (xdg-desktop-portal ScreenCast backend)": (),
        "Bridge and player (notifications, MPRIS and decoding)": (),
        "Standalone tao_softbuffer_bar": (),
        "Video demo (Rust, Python, and shell)": (),
    },
    "file-workspace.yml": {
        "File Workspace stable Rustfmt and Clippy": ("Format and lint all Files manifests",),
        "File Workspace local provider": (
            "Check and test the isolated core",
            "Check the isolated local filename index",
            "Check the isolated durable operation service",
            "Review recorded files on two disposable ext4 images",
            "Verify folder usage skips nested mount boundaries",
            "Verify copy and cross-volume moves on disposable FAT volumes",
        ),
        "File Workspace GTK4 browser": (
            "Check the shared Markdown renderer",
            "Build and drive the native browser",
            "Verify clipboard and external URI drag across real processes",
            "Verify native Wayland mapping and navigation",
        ),
    },
    "wayland-terminal-acceptance.yml": {
        "acceptance (wayland-winit)": (
            "Drive Files into a real Wayland terminal",
            "Drive a physical Files drag between two nested Wayland windows",
        ),
    },
    "remote-window-safety.yml": {"window-safety": ()},
    "remote-wayland-safety.yml": {
        "surface-safety": (), "Mandatory optimized 1080p natural expiry": (),
    },
}


def rate_delay(headers):
    # GitHub may give either a relative Retry-After or an absolute reset epoch.
    delays = []
    retry = headers.get("Retry-After")
    if retry:
        try:
            delays.append(int(retry))
        except ValueError:
            try:
                delays.append(parsedate_to_datetime(retry).timestamp() - time.time())
            except (ValueError, TypeError, OverflowError):
                pass
    reset = headers.get("X-RateLimit-Reset", "")
    if headers.get("X-RateLimit-Remaining") == "0" and reset.isdecimal():
        delays.append(int(reset) - time.time())
    return max(1, *delays) if delays else None


def fetch_page(request, deadline):
    backoff = 3
    while True:
        timeout = 30
        if deadline is not None:
            timeout = min(timeout, deadline - time.monotonic())
            if timeout <= 0:
                raise TimeoutError("Actions receipt verification deadline reached")
        try:
            with urlopen(request, timeout=timeout) as response:
                return json.load(response)
        except HTTPError as exc:
            rate_limited = exc.code == 429 or (
                exc.code == 403 and (
                    exc.headers.get("X-RateLimit-Remaining") == "0"
                    or exc.headers.get("Retry-After") is not None
                )
            )
            exc.close()
            if not rate_limited and not 500 <= exc.code < 600:
                raise
            reason = f"GitHub API rate limit (HTTP {exc.code})" if rate_limited else str(exc)
            delay = rate_delay(exc.headers) or (60 if rate_limited else backoff)
        except (URLError, ConnectionError, TimeoutError, IncompleteRead) as exc:
            reason, delay = str(exc), backoff

        if deadline is None or delay >= deadline - time.monotonic():
            raise OSError(f"{reason}; next retry in {delay:.0f}s exceeds the wait budget")
        print(f"{reason}; retrying the request in {delay:.0f}s", file=sys.stderr, flush=True)
        time.sleep(delay)
        backoff = min(30, backoff * 2)


def pages(repo, endpoint, key, deadline=None):
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    base = f"https://api.github.com/repos/{repo}/actions/{endpoint}"
    rows = []
    number = 1
    while True:
        request = Request(f"{base}&page={number}", headers={"Accept": "application/vnd.github+json"})
        if token:
            request.add_unredirected_header("Authorization", f"Bearer {token}")
        page = fetch_page(request, deadline)
        rows.extend(page[key])
        if len(rows) == page["total_count"] and len({row["id"] for row in rows}) == len(rows):
            return rows
        if len(page[key]) < 100:
            raise ValueError(f"incomplete or inconsistent GitHub pagination of {key}")
        number += 1


def job_problems(jobs, required):
    by_name = {job["name"]: job for job in jobs}
    problems = []
    for name, steps in required.items():
        job = by_name.get(name)
        if job is None:
            problems.append(f"missing job: {name}")
        elif job["status"] != "completed" or job["conclusion"] != "success":
            problems.append(f"{name}: {job['conclusion'] or job['status']} {job['html_url']}")
        else:
            outcomes = {step["name"]: step["conclusion"] for step in job["steps"]}
            for step in steps:
                if outcomes.get(step) != "success":
                    problems.append(f"{step}: {outcomes.get(step, 'missing')} {job['html_url']}")
    # Include URLs of failed jobs even for workflows without a prescribed matrix.
    for job in jobs:
        if job["name"] not in required and job["conclusion"] not in ("success", "skipped"):
            problems.append(f"{job['name']}: {job['conclusion'] or job['status']} {job['html_url']}")
    return problems


def inspect(repo, sha, ref, event, checked, deadline=None):
    query = urlencode({"head_sha": sha, "branch": ref, "event": event, "per_page": 100})
    latest = {}
    for run in pages(repo, f"runs?{query}", "workflow_runs", deadline):
        if (run["head_sha"], run["head_branch"], run["event"]) != (sha, ref, event):
            continue
        path = run["path"]
        if path not in latest or run["id"] > latest[path]["id"]:
            latest[path] = run

    missing = {f".github/workflows/{name}" for name in REQUIRED} - latest.keys()
    report = [f"missing  {path}" for path in sorted(missing)]
    pending, failed = bool(missing), False
    for path, run in sorted(latest.items()):
        attempt = run["run_attempt"]
        label = f"{path} (attempt {attempt}) {run['html_url']}"
        if run["status"] != "completed":
            report.append(f"{run['status']}  {label}")
            pending = True
            continue
        key = (run["id"], attempt, run["conclusion"])
        if key not in checked:
            jobs = pages(repo, f"runs/{run['id']}/attempts/{attempt}/jobs?per_page=100", "jobs", deadline)
            for job in jobs:
                if (job["head_sha"], job["run_id"], job["run_attempt"]) != (sha, run["id"], attempt):
                    raise ValueError(f"job belongs to another SHA, run or attempt: {job['html_url']}")
            required = REQUIRED.get(path.removeprefix(".github/workflows/"), {})
            checked[key] = job_problems(jobs, required)
        problems = checked[key]
        ok = run["conclusion"] == "success" and not problems
        failed |= not ok
        report.append(f"{'success' if ok else 'failed'}  {label} [{run['conclusion']}]")
        report.extend(f"  {problem}" for problem in problems)
    return (1 if failed else 2 if pending else 0), "\n".join(report)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sha", help="full 40-character Git commit SHA")
    parser.add_argument("--repo", default="beamiter/jwm")
    parser.add_argument("--ref", default="master", help="short branch name")
    parser.add_argument("--event", choices=("push", "workflow_dispatch"), default="push")
    parser.add_argument("--wait", type=int, default=0, metavar="SECONDS",
                        help="poll for pending or missing runs until the timeout")
    args = parser.parse_args()
    if not re.fullmatch("[0-9a-fA-F]{40}", args.sha) or args.wait < 0:
        parser.error("a full Git SHA and a nonnegative wait are required")
    if not re.fullmatch(r"[\w.-]+/[\w.-]+", args.repo):
        parser.error("--repo must be OWNER/REPO")
    sha = args.sha.lower()
    print(f"{args.repo} {args.ref} {args.event} {sha}", flush=True)
    deadline = time.monotonic() + args.wait if args.wait else None
    interval = 30 if os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") else 90
    checked, previous = {}, None
    while True:
        status, report = inspect(args.repo, sha, args.ref, args.event, checked, deadline)
        if report != previous:
            print(report, flush=True)
            previous = report
        if status != 2 or deadline is None:
            return status
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return status
        time.sleep(min(interval, remaining))
        if time.monotonic() >= deadline:
            return status


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, IndexError) as exc:
        sys.exit(f"Cannot verify Actions receipts: {exc}")
