#!/usr/bin/env python3
"""Drive the three real file managers on an owned X11/D-Bus session.

Only XTEST input changes application state. AT-SPI, X11 screenshots, the
application clipboard and an independent text handler provide observations.
This is software input-to-observation timing, including observer overhead;
it is not monitor presentation latency or a human reaction-time experiment.
"""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib
from urllib.parse import unquote, urlparse


TITLE = "JWM search benchmark viewer"
SEARCH_TITLE = "JWM Files · 查找子目录文件名"
RESET_QUERY = "jwm-benchmark-absent-reset"
POLL_SECONDS = 0.025
TIMING_METHOD = "xtest-to-atspi-visible-and-x11-capture-v3"
OPEN_FLOW = "native-result-open"


class Unsupported(RuntimeError):
    """The native UI cannot supply evidence required by this task."""


class ObservationChanged(RuntimeError):
    """A live native table changed while its public tree was being read."""


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2,
                                    allow_nan=False) + "\n", encoding="utf-8")


def path_from_uri(value):
    if value.startswith("file:"):
        uri = urlparse(value)
        if uri.netloc not in ("", "localhost"):
            raise ValueError("a non-local URI appeared in the result clipboard")
        return Path(unquote(uri.path))
    return Path(value)


def parse_config():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path)
    parser.add_argument("--app", choices=("jwm-files", "nemo", "nautilus"))
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--metadata", type=Path)
    parser.add_argument("--surface", choices=("fresh", "reused"))
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--max-attempts", type=int, default=60)
    parser.add_argument("--timeout-ms", type=int, default=60000)
    parser.add_argument("--post-validation-timeout-ms", type=int, default=60000)
    args = parser.parse_args()
    if args.config:
        config = json.loads(args.config.read_text(encoding="utf-8"))
    else:
        config = {key: str(value) if isinstance(value, Path) else value
                  for key, value in vars(args).items() if key != "config"}
        config["metadata"] = json.loads(args.metadata.read_text(encoding="utf-8"))
    for key in ("app", "binary", "manifest", "output_dir", "surface", "metadata"):
        if not config.get(key):
            parser.error("missing " + key)
    config.setdefault("samples", 30)
    config.setdefault("max_attempts", 60)
    config.setdefault("timeout_ms", 60000)
    config.setdefault("post_validation_timeout_ms", 60000)
    if (config["app"] not in ("jwm-files", "nemo", "nautilus")
            or config["surface"] not in ("fresh", "reused")
            or not 1 <= config["samples"] <= config["max_attempts"] <= 300
            or not 1000 <= config["timeout_ms"] <= 300000
            or not 1000 <= config["post_validation_timeout_ms"] <= 300000):
        parser.error("invalid benchmark schedule")
    return config


def private_session(config):
    display = os.environ.get("DISPLAY")
    if (not display or display != os.environ.get("JWM_SEARCH_PRIVATE_DISPLAY")
            or not os.environ.get("DBUS_SESSION_BUS_ADDRESS")):
        raise RuntimeError("refusing to use a display or D-Bus not owned by the benchmark")
    profile = Path(os.environ["JWM_SEARCH_PROFILE_ROOT"]).resolve()
    output = Path(os.environ["JWM_SEARCH_OUTPUT_ROOT"]).resolve()
    for variable in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
                     "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        if not Path(os.environ[variable]).resolve().is_relative_to(profile):
            raise RuntimeError(variable + " escapes the disposable profile")
    if not Path(config["output_dir"]).resolve().is_relative_to(output):
        raise RuntimeError("evidence directory escapes its owned output root")
    if os.environ.get("GSETTINGS_BACKEND") != "keyfile":
        raise RuntimeError("the isolated keyfile GSettings backend is required")
    return profile


class Native:
    def __init__(self, config):
        import gi
        gi.require_version("Gtk", "3.0")
        gi.require_version("Gdk", "3.0")
        from gi.repository import Gdk, Gio, Gtk
        import pyatspi
        self.Gdk, self.Gio, self.Gtk, self.atspi = Gdk, Gio, Gtk, pyatspi
        initialized, _argv = Gtk.init_check(None)
        if not initialized:
            raise RuntimeError("GTK could not connect to the owned display")
        self.config = config
        self.app = config["app"]
        if config["metadata"].get("open_flow", OPEN_FLOW) != OPEN_FLOW:
            raise ValueError("cohort open_flow differs from the actual native adapter")
        self.output = Path(config["output_dir"]).resolve()
        self.output.mkdir(parents=True, exist_ok=True)
        self.manifest_path = Path(config["manifest"]).resolve()
        self.manifest = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        self.scope = self.manifest_path.parent / self.manifest["root"]
        if config.get("scope_root") and Path(config["scope_root"]).resolve() != self.scope:
            raise ValueError("scope_root differs from the fixture scope")
        self.query = self.manifest["query"]
        self.targets = sorted(self.manifest["target_paths"], reverse=True)  # beta, alpha
        self.process = None
        self.process_log = None
        self.window = None
        self.panel = None
        self.trace = {}
        self.actions = 0
        self.started_ns = None
        self.task_clock_active = False
        self.pending_captures = []
        self.index_ready_observed_ns = None
        self.deadline = time.monotonic() + 30
        self.handles = {}
        self.viewer_events = self.output / "viewer-events.jsonl"
        self.viewer_events.touch()
        os.environ["JWM_SEARCH_VIEWER_EVENTS"] = str(self.viewer_events)
        os.environ["JWM_SEARCH_CORPUS_PARENT"] = str(self.manifest_path.parent)
        self.settings_evidence = []
        self.clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
        self.setup_settings()
        self.setup_viewer()

    def coordinate_context(self, window, title):
        geometry_text = self.run("xdotool", "getwindowgeometry", "--shell", window).stdout
        values = dict(line.split("=", 1) for line in geometry_text.splitlines() if "=" in line)
        origin = [int(values["X"]), int(values["Y"])]
        frame_text = self.run("xprop", "-id", window, "_GTK_FRAME_EXTENTS", check=False).stdout.strip()
        frame = [0, 0, 0, 0]
        if "=" in frame_text:
            parsed = [part.strip() for part in frame_text.split("=", 1)[1].split(",")]
            if len(parsed) == 4 and all(part.isdigit() for part in parsed):
                frame = [int(part) for part in parsed]
        # GTK4 4.14 deliberately returns (0, 0) for SCREEN component origins.
        # WINDOW includes widget ancestors; its origin is GtkWindow content,
        # offset inside the actual X11 surface by the published CSD shadows.
        gtk4_surface = self.app in ("jwm-files", "nautilus") and title != TITLE
        if os.environ.get("GDK_SCALE", "1") != "1":
            raise Unsupported("the coordinate adapter currently requires GDK_SCALE=1")
        offset = [origin[0] + frame[0], origin[1] + frame[2]] if gtk4_surface else [0, 0]
        screen = self.Gdk.get_default_root_window()
        return {"window_xid": str(window), "x11_client_origin": origin,
                "x11_geometry": {key: int(values[key]) for key in ("WIDTH", "HEIGHT")},
                "screen_bounds": [0, 0, screen.get_width(), screen.get_height()],
                "gtk_frame_extents": frame, "gtk_frame_extents_property": frame_text,
                "scale": 1, "chosen_offset": offset,
                "method": "gtk4-window-plus-x11-origin-and-csd" if gtk4_surface else "gtk3-screen"}

    def run(self, *args, check=True, timeout=5):
        result = subprocess.run([str(arg) for arg in args], capture_output=True,
                                text=True, timeout=timeout, check=False)
        if check and result.returncode:
            raise RuntimeError(f"{args[0]} failed ({result.returncode}): {result.stderr.strip()}")
        return result

    def pump(self):
        while self.Gtk.events_pending():
            self.Gtk.main_iteration_do(False)

    def wait(self, probe, reason):
        while time.monotonic() < self.deadline:
            self.pump()
            try:
                result = probe()
            except ObservationChanged:
                result = None
            if result:
                return result
            time.sleep(POLL_SECONDS)
        raise TimeoutError(reason)

    def event(self, kind, **detail):
        self.trace.setdefault("events", []).append(
            {"event": kind, "monotonic_ns": time.monotonic_ns(), **detail})

    def action(self, description, *args):
        self.actions += 1
        self.event("xtest-action", action=description, argv=list(args), ordinal=self.actions)
        self.run("xdotool", *args)
        self.pump()

    def key(self, chord, description=None):
        self.action(description or chord, "key", "--clearmodifiers", chord)

    def focus(self, window):
        self.run("xdotool", "windowfocus", "--sync", window)
        if self.run("xdotool", "getwindowfocus").stdout.strip() != str(window):
            raise RuntimeError("X11 focus verification failed")

    def windows(self, title=None):
        result = self.run("xdotool", "search", "--onlyvisible", "--name", ".", check=False)
        found = []
        for window in result.stdout.splitlines():
            name = self.run("xdotool", "getwindowname", window, check=False).stdout.rstrip("\n")
            if title is None or name == title:
                found.append((window, name))
        return found

    def app_window(self):
        if self.process is None:
            return None
        result = self.run("xdotool", "search", "--onlyvisible", "--pid", self.process.pid, check=False)
        for window in result.stdout.splitlines():
            name = self.run("xdotool", "getwindowname", window, check=False).stdout.rstrip("\n")
            if name != SEARCH_TITLE:
                return window
        return None

    def settings(self, schema, key, value):
        source = self.Gio.SettingsSchemaSource.get_default()
        specification = source.lookup(schema, True)
        if specification is None or not specification.has_key(key):
            raise Unsupported(f"required mode setting is unavailable: {schema}.{key}")
        self.run("gsettings", "set", schema, key, value)
        observed = self.run("gsettings", "get", schema, key).stdout.strip()
        self.settings_evidence.append({"schema": schema, "key": key,
                                       "requested": value, "observed": observed})
        if observed != value:
            # GVariant normalizes arrays and quoted strings; parse both values.
            from gi.repository import GLib
            if GLib.Variant.parse(None, observed, None, None) != GLib.Variant.parse(None, value, None, None):
                raise Unsupported(f"mode setting did not persist: {schema}.{key}")

    def setup_settings(self):
        # GTK3 (Nemo and the controlled viewer) uses the desktop accessibility
        # preference in addition to the GTK4 GTK_A11Y setting. This write is
        # confined to the runner's keyfile-backed disposable profile.
        self.settings("org.gnome.desktop.interface", "toolkit-accessibility", "true")
        if self.app == "nemo":
            self.settings("org.nemo.preferences", "default-folder-viewer", "'list-view'")
            self.settings("org.nemo.preferences", "show-reload-icon-toolbar", "true")
            self.settings("org.nemo.search", "search-files-recursively", "true")
            self.settings("org.nemo.search", "search-content-use-regex", "false")
            self.settings("org.nemo.search", "search-visible-columns", "['name', 'where']")
            self.settings("org.nemo.list-view", "default-visible-columns", "['name', 'where']")
            self.settings("org.nemo.list-view", "default-column-order", "['name', 'where', 'size', 'type', 'date_modified']")
        elif self.app == "nautilus":
            self.settings("org.gnome.nautilus.preferences", "recursive-search", "'always'")
            self.settings("org.gnome.nautilus.preferences", "fts-enabled", "false")
            self.settings("org.gnome.nautilus.preferences", "default-folder-viewer", "'list-view'")
            self.settings("org.gnome.nautilus.list-view", "default-visible-columns", "['name', 'where']")

    def setup_viewer(self):
        directory = Path(os.environ["XDG_DATA_HOME"]) / "applications"
        directory.mkdir(parents=True, exist_ok=True)
        viewer = Path(__file__).with_name("search_benchmark_viewer.py").resolve()
        # Desktop Exec quoting is not shell quoting. These are fixed absolute
        # paths, quoted per the desktop-entry specification.
        def quote(value):
            return '"' + str(value).replace('\\', '\\\\').replace('"', '\\"').replace('`', '\\`').replace('$', '\\$') + '"'
        identity = "org.jwm.SearchBenchmarkViewer.desktop"
        (directory / identity).write_text(
            "[Desktop Entry]\nType=Application\nName=JWM search benchmark viewer\n"
            f"Exec={quote(sys.executable)} {quote(viewer)} %f\n"
            "MimeType=text/plain;\nTerminal=false\nNoDisplay=true\n", encoding="utf-8")
        (Path(os.environ["XDG_CONFIG_HOME"]) / "mimeapps.list").write_text(
            "[Default Applications]\ntext/plain=" + identity + ";\n"
            "[Added Associations]\ntext/plain=" + identity + ";\n", encoding="utf-8")
        self.run("update-desktop-database", directory)

    def start_app(self):
        self.deadline = time.monotonic() + 25
        args = [self.config["binary"]]
        if self.app == "nemo":
            args += ["--no-desktop"]
        elif self.app == "nautilus":
            args += ["--new-window"]
        args.append(str(self.scope))
        log = self.output / f"application-{time.monotonic_ns()}.log"
        self.process_log = log.open("w", encoding="utf-8")
        self.process = subprocess.Popen(args, stdout=self.process_log, stderr=subprocess.STDOUT)
        self.window = self.wait(self.app_window, "file manager did not map a native window")
        self.run("xdotool", "windowsize", self.window, "1600", "1000")
        self.run("xdotool", "windowmove", self.window, "0", "0")
        self.focus(self.window)
        self.panel = None
        self.wait(lambda: any("projects" in n.get("name", "") for n in self.snapshot()["nodes"]),
                  "initial scoped folder was not visible")
        if self.app == "nemo":
            self.configure_nemo_columns()
        self.event("application-ready", pid=self.process.pid, window=self.window,
                   log=log.name, scope=str(self.scope))

    def stop_app(self):
        self.close_viewers()
        if self.process is not None:
            if self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait(timeout=4)
            self.process = None
        if self.process_log:
            self.process_log.close()
            self.process_log = None
        self.window = self.panel = None

    def close_viewers(self):
        for window, _ in self.windows(TITLE):
            self.focus(window)
            self.run("xdotool", "key", "--clearmodifiers", "ctrl+w", check=False)
        self.pump()

    def snapshot(self, window=None):
        """Save the accessibility surface without reading application internals."""
        snapshot_started_ns = time.monotonic_ns()
        during_task_clock = self.task_clock_active
        self.pump()
        window = window or self.panel or self.window
        title = self.run("xdotool", "getwindowname", window, check=False).stdout.rstrip("\n")
        coordinates = self.coordinate_context(window, title)
        desktop = self.atspi.Registry.getDesktop(0)
        roots = []
        fallback_roots = []
        pid = self.run("xdotool", "getwindowpid", window, check=False).stdout.strip()
        for app in desktop:
            try:
                try:
                    app_pid = str(app.get_process_id())
                except Exception:
                    app_pid = ""
                for child in app:
                    if child.name == title:
                        roots.append(child)
                    elif app_pid == pid and child.getState().contains(self.atspi.STATE_SHOWING):
                        fallback_roots.append(child)
            except Exception:
                continue
        if not roots and len(fallback_roots) == 1:
            roots = fallback_roots
        elif len(roots) > 1 or (not roots and len(fallback_roots) > 1):
            # Different native windows need different coordinate transforms.
            # Wait for an unambiguous title rather than applying this XID's
            # offset to another frame owned by the same application.
            self.event("accessibility-window-ambiguous", requested_xid=str(window),
                       requested_title=title, exact_matches=len(roots),
                       fallback_matches=len(fallback_roots))
            roots = []
        nodes, handles = [], {}
        remaining = 2000

        def visit(node, parent=None, depth=0):
            nonlocal remaining
            if remaining <= 0 or depth > 32:
                raise Unsupported("accessibility result tree exceeds the evidence bound")
            remaining -= 1
            identity = len(nodes)
            try:
                states = node.getState()
                showing = states.contains(self.atspi.STATE_SHOWING)
                visible = states.contains(self.atspi.STATE_VISIBLE)
                bounds = None
                bounds_screen = None
                bounds_window = None
                if showing:
                    try:
                        rect = node.queryComponent().getExtents(self.atspi.DESKTOP_COORDS)
                        bounds_screen = [rect.x, rect.y, rect.width, rect.height]
                        if coordinates["method"].startswith("gtk4"):
                            relative = node.queryComponent().getExtents(self.atspi.WINDOW_COORDS)
                            bounds_window = [relative.x, relative.y, relative.width, relative.height]
                            offset_x, offset_y = coordinates["chosen_offset"]
                            bounds = [relative.x + offset_x, relative.y + offset_y,
                                      relative.width, relative.height]
                        else:
                            bounds = bounds_screen
                    except Exception:
                        pass
                text = ""
                text_interface_available = False
                text_read_error = None
                try:
                    query = node.queryText()
                    text = query.getText(0, min(query.characterCount, 4096))
                    text_interface_available = True
                except Exception as error:
                    if states.contains(self.atspi.STATE_EDITABLE):
                        text_read_error = {"type": type(error).__name__, "reason": str(error)}
                value = {"id": identity, "parent": parent, "role": node.getRoleName(),
                         "name": node.name or "", "description": node.description or "",
                         "text": text, "text_interface_available": text_interface_available,
                         "text_read_error": text_read_error,
                         "showing": showing, "visible": visible, "bounds": bounds,
                         "bounds_screen": bounds_screen, "bounds_window": bounds_window,
                         "focused": states.contains(self.atspi.STATE_FOCUSED),
                         "editable": states.contains(self.atspi.STATE_EDITABLE),
                         "enabled": states.contains(self.atspi.STATE_ENABLED),
                         "selected": states.contains(self.atspi.STATE_SELECTED),
                         "busy": states.contains(self.atspi.STATE_BUSY), "children": []}
                nodes.append(value)
                handles[identity] = node
                for child in node:
                    if child is not None:
                        value["children"].append(visit(child, identity, depth + 1))
                return identity
            except Unsupported:
                raise
            except Exception as error:
                if len(nodes) == identity:
                    nodes.append({"id": identity, "parent": parent, "error": str(error), "children": []})
                return identity

        for root in roots:
            visit(root)
        self.handles = handles
        observed_ns = time.monotonic_ns()
        observation = {"monotonic_ns": observed_ns,
                       "duration_ms": (observed_ns - snapshot_started_ns) / 1e6,
                       "node_count": len(nodes), "during_task_clock": during_task_clock}
        self.trace.setdefault("snapshot_observations", []).append(observation)
        if self.app == "jwm-files" and during_task_clock and self.index_ready_observed_ns is None:
            labels = [s for node in nodes if node.get("showing") for s in self.strings(node)
                      if "目录已读取" in s]
            if labels:
                self.index_ready_observed_ns = observed_ns
                self.event("index-ready-label-observed-opportunistically", labels=labels,
                           upper_bound_ms=(observed_ns - self.started_ns) / 1e6,
                           input_was_not_delayed_for_this_observation=True)
        return {"window": window, "title": title, "coordinate_context": coordinates,
                **observation, "nodes": nodes}

    def capture(self, stem, snapshot=None):
        capture_started_ns = time.monotonic_ns()
        tree = snapshot or self.snapshot()
        tree_path = self.output / (stem + ".a11y.json")
        display = self.Gdk.Display.get_default()
        display.sync()
        root = self.Gdk.get_default_root_window()
        pixbuf = self.Gdk.pixbuf_get_from_window(root, 0, 0, root.get_width(), root.get_height())
        if pixbuf is None:
            raise RuntimeError("failed to capture the owned X11 framebuffer")
        captured_ns = time.monotonic_ns()
        image = self.output / (stem + ".png")
        if len(self.pending_captures) >= 6:
            raise RuntimeError("trial exceeded its bounded screenshot queue")
        event = {"event": "evidence-capture", "monotonic_ns": captured_ns,
                 "tree": tree_path.name, "screenshot": image.name,
                 "width": pixbuf.get_width(), "height": pixbuf.get_height(),
                 "captured_monotonic_ns": captured_ns,
                 "capture_ms": (captured_ns - capture_started_ns) / 1e6,
                 "during_task_clock": self.task_clock_active,
                 "artifact_write_deferred": True}
        self.trace.setdefault("events", []).append(event)
        self.pending_captures.append((pixbuf, tree, tree_path, image, event))
        return captured_ns

    def flush_captures(self):
        """Encode/hash evidence after timing; retain only six bounded frames."""
        if self.task_clock_active:
            raise RuntimeError("cannot write image artifacts while the task clock is active")
        failures = []
        for pixbuf, tree, tree_path, image, event in self.pending_captures:
            started_ns = time.monotonic_ns()
            try:
                write_json(tree_path, tree)
                pixbuf.savev(str(image), "png", [], [])
                tree_sha256 = digest(tree_path)
                screenshot_sha256 = digest(image)
                finished_ns = time.monotonic_ns()
                event.update(tree_sha256=tree_sha256, screenshot_sha256=screenshot_sha256,
                             artifact_write_started_ns=started_ns,
                             artifact_write_finished_ns=finished_ns,
                             artifact_write_ms=(finished_ns - started_ns) / 1e6,
                             artifact_write_outside_task_clock=True)
            except Exception as error:
                event["artifact_write_error"] = str(error)
                failures.append(str(error))
        self.pending_captures.clear()
        if failures:
            raise RuntimeError("evidence artifacts could not be saved: " + "; ".join(failures))

    @staticmethod
    def strings(node):
        return [str(node.get(key, "")) for key in ("name", "text", "description") if node.get(key)]

    def descendants(self, tree, node):
        yield node
        for index in node.get("children", []):
            yield from self.descendants(tree, tree["nodes"][index])

    def clickable(self, node):
        bounds = node.get("bounds")
        return (node.get("showing") and node.get("visible") and bounds
                and bounds[2] > 0 and bounds[3] > 0 and bounds[0] >= 0 and bounds[1] >= 0)

    def click(self, node, description):
        if not self.clickable(node):
            raise Unsupported("target has no visible on-screen accessible geometry")
        x, y, width, height = node["bounds"]
        self.action(description, "mousemove", str(x + min(width // 2, 120)),
                    str(y + height // 2), "click", "1")

    def focused_entry(self, tree):
        fields = [n for n in tree["nodes"] if n.get("editable") and self.clickable(n)]
        focused = [n for n in fields if n.get("focused")]
        if len(focused) == 1:
            return focused[0]
        searched = [n for n in fields if any("Search" in s or "文件名" in s for s in self.strings(n))]
        if len(searched) == 1:
            return searched[0]
        # GTK4's SearchEntry can expose the only editable entry but leave the
        # aggregate FOCUSED bit unset although its internal GtkText has focus.
        # Ctrl+F is the real invocation; verify pasted content independently.
        if self.app == "nautilus" and len(fields) == 1:
            return fields[0]
        return None

    def query_paste(self, value):
        self.clipboard.set_text(value, -1)
        self.pump()
        self.key("ctrl+v", "paste filename query")
        observed = self.wait(lambda: self.query_input_observation(self.snapshot(), value),
                             "the native search UI did not report the exact pasted query")
        self.event("query-input-observed", **observed)

    def query_input_observation(self, tree, value):
        fields = [node for node in tree["nodes"] if node.get("editable") and self.clickable(node)]
        matches = [node for node in fields if node.get("text") == value]
        detail = {"requested_query": value, "observed_title": tree["title"],
                  "observation_monotonic_ns": tree["monotonic_ns"],
                  "editable_entries_count": len(fields)}
        if len(matches) == 1:
            return {**detail, "method": "atspi-editable-text", "entry": matches[0]}
        # Nautilus 46's custom query editor exposes SEARCH_BOX/EDITABLE without
        # a Text interface. Its real native title changes with the actual query;
        # requiring its exact value also proves each distinct reset transition.
        if (self.app == "nautilus" and len(fields) == 1
                and tree["title"] == "Search for “" + value + "”"):
            return {**detail, "method": "native-search-window-title", "entry": fields[0]}
        return None

    def configure_nemo_columns(self):
        """Expose complete location text before timing, using the native UI."""
        tree = self.snapshot()
        headers = {node.get("name"): node for node in tree["nodes"]
                   if node.get("role") == "table column header" and self.clickable(node)}
        if "Name" not in headers or "Location" not in headers:
            raise Unsupported("Nemo's Name/Location columns are not both available")
        name, location = headers["Name"], headers["Location"]
        x, y, width, height = location["bounds"]
        desired_x = name["bounds"][0] + 230
        if x > desired_x + 20:
            self.action(("resize" if self.task_clock_active else "prepare: resize")
                        + " Name column to expose full Location paths",
                        "mousemove", str(x - 1), str(y + height // 2), "mousedown", "1",
                        "mousemove", "--sync", str(desired_x), str(y + height // 2), "mouseup", "1")
        def widened():
            observed = self.snapshot()
            header = next((node for node in observed["nodes"] if node.get("role") == "table column header"
                           and node.get("name") == "Location" and self.clickable(node)), None)
            return observed if header and header["bounds"][2] >= 900 else None
        adjusted = self.wait(widened, "Nemo's location column did not become wide enough for the complete fixture paths")
        self.event("nemo-location-column-prepared", observed_tree=adjusted,
                   task_clock_started=self.task_clock_active, minimum_location_width=900)

    def result_rows(self, tree):
        """Return every accessible result row, never only the expected names."""
        rows = []
        # GTK3's tree table exposes cells directly. Read its table interface to
        # preserve row boundaries and include every result, including decoys.
        for node in tree["nodes"]:
            if node.get("role") not in ("table", "tree table") or not node.get("showing"):
                continue
            if self.app == "nemo" and node.get("name") != "List View":
                # The navigation sidebar is a separate tree table. Its cells
                # are not search results and can initialize independently.
                continue
            try:
                table = self.handles[node["id"]].queryTable()
                if table.nRows > 100:
                    raise Unsupported("result table exceeds the 100-row evidence bound")
                table_rows = []
                for row_index in range(table.nRows):
                    cells = []
                    row_strings = []
                    for column in range(table.nColumns):
                        cell = table.getAccessibleAt(row_index, column)
                        if cell is None:
                            continue
                        identity = next((identity for identity, handle in self.handles.items() if handle == cell), None)
                        if identity is None:
                            self.event("native-table-observation-changed", node_id=node["id"],
                                       row=row_index, column=column,
                                       reason="live cell was not present in the saved tree; repeat the public observation")
                            raise ObservationChanged("native table grew or replaced a cell during observation")
                        saved = tree["nodes"][identity]
                        if not saved.get("showing"):
                            continue
                        cells.append(saved)
                        row_strings.extend(s for child in self.descendants(tree, saved) if child.get("showing")
                                           for s in self.strings(child))
                    if cells:
                        if any(".txt" in value for value in row_strings):
                            table_rows.append({"strings": list(dict.fromkeys(row_strings)), "node": cells[0],
                                               "cell_ids": [cell["id"] for cell in cells]})
                if table_rows:
                    rows.extend(table_rows)
                    return rows
            except (Unsupported, ObservationChanged):
                raise
            except Exception as error:
                self.event("native-table-interface-unavailable", node_id=node["id"], reason=str(error))
        for node in tree["nodes"]:
            if node.get("role") not in ("list item", "table row", "icon") or not node.get("showing"):
                continue
            children = list(self.descendants(tree, node))
            # Do not also count a wrapper containing nested result rows.
            if any(child is not node and child.get("role") in ("list item", "table row", "icon") for child in children):
                continue
            strings = [s for child in children if child.get("showing") for s in self.strings(child)]
            if any(".txt" in s for s in strings):
                click_node = node if self.clickable(node) else next((n for n in children if self.clickable(n)), node)
                rows.append({"strings": list(dict.fromkeys(strings)), "node": click_node,
                             "selected": node.get("selected", False)})
        return rows

    def relative(self, path):
        path = Path(path)
        if path.is_absolute():
            try:
                return path.relative_to(self.scope).as_posix()
            except ValueError:
                return "out-of-scope:" + str(path)
        return path.as_posix()

    def row_path_source(self, row):
        strings = row["strings"]
        files = []
        for text in strings:
            for line in text.splitlines():
                line = line.strip()
                if line.endswith(".txt") and ("/" in line or line.startswith("file:")):
                    return self.relative(path_from_uri(line)), line
                if line.endswith(".txt") and "/" not in line and len(line) < 255:
                    files.append(line)
        files = list(dict.fromkeys(files))
        if len(files) != 1:
            return None, None
        for text in strings:
            text = text.strip()
            if text.startswith("file:"):
                return self.relative(path_from_uri(text) / files[0]), text
            if text.startswith(str(self.scope) + "/") or text.startswith("projects/") or text.startswith("dataset/"):
                return self.relative(Path(text) / files[0]), text
            # Nemo's location column uses a home-relative display path.
            if text.startswith("~/"):
                return self.relative(Path(os.environ["HOME"]) / text[2:] / files[0]), text
        return None, None

    def row_path(self, row):
        return self.row_path_source(row)[0]

    @staticmethod
    def rect_contains(outer, inner):
        return (outer[0] <= inner[0] and outer[1] <= inner[1]
                and outer[0] + outer[2] >= inner[0] + inner[2]
                and outer[1] + outer[3] >= inner[1] + inner[3])

    @staticmethod
    def rects_overlap(left, right):
        return (max(left[0], right[0]) < min(left[0] + left[2], right[0] + right[2])
                and max(left[1], right[1]) < min(left[1] + left[3], right[1] + right[3]))

    @staticmethod
    def point_in_rect(point, rectangle):
        return (rectangle[0] <= point[0] < rectangle[0] + rectangle[2]
                and rectangle[1] <= point[1] < rectangle[1] + rectangle[3])

    def result_geometry(self, tree, rows):
        """Reject accessible names published before their text is allocated."""
        observed = []
        screen_bounds = tree.get("coordinate_context", {}).get("screen_bounds")
        for row in rows:
            path, source = self.row_path_source(row)
            click_node = row["node"]
            source_ids = row.get("cell_ids", [click_node["id"]])
            cells = [tree["nodes"][identity] for identity in source_ids]
            text_nodes = []
            for cell in cells:
                for node in self.descendants(tree, cell):
                    lines = [line.strip() for value in self.strings(node) for line in value.splitlines()]
                    if source is not None and source in lines and node.get("role") in ("label", "text", "table cell"):
                        text_nodes.append(node)
            boxes = [cell["bounds"] for cell in cells if self.clickable(cell)]
            click_box = click_node.get("bounds")
            geometry = {"path": path, "click_node_id": click_node.get("id"),
                        "click_bounds": click_box, "path_source": source,
                        "path_nodes": [{"id": node["id"], "bounds": node.get("bounds")}
                                       for node in text_nodes], "ready": False}
            if not boxes or not self.clickable(click_node) or click_box[2] <= 4 or click_box[3] <= 4:
                geometry["reason"] = "result row has no allocated text-sized geometry"
            else:
                x = min(box[0] for box in boxes)
                y = min(box[1] for box in boxes)
                row_box = [x, y, max(box[0] + box[2] for box in boxes) - x,
                           max(box[1] + box[3] for box in boxes) - y]
                geometry["row_bounds"] = row_box
                allocated = [node for node in text_nodes if self.clickable(node)
                             and node["bounds"][2] > 4 and node["bounds"][3] > 4
                             and self.rect_contains(row_box, node["bounds"])
                             and screen_bounds is not None
                             and self.rect_contains(screen_bounds, row_box)
                             and self.rect_contains(screen_bounds, node["bounds"])
                             and click_box[1] <= node["bounds"][1]
                             and click_box[1] + click_box[3] >= node["bounds"][1] + node["bounds"][3]]
                geometry["ready"] = path is not None and bool(allocated)
                if not geometry["ready"]:
                    geometry["reason"] = "path text is unallocated, outside its row, or outside the observed framebuffer"
            observed.append(geometry)
        for index, left in enumerate(observed):
            for right in observed[index + 1:]:
                if (left.get("row_bounds") and right.get("row_bounds")
                        and self.rects_overlap(left["row_bounds"], right["row_bounds"])):
                    left.update(ready=False, reason="result rows overlap")
                    right.update(ready=False, reason="result rows overlap")
        return observed

    def click_result(self, selected, rows):
        node, geometry = selected["node"], selected["geometry"]
        x, y, width, height = node["bounds"]
        point = [x + min(width // 2, 120), y + height // 2]
        if (not geometry["ready"] or not self.point_in_rect(point, geometry["row_bounds"])
                or any(other is not selected and self.point_in_rect(point, other["geometry"]["row_bounds"])
                       for other in rows if other["geometry"].get("row_bounds"))):
            raise RuntimeError("the XTEST selection point does not uniquely hit the intended allocated row")
        self.event("result-selection-hit-tested", result_path=geometry["path"], point=point,
                   row_bounds=geometry["row_bounds"])
        self.click(node, "select the instructed duplicate by its visible path")

    def clipboard_paths(self):
        for target in ("text/uri-list", "x-special/gnome-copied-files", "UTF8_STRING"):
            # A blocking xclip child can deadlock if this same Python process
            # still owns the clipboard used to paste the query. Pump our GTK
            # loop while requesting the public clipboard asynchronously.
            answer = []

            def received(_clipboard, selection, _data):
                value = selection.get_data()
                answer.append(None if value is None else bytes(value))

            self.clipboard.request_contents(self.Gdk.Atom.intern(target, False), received, None)
            stop = min(time.monotonic() + 3, self.deadline)
            while not answer and time.monotonic() < stop:
                self.pump()
                time.sleep(0.005)
            self.event("application-clipboard-read", target=target, responded=bool(answer),
                       byte_count=len(answer[0]) if answer and answer[0] is not None else None)
            if not answer or answer[0] is None:
                continue
            value = answer[0].decode("utf-8", errors="strict")
            lines = [s.strip() for s in value.splitlines()
                     if s.strip() and not s.startswith("#") and s.strip() not in ("copy", "cut")]
            if lines and all(s.startswith("file:") or s.startswith("/") for s in lines):
                return [self.relative(path_from_uri(s)) for s in lines]
        if time.monotonic() >= self.deadline:
            raise TimeoutError("public result clipboard did not respond before the validation deadline")
        raise RuntimeError("application clipboard did not expose selected file paths")

    def prepare_reused(self):
        self.close_viewers()
        self.deadline = time.monotonic() + self.config["timeout_ms"] / 1000
        self.focus(self.panel or self.window)
        tree = self.snapshot()
        previous = self.query_input_observation(tree, self.query)
        if previous is None:
            raise Unsupported("the previous search field cannot be uniquely identified")
        self.event("previous-query-input-observed", observed_tree=tree, **previous)
        self.click(previous["entry"], "prepare: focus previous query")
        self.key("ctrl+a", "prepare: select previous query")
        # A distinct completed miss prevents a previous result set from
        # satisfying the new query's visibility check.
        self.query_paste(RESET_QUERY)
        if self.app != "nautilus":
            self.key("Return", "prepare: submit distinct reset query")
        def reset_complete():
            tree = self.snapshot()
            if self.app == "jwm-files" and not self.query_input_observation(tree, RESET_QUERY):
                return None
            return tree if not self.result_rows(tree) and self.empty_search_complete(tree) else None

        cleared = self.wait(reset_complete, "the distinct reset query did not finish with an explicit empty result state")
        self.event("reset-query-cleared-results", native_empty_state=cleared)

    def observe_rows(self, trial, initial_tree=None):
        first_ns = None
        both_ns = None
        latest = initial_tree
        last_unready_geometry = None
        while time.monotonic() < self.deadline:
            tree = latest or self.snapshot()
            latest = None
            try:
                rows = self.result_rows(tree)
            except ObservationChanged:
                self.pump()
                time.sleep(POLL_SECONDS)
                continue
            if self.app == "nemo" and rows:
                location_header = next((node for node in tree["nodes"]
                                        if node.get("role") == "table column header"
                                        and node.get("name") == "Location" and self.clickable(node)), None)
                if not location_header or location_header["bounds"][2] < 900:
                    # If Nemo restores a distinct search-layout width, a real
                    # resize is part of the timed user task and counted.
                    self.configure_nemo_columns()
                    continue
            paths = [self.row_path(row) for row in rows]
            geometry = self.result_geometry(tree, rows)
            for result, dimensions in zip(rows, geometry):
                result["geometry"] = dimensions
            if any(not dimensions["ready"] for dimensions in geometry) and geometry != last_unready_geometry:
                self.event("result-layout-not-ready", observation_monotonic_ns=tree["monotonic_ns"],
                           result_geometry=geometry)
                last_unready_geometry = geometry
            correct = [path for path, dimensions in zip(paths, geometry)
                       if path in self.targets and dimensions["ready"]]
            if len(correct) == 2 and first_ns is None:
                # Both rows were already in the same observed frame. Serial
                # screenshot encoding must not invent a delay between them.
                first_ns = both_ns = self.capture(trial + "-first-and-both", tree)
            elif correct and first_ns is None:
                first_ns = self.capture(trial + "-first", tree)
            if len(correct) == 2 and both_ns is None:
                both_ns = self.capture(trial + "-both", tree)
            busy = any(n.get("busy") for n in tree["nodes"])
            complete, complete_evidence = self.search_complete(tree)
            all_allocated = all(dimensions["ready"] for dimensions in geometry)
            ready = ((bool(rows) and not busy and complete) if self.app == "jwm-files"
                     else both_ns is not None) and all_allocated
            # A Reload/empty state may still belong to the previous location
            # during query dispatch. Streaming adapters only advance once both
            # new target rows are visible; completion is audited after open.
            if ready:
                if self.app == "jwm-files" and (complete_evidence["first"] != 1 or
                                                complete_evidence["last"] != len(rows)):
                    raise RuntimeError("JWM's complete-page count exceeds the visible result evidence")
                if any(path is None for path in paths):
                    self.capture(trial + "-ambiguous", tree)
                    raise Unsupported("visible result location fields do not expose distinguishable complete paths")
                if len(paths) != len(set(paths)):
                    raise RuntimeError("duplicate accessible result rows")
                if self.app == "jwm-files":
                    self.event("native-search-complete", evidence=complete_evidence,
                               stage="before-native-result-open", outside_task_clock=False)
                else:
                    self.event("visible-results-ready-for-open", result_paths=paths,
                               native_completion_already_observed=complete,
                               completion_was_not_required_to_open=True)
                self.event("result-selection-basis", observed_tree=tree,
                           result_geometry=geometry, result_paths=paths)
                return rows, paths, first_ns, both_ns
            self.pump()
            time.sleep(POLL_SECONDS)
        raise TimeoutError("search did not expose a complete, distinguishable result set")

    def search_complete(self, tree):
        """Require a positive native completion state; quiet rows are not one."""
        visible = [node for node in tree["nodes"] if node.get("showing")]
        if self.app == "jwm-files":
            labels = list(dict.fromkeys(s for node in visible for s in self.strings(node)
                                        if "已到最后一页" in s))
            matches = [re.fullmatch(r"第 ([0-9]+)–([0-9]+) 项 · 已到最后一页", label) for label in labels]
            matches = [match for match in matches if match]
            evidence = {"method": "last-page-status-label", "labels": labels}
            if len(matches) == 1:
                evidence.update(first=int(matches[0].group(1)), last=int(matches[0].group(2)))
                return True, evidence
            return False, evidence
        if self.app == "nemo":
            buttons = [node for node in visible if node.get("role") in ("push button", "button")]
            reloads = [node for node in buttons if node.get("enabled") and
                       any(s.replace("_", "") in ("Reload", "Reload the current location")
                           for s in self.strings(node))]
            stops = [node for node in buttons if
                     any(s.replace("_", "") in ("Stop", "Stop loading the current location")
                         for s in self.strings(node))]
            return bool(reloads) and not stops, {"method": "nemo-allow-stop-reload-action",
                                                 "reload_buttons": reloads, "stop_buttons": stops}
        # Nautilus files-view.c only publishes this final short status while
        # priv->loading == FALSE. A completed search selects its first result.
        # The preceding distinct miss clears the previous selection/status.
        labels = [s for node in visible if node.get("role") == "label"
                  for s in self.strings(node)
                  if re.fullmatch(r'(?:[“"].+\.txt[”"]|[1-9][0-9]* items?) selected', s)]
        return bool(labels), {"method": "nautilus-final-selection-short-status", "labels": labels}

    def empty_search_complete(self, tree):
        labels = [s for node in tree["nodes"] if node.get("showing") for s in self.strings(node)]
        if self.app == "jwm-files":
            return "没有匹配的文件名。" in labels
        if self.app == "nemo":
            return any(s.rstrip(".") == "No files found" for s in labels)
        return "No Results Found" in labels

    def opened_receipt(self, offset):
        with self.viewer_events.open(encoding="utf-8") as stream:
            stream.seek(offset)
            for line in stream:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if event.get("event") == "open-failed":
                    raise RuntimeError("controlled viewer rejected the opened path: " + event.get("reason", ""))
                if event.get("event") == "visible-open":
                    return event
        return None

    def post_validate_results(self, trial, initial_paths, row):
        """Verify the final streaming result set after visible open stops time."""
        if self.task_clock_active:
            raise RuntimeError("complete-set validation cannot delay the visible-open task endpoint")
        started_ns = time.monotonic_ns()
        task_actions = self.actions
        timeout_ms = self.config["post_validation_timeout_ms"]
        self.deadline = time.monotonic() + timeout_ms / 1000
        self.event("post-validation-started", monotonic_ns=started_ns,
                   outside_task_clock=True, timeout_ms=timeout_ms)
        row["post_validation_stage"] = "restore-native-result-surface"
        try:
            self.close_viewers()
            self.focus(self.panel or self.window)
            row["post_validation_stage"] = "await-native-search-completion"

            def completed():
                tree = self.snapshot()
                complete, evidence = self.search_complete(tree)
                empty = self.empty_search_complete(tree)
                if not any(node.get("busy") for node in tree["nodes"]) and (complete or empty):
                    rows = self.result_rows(tree)
                    if all(value["ready"] for value in self.result_geometry(tree, rows)):
                        return tree, {**evidence, "explicit_empty_state": empty}, rows
                return None

            tree, evidence, complete_rows = self.wait(completed, "native search did not expose a positive final completion state")
            self.event("native-search-complete", evidence=evidence,
                       stage="after-verified-open", outside_task_clock=True)
            complete_paths = [self.row_path(value) for value in complete_rows]
            row["result_paths"] = complete_paths
            row["paths_distinguishable"] = all(path is not None for path in complete_paths)
            self.event("complete-native-result-paths", result_paths=complete_paths,
                       outside_task_clock=True, observed_tree=tree)
            self.capture(trial + "-complete-results", tree)
            row["post_validation_stage"] = "compare-complete-visible-result-set"
            if any(path is None for path in complete_paths):
                raise RuntimeError("the completed result set has a row without a distinguishable path")
            if Counter(complete_paths) != Counter(initial_paths):
                raise RuntimeError("the completed search differs from the initially visible duplicate set")
            if not complete_rows:
                raise RuntimeError("the completed native result set is empty")
            row["post_validation_stage"] = "copy-complete-result-set"
            self.click(complete_rows[0]["node"], "audit only: focus native result list")
            self.key("ctrl+a", "audit only: select all returned results")
            self.key("ctrl+c", "audit only: copy all returned result URIs")
            actual_paths = self.clipboard_paths()
            row["result_paths"] = actual_paths
            self.event("application-result-clipboard", result_paths=actual_paths,
                       outside_task_clock=True)
            row["post_validation_stage"] = "compare-clipboard-result-set"
            if Counter(actual_paths) != Counter(complete_paths):
                raise RuntimeError("the visible completed rows and the application's complete selection disagree")
            if time.monotonic() >= self.deadline:
                raise TimeoutError("complete-set validation arrived after its independent deadline")
            row["post_validation_stage"] = "completed"
        finally:
            finished_ns = time.monotonic_ns()
            row["post_validation_actions"] = self.actions - task_actions
            row["post_validation_ms"] = (finished_ns - started_ns) / 1e6
            row["post_validation_started_ns"] = started_ns
            row["post_validation_finished_ns"] = finished_ns
            self.event("post-validation-finished", monotonic_ns=finished_ns,
                       outside_task_clock=True, stage=row["post_validation_stage"],
                       post_validation_ms=row["post_validation_ms"],
                       post_validation_actions=row["post_validation_actions"])

    def retained_search(self, tree, paths, target):
        if tree["window"] != self.panel or tree["title"] != SEARCH_TITLE:
            return False
        if not self.query_input_observation(tree, self.query):
            return False
        complete, evidence = self.search_complete(tree)
        if not complete or evidence["first"] != 1 or evidence["last"] != len(paths):
            return False
        rows = self.result_rows(tree)
        selected = [self.row_path(row) for row in rows if row.get("selected")]
        return [self.row_path(row) for row in rows] == paths and selected == [target]

    def verify_retained_search(self, paths, target):
        started_ns = time.monotonic_ns()
        self.deadline = started_ns / 1e9 + self.config["post_validation_timeout_ms"] / 1000
        viewer = self.wait(lambda: next((w for w, _ in self.windows(TITLE)), None),
                           "the text handler did not map a viewer window")

        def has_real_focus(window):
            return all(self.run("xdotool", command, check=False).stdout.strip() == str(window)
                       for command in ("getactivewindow", "getwindowfocus"))

        self.wait(lambda: has_real_focus(viewer), "JWM x11rb did not activate and focus the opened viewer")
        self.event("natural-close-started", viewer_window=viewer, original_window=self.panel)
        self.run("xdotool", "key", "--clearmodifiers", "ctrl+w")
        self.wait(lambda: not self.windows(TITLE), "Ctrl+W did not close the focused viewer")

        def retained():
            if not has_real_focus(self.panel):
                return None
            tree = self.snapshot(self.panel)
            return tree if self.retained_search(tree, paths, target) else None

        try:
            tree = self.wait(retained, "JWM x11rb did not naturally refocus the original search with its selection")
        except TimeoutError:
            self.event("natural-focus-return-missing", expected_window=self.panel,
                       active_window=self.run("xdotool", "getactivewindow", check=False).stdout.strip(),
                       focused_window=self.run("xdotool", "getwindowfocus", check=False).stdout.strip(),
                       main_window=self.window)
            raise
        self.event("native-search-retained-after-open", outside_task_clock=True,
                   validation_started_ns=started_ns, observed_tree=tree)
        self.event("natural-focus-restored", window=self.panel, target=target)

    def verify_same_query_second_open(self, paths, first, trial):
        """Diagnostic only: a second verified open without a query reset."""
        panel = self.panel
        pid = str(self.process.pid)
        first_events = self.viewer_events.read_bytes().splitlines()
        if len(first_events) != 1 or self.relative(Path(first["opened_path"])) not in paths:
            raise RuntimeError("expected one unambiguous initial open receipt")
        first_target = self.relative(Path(first["opened_path"]))
        target, = [path for path in paths if path != first_target]

        def matching_rows():
            if self.windows(TITLE):
                return None
            if self.panel != panel or self.run("xdotool", "getwindowpid", panel).stdout.strip() != pid:
                raise RuntimeError("the original search window/process changed")
            tree = self.snapshot(panel)
            if not self.retained_search(tree, paths, first_target):
                return None
            rows = self.result_rows(tree)
            geometry = self.result_geometry(tree, rows)
            if not all(item["ready"] for item in geometry):
                return None
            for result, dimensions in zip(rows, geometry):
                result["geometry"] = dimensions
            return rows

        self.wait(matching_rows, "after first open: original result rows not ready")
        direction = "Down" if paths.index(target) > paths.index(first_target) else "Up"
        self.key(direction, "select the sibling using only the keyboard after returning")
        self.wait(lambda: self.retained_search(self.snapshot(panel), paths, target),
                  "keyboard selection did not reach the second result in the original search")
        offset = self.viewer_events.stat().st_size
        self.key("Return", "open the second result from the original query")
        opened = self.wait(lambda: self.opened_receipt(offset), "second open receipt missing")
        expected = self.manifest["target_paths"][target]
        if (Path(opened["opened_path"]) != self.scope / target
                or opened["opened_sha256"] != expected["sha256"]
                or opened["opened_content"] != expected["content"]
                or opened.get("paint_boundary") != "gdk-frame-clock-after-paint"
                or opened["after_paint_monotonic_ns"] <= first["after_paint_monotonic_ns"]):
            raise RuntimeError("second open did not verify the expected painted payload")
        viewer = self.wait(lambda: next((w for w, _ in self.windows(TITLE)), None),
                           "second text viewer was not visible")
        self.capture(trial + "-second-opened", self.snapshot(viewer))
        self.verify_retained_search(paths, target)
        if (self.panel != panel or self.run("xdotool", "getwindowpid", panel).stdout.strip() != pid
                or len(self.viewer_events.read_bytes().splitlines()) != 2):
            raise RuntimeError("unexpected window or extra handler event after second open")
        proof = {"kind": "same-query-two-opens", "same_window": panel, "pid": pid,
                 "query": self.query, "result_paths": paths,
                 "opens": [first, opened], "first_selection": "alt+Down", "second_selection": direction,
                 "timing_comparison": False}
        write_json(self.output / "same-query-pair.json", proof)
        self.event("same-query-two-opens", outside_task_clock=True, proof=proof)

    def trial(self, number, target, warmup=False):
        trial = f"{self.app}-{self.config['surface']}-{'warmup-' if warmup else ''}{number:03d}"
        self.trace = {"schema": "jwm-search-native-trace-1", "trial": trial,
                      "settings": self.settings_evidence, "events": [],
                      "poll_seconds": POLL_SECONDS,
                      "timing_method": TIMING_METHOD,
                      "open_flow": OPEN_FLOW,
                      "result_completion": ("positive-native-last-page-ordinal-before-native-result-open" if self.app == "jwm-files"
                                            else "positive-native-completion-and-full-set-after-verified-open"),
                      "post_validation_timeout_ms": self.config["post_validation_timeout_ms"],
                      "physical_presentation_measured": False}
        self.actions = 0
        self.started_ns = None
        self.task_clock_active = False
        self.pending_captures = []
        self.index_ready_observed_ns = None
        row = {**self.config["metadata"], "trial": trial, "outcome": "failed",
               "evidence": "observed", "query": self.query, "scope": self.manifest["root"],
               "mode": "recursive-filename-substring", "expected_target": target,
               "corpus_file_count": self.manifest["file_count"], "manifest_sha256": digest(self.manifest_path),
               "timing_method": TIMING_METHOD, "timeout_ms": self.config["timeout_ms"],
               "post_validation_timeout_ms": self.config["post_validation_timeout_ms"],
               "open_flow": OPEN_FLOW,
               "index_prep_ms": None, "index_cost_status": "foreground-search-work-in-e2e"}
        if self.app == "jwm-files":
            row["index_cost_status"] = "not-blocked-for-readiness; separate-worker-attachment-profile-required"
        try:
            if warmup or self.config["surface"] == "fresh":
                self.stop_app()
                self.start_app()
            else:
                if self.process is None or self.panel is None:
                    raise RuntimeError("a reused trial requires a successful separate warmup")
                self.prepare_reused()
            # Setup/reset actions are retained in the trace but not charged as
            # in-task actions. Start at the actual invocation of scoped search.
            self.actions = 0
            self.focus(self.panel or self.window)
            self.started_ns = time.monotonic_ns()
            self.task_clock_active = True
            self.deadline = time.monotonic() + self.config["timeout_ms"] / 1000
            self.event("search-invoked", monotonic_start_ns=self.started_ns)
            if self.panel is None:
                self.key("ctrl+shift+f" if self.app == "jwm-files" else "ctrl+f", "invoke scoped filename search")
                if self.app == "jwm-files":
                    self.panel = self.wait(lambda: next((w for w, _ in self.windows(SEARCH_TITLE)), None),
                                           "scoped filename search panel did not map")
                    self.focus(self.panel)
                else:
                    self.panel = self.window
            tree = self.wait(lambda: (lambda t: t if self.focused_entry(t) else None)(self.snapshot()),
                             "filename search field is not visibly focused")
            if self.config["surface"] == "reused" and not warmup:
                self.key("ctrl+a", "select reset query")
            # JWM queues Enter while its on-demand index is building. Input
            # overlaps index construction just as it does in a normal user
            # task; no extra readiness wait is inserted for measurement.
            self.query_paste(self.query)
            if self.app != "nautilus":
                self.key("Return", "submit filename query")
            else:
                self.event("query-auto-submission", reason="Nautilus searches on text changes; Return opens the selection")
            rows, paths, first_ns, both_ns = self.observe_rows(trial)
            row.update(result_paths=paths, paths_distinguishable=all(path is not None for path in paths))
            self.event("visible-result-paths", result_paths=paths)
            if Counter(row["result_paths"]) != Counter(self.targets):
                raise RuntimeError("the filename search returned a missing, extra or out-of-scope row")
            if first_ns is None or both_ns is None:
                raise RuntimeError("both exact paths were never visibly observed")
            if self.app != "jwm-files" or paths[0] != target:
                raise RuntimeError("keyboard pilot requires the instructed first result in JWM Files")
            self.key("alt+Down", "move from the query entry to the first result")
            self.wait(lambda: self.retained_search(self.snapshot(self.panel), paths, target),
                      "Alt+Down did not select the first result of the original query")
            offset = self.viewer_events.stat().st_size
            self.key("Return", "open the selected result through its text/plain handler")
            opened = self.wait(lambda: self.opened_receipt(offset), "text handler did not confirm reading and drawing the selected file")
            viewer = self.wait(lambda: next((w for w, _ in self.windows(TITLE)), None), "opened text viewer is not visible")
            viewed = self.wait(lambda: (lambda t: t if any(opened["opened_content"].strip() == s.strip()
                                                          for n in t["nodes"] if n.get("showing")
                                                          for s in self.strings(n)) else None)(self.snapshot(viewer)),
                               "opened content is not visibly accessible")
            finished_ns = self.capture(trial + "-opened", viewed)
            self.task_clock_active = False
            row.update(opened_path=self.relative(Path(opened["opened_path"])),
                       opened_sha256=opened["opened_sha256"],
                       first_correct_ms=(first_ns - self.started_ns) / 1e6,
                       both_correct_ms=(both_ns - self.started_ns) / 1e6,
                       verified_open_ms=(finished_ns - self.started_ns) / 1e6,
                       actions=self.actions)
            self.event("viewer-observation", receipt=opened)
            expected = self.manifest["target_paths"][target]
            if row["opened_path"] != target or row["opened_sha256"] != expected["sha256"]:
                raise RuntimeError("opened path or actual opened payload hash is wrong")
            if row["verified_open_ms"] > self.config["timeout_ms"]:
                raise TimeoutError("verified content arrived after the deadline")
            # Streaming search completion and full-set validation follow the
            # visible open endpoint, with their own independent timeout.
            if self.app == "jwm-files":
                row["post_validation_stage"] = "verify-retained-search"
                self.verify_retained_search(paths, target)
                row["post_validation_stage"] = "verify-same-query-second-open"
                self.verify_same_query_second_open(paths, opened, trial)
                row["post_validation_stage"] = "completed"
            else:
                self.post_validate_results(trial, paths, row)
            row["outcome"] = "observed"
        except Unsupported as error:
            row.update(outcome="failed" if self.started_ns is not None else "not_run",
                       reason=str(error) if self.started_ns is not None else "setup before search invocation: " + str(error))
        except (TimeoutError, subprocess.TimeoutExpired) as error:
            row.update(outcome="timeout" if self.started_ns is not None else "not_run",
                       reason=str(error) if self.started_ns is not None else "setup before search invocation: " + str(error))
        except Exception as error:
            row.update(outcome="failed" if self.started_ns is not None else "not_run",
                       reason=("" if self.started_ns is not None else "setup before search invocation: ")
                              + f"{type(error).__name__}: {error}")
        finally:
            self.task_clock_active = False
            if row["outcome"] != "observed" and row.get("post_validation_stage"):
                row["reason"] = "post-validation (" + row["post_validation_stage"] + "): " + row.get("reason", "failed")
            if row["outcome"] != "observed":
                try:
                    self.capture(trial + "-failure")
                except Exception as error:
                    self.event("failure-capture-unavailable", reason=str(error))
            try:
                self.flush_captures()
            except Exception as error:
                row.update(outcome="failed" if self.started_ns is not None else "not_run", reason=str(error))
            measured_snapshots = [value for value in self.trace.get("snapshot_observations", [])
                                  if value["during_task_clock"]]
            row["observer_snapshot_count"] = len(measured_snapshots)
            row["observer_snapshot_ms_total"] = sum(value["duration_ms"] for value in measured_snapshots)
            row["observer_snapshot_ms_max"] = max((value["duration_ms"] for value in measured_snapshots), default=0)
            row["observer_snapshot_nodes_total"] = sum(value["node_count"] for value in measured_snapshots)
            if self.index_ready_observed_ns is not None and self.started_ns is not None:
                row["index_ready_observed_upper_bound_ms"] = (self.index_ready_observed_ns - self.started_ns) / 1e6
            if self.started_ns is None:
                row["setup_actions"] = self.actions
            row.setdefault("actions", self.actions if self.started_ns is not None else 0)
            if warmup:
                row["surface"] = "warmup-excluded"
                row["warmup"] = True
            self.trace["receipt_fields"] = row.copy()
            trace_path = self.output / (trial + ".trace.json")
            write_json(trace_path, self.trace)
            row.update(receipt=trace_path.name, receipt_sha256=digest(trace_path))
            with (self.output / ("warmups.jsonl" if warmup else "trials.jsonl")).open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(row, ensure_ascii=False, allow_nan=False) + "\n")
            print(json.dumps({"trial": trial, "outcome": row["outcome"],
                              "reason": row.get("reason"), "verified_open_ms": row.get("verified_open_ms")}, ensure_ascii=False), flush=True)
        return row


def private_jwm(output):
    binary = Path(__file__).resolve().parents[3] / "target/debug/jwm"
    if not binary.is_file():
        raise RuntimeError("the exact checkout's JWM binary was not built")
    env = os.environ.copy()
    env.update(LIBGL_ALWAYS_SOFTWARE="1", JWM_COMPOSITOR_API="glx")
    command = [str(binary), "--backend", "x11rb"]
    subprocess.run([*command, "--gen-config"], env=env, check=True, timeout=30)
    settings = {"status_bar": {"show_bar": "false", "name": json.dumps("/bin/true")},
                "desktop_shell": {"enabled": "false"},
                "behavior": {"compositor": "false", "wallpaper_effect": '"off"'},
                "animation": {"enabled": "false"}}
    configs = sorted((Path(env["XDG_CONFIG_HOME"]) / "jwm").glob("config_*.toml"))
    if not configs:
        raise RuntimeError("native JWM did not generate the isolated configuration")
    for config in configs:
        lines = config.read_text(encoding="utf-8").splitlines()
        section = ""
        for i, line in enumerate(lines):
            heading = re.match(r"^\[([^]]+)\]", line.strip())
            if heading:
                section = heading[1]
            field = re.match(r"^\s*([a-z_]+)\s*=", line)
            if field and field[1] in settings.get(section, {}):
                lines[i] = f"{field[1]} = {settings[section][field[1]]}"
        generated = "\n".join(lines) + "\n"
        objects = tomllib.loads(generated)
        if (objects.get("status_bar", {}).get("show_bar") is not False
                or objects.get("behavior", {}).get("compositor") is not False):
            raise RuntimeError("the isolated JWM configuration did not disable bar and compositor")
        config.write_text(generated, encoding="utf-8")
    subprocess.run([*command, "--check-config"], env=env, check=True, timeout=20)
    with (output / "jwm-x11rb.log").open("w", encoding="utf-8") as log:
        return subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT)


def main():
    config = parse_config()
    private_session(config)
    output = Path(config["output_dir"])
    output.mkdir(parents=True, exist_ok=True)
    if (output / "trials.jsonl").exists():
        raise SystemExit("refusing to overwrite or append to an old trial run")
    native = wm = None
    try:
        wm = private_jwm(output)
        deadline = time.monotonic() + 10
        while True:
            if wm.poll() is not None:
                raise RuntimeError("the private JWM x11rb process exited before taking ownership")
            check = subprocess.run(["xprop", "-root", "_NET_SUPPORTING_WM_CHECK"],
                                   capture_output=True, text=True, timeout=3, check=False)
            owner = re.search(r"window id # (0x[0-9a-f]+)", check.stdout)
            if owner and int(owner[1], 16):
                name = subprocess.run(["xprop", "-id", owner[1], "_NET_WM_NAME"],
                                      capture_output=True, text=True, timeout=3, check=False)
                if '"jwm"' in name.stdout.casefold():
                    binary = Path(__file__).resolve().parents[3] / "target/debug/jwm"
                    write_json(output / "window-manager.json",
                               {"name": "JWM", "backend": "x11rb", "binary_sha256": digest(binary),
                                "pid": wm.pid, "support_window": owner[1], "private_display": os.environ["DISPLAY"]})
                    break
            if time.monotonic() >= deadline:
                raise RuntimeError("JWM x11rb did not register its EWMH support window")
            time.sleep(POLL_SECONDS)
        native = Native(config)
        counts = Counter()
        failures = 0
        consecutive_failures = 0
        for number in range(1, config["max_attempts"] + 1):
            target = sorted(native.targets)[(number - 1) % 2]
            if config["surface"] == "reused" and native.process is None:
                warmup = native.trial(number, target, warmup=True)
                if warmup["outcome"] != "observed":
                    raise RuntimeError("setup: separate reused-surface warmup failed; see " + warmup["receipt"])
            row = native.trial(number, target)
            if row["outcome"] == "observed":
                counts[target] += 1
                consecutive_failures = 0
            else:
                failures += 1
                consecutive_failures += 1
            enough = sum(counts.values()) >= config["samples"]
            if config["samples"] >= 30:
                enough = enough and all(counts[target] >= 15 for target in native.targets)
            if enough or row["outcome"] == "unsupported" or consecutive_failures >= 3:
                if consecutive_failures >= 3:
                    write_json(output / "stopped.json", {
                        "reason": "three consecutive native failures; the state is incomplete",
                        "completed_valid_observations": sum(counts.values()),
                        "requested_valid_observations": config["samples"]})
                break
            if row["outcome"] != "observed":
                native.stop_app()
        return int(failures > 0 or not enough)
    except Exception as error:
        reason = f"{type(error).__name__}: {error}"
        trace = output / "native-preflight.json"
        write_json(trace, {"schema": "jwm-search-native-preflight-1", "reason": reason,
                           "monotonic_ns": time.monotonic_ns(), "application": config["app"]})
        manifest_path = Path(config["manifest"])
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        row = {**config["metadata"], "trial": f"{config['app']}-{config['surface']}-preflight",
               "evidence": "observed", "outcome": "not_run",
               "reason": reason, "receipt": trace.name, "receipt_sha256": digest(trace),
               "corpus_file_count": manifest["file_count"], "manifest_sha256": digest(manifest_path),
               "timing_method": TIMING_METHOD, "timeout_ms": config["timeout_ms"],
               "post_validation_timeout_ms": config["post_validation_timeout_ms"]}
        with (output / "trials.jsonl").open("a", encoding="utf-8") as stream:
            stream.write(json.dumps(row, ensure_ascii=False) + "\n")
        print(reason, file=sys.stderr)
        return 1
    finally:
        try:
            if native is not None:
                native.stop_app()
        finally:
            if wm is not None and wm.poll() is None:
                wm.terminate()
                try:
                    wm.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    wm.kill()
                    wm.wait(timeout=5)


if __name__ == "__main__":
    returncode = main()
    # main() returns only after its finally cleanup completed. An unhandled
    # exception also exits Python with status 1, but must not produce this
    # marker. This write is outside every trial's measurement interval.
    completed_config = parse_config()
    write_json(Path(completed_config["output_dir"]) / "native-completion.json", {
        "schema": "jwm-search-native-completion-1",
        "run_id": completed_config["metadata"]["run_id"],
        "app": completed_config["app"], "surface": completed_config["surface"],
        "returncode": returncode, "outside_task_clock": True,
    })
    sys.exit(returncode)
