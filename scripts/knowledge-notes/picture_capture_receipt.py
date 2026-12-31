"""Read-only evidence for the private Picture citation and oriented pixels."""
from io import BytesIO
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import struct
import subprocess


def source_version(path):
    info = Path(path).stat()
    words = (info.st_dev, info.st_ino, info.st_size,
             *divmod(info.st_mtime_ns, 10**9), *divmod(info.st_ctime_ns, 10**9))
    return struct.pack("<7Q", *(word % (1 << 64) for word in words)).hex()


def inspect_picture_launch(pid, parent_pid, binary, fixture, proc=Path("/proc")):
    if min(pid, parent_pid) <= 0 or pid == parent_pid:
        raise ValueError("capture requires a fresh owned Picture process")
    process = proc / str(pid)
    try:
        if (process / "exe").resolve(strict=True) != binary:
            raise ValueError("wrong Picture executable")
        parent = re.search(r"^PPid:\s*(\d+)$", (process / "status").read_text(), re.MULTILINE)
        if not parent or int(parent[1]) != parent_pid:
            raise ValueError("Picture was not started by the selected Notes process")
        argv = (process / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        expected = fixture["source_version"]
        if (len(argv) != 6 or argv[1] != b"--knowledge-capture" or argv[4] != b"--"
                or argv[5] != os.fsencode(fixture["path"])
                or not re.fullmatch(rb"[0-9]{1,10}", argv[2]) or int(argv[2]) < 3
                or not re.fullmatch(r"[0-9a-f]{112}", expected) or argv[3] != expected.encode()):
            raise ValueError("invalid private Picture launch")
        reply = (process / "fd" / os.fsdecode(argv[2])).stat()
        if not stat.S_ISSOCK(reply.st_mode) or source_version(fixture["path"]) != expected:
            raise ValueError("private reply or source version mismatch")
    except FileNotFoundError as error:
        raise ValueError("private Picture process or descriptor vanished") from error
    return {"pid": pid, "parent_pid": parent_pid, "source_version": expected}


def picture_rows(database):
    with sqlite3.connect(Path(database).as_uri() + "?mode=ro", uri=True) as db:
        return {row[0]: (row[1], row[2], row[3], json.loads(row[4])) for row in db.execute(
            "SELECT e.id,v.document_id,v.captured_path,v.fingerprint,e.anchor_json "
            "FROM excerpts e JOIN versions v ON v.id=e.version_id WHERE e.anchor_kind='image-region'")}


def verify_picture_row(rows, previous, uri, fixture):
    identity = uri.rsplit("/", 1)[1]
    if set(rows) != set(previous) | {identity} or identity in previous or any(
        rows[key] != value for key, value in previous.items()
    ):
        raise ValueError("expected precisely one fresh Picture record")
    document, path, fingerprint, anchor = rows[identity]
    if (document != fixture["document"] or path != os.fsencode(fixture["path"])
            or len(fingerprint) != 88 or fingerprint[:56].hex() != fixture["source_version"]
            or anchor != {"version":1,"frame":fixture["frame"],"selection":{"region":fixture["region"]}}):
        raise ValueError("stored Picture source, frame or selected region differs")
    return anchor


def quadrant_witness(image, *, sample=None):
    """Recognize the four EXIF-oriented color quadrants, not merely one color.

    A bright central selection or tinted rectangle may hide some pixels; use
    the medians of pure pixels per color. The minimum span prevents icons or
    a generic colored status from passing as the source image.
    """
    image = image.convert("RGB")
    points = {key: [] for key in ("blue", "red", "yellow", "green")}
    for y in range(0, image.height, 2):
        for x in range(0, image.width, 2):
            r, g, b = image.getpixel((x, y))
            key = ("blue" if b > 190 and r < 65 and g < 65 else
                   "red" if r > 190 and g < 65 and b < 65 else
                   "yellow" if r > 190 and g > 190 and b < 65 else
                   "green" if g > 190 and r < 65 and b < 65 else None)
            if key:
                points[key].append((x, y))
    if sample is not None:
        sample["quadrant_samples"] = {key: len(coords) for key, coords in points.items()}
        sample["pixel_stage"] = "quadrant_counts"
    centers = {}
    for key, coords in points.items():
        if len(coords) < 12:
            return None
        xx, yy = zip(*coords)
        centers[key] = (sorted(xx)[len(xx)//2], sorted(yy)[len(yy)//2])
    blue, red, yellow, green = (centers[key] for key in points)
    dx = min(red[0], green[0]) - max(blue[0], yellow[0])
    dy = min(yellow[1], green[1]) - max(blue[1], red[1])
    if sample is not None:
        sample["pixel_stage"] = "quadrant_geometry"
        sample["quadrant_centers"] = centers
        sample["quadrant_span"] = [dx, dy]
    if (dx < 4 or dy < 4 or
            max(abs(blue[0]-yellow[0]), abs(red[0]-green[0])) > max(4, dx/3)
            or max(abs(blue[1]-red[1]), abs(yellow[1]-green[1])) > max(4, dy/3)):
        return None
    if sample is not None:
        sample["pixel_stage"] = "matched"
    return {"centers": centers, "samples": {key: len(coords) for key, coords in points.items()}}


def contained_raster_bounds(bounds, frame):
    """Full centered contain-fit raster inside the accessible widget.

    GtkPicture's allocation includes letterboxing; the reader's Layout::new
    uses this same centered contain fit. Do not clamp a clipped raster to the
    screenshot. Require the entire predicted raster, then inspect its pixels.
    """
    from fractions import Fraction
    from math import floor, ceil
    left, top, right, bottom = bounds
    fw, fh = frame
    if not all(type(v) is int for v in (*bounds, *frame)) or not (
            right > left and bottom > top and fw > 0 and fh > 0):
        return None
    width, height = right - left, bottom - top
    scale = min(Fraction(width, fw), Fraction(height, fh))
    rw, rh = fw * scale, fh * scale
    x, y = left + (width - rw) / 2, top + (height - rh) / 2
    return floor(x), floor(y), ceil(x + rw), ceil(y + rh)


def sample_picture(window, bounds=None, *, frame=None, sample=None):
    if not re.fullmatch(r"[0-9]+|0x[0-9a-fA-F]+", window):
        raise ValueError("expected exact private X11 window")
    from PIL import Image
    result = subprocess.run(["import", "-window", window, "png:-"], capture_output=True,
                            timeout=2, check=True)
    with Image.open(BytesIO(result.stdout)) as image:
        if sample is not None:
            sample["capture_size"] = [image.width, image.height]
            sample["pixel_stage"] = "crop_bounds"
        if bounds is not None:
            if frame is not None:
                bounds = contained_raster_bounds(bounds, frame)
                if sample is not None:
                    sample["raster_bounds"] = list(bounds) if bounds else None
                    sample["pixel_stage"] = "raster_bounds"
                if bounds is None:
                    return None
            left, top, right, bottom = bounds
            if not (0 <= left < right <= image.width and 0 <= top < bottom <= image.height):
                return None
            image = image.crop(bounds)
        else:
            image = image.crop((image.width // 5, image.height // 4,
                                image.width * 4 // 5, image.height * 3 // 4))
        return quadrant_witness(image, sample=sample)


def video_caret_left_count(saved, uri):
    """Move from EOF into the exact earlier canonical URI, not by visual rows."""
    link = ("[来源](" + uri + ")").encode()
    if saved.count(link) != 1:
        raise ValueError("ambiguous saved Video link")
    # Place the caret one character before the closing parenthesis.
    at = saved.index(link) + len(link) - 2
    tail = saved[at:].decode("utf-8")
    # By construction the test appends only LF and canonical link characters;
    # reject any other input rather than counting Unicode graphemes incorrectly.
    if not all(c.isascii() or c in "来源" for c in tail):
        raise ValueError("unexpected suffix in fixture")
    return len(tail)


# Failure-only observations. Do not inspect editor text, paths, window titles
# or arbitrary accessibility labels: all recorded labels are fixed fixture
# controls. These observations do not participate in the success predicate.
PICKER_LABELS = {
    "备忘录对话框": "generic_modal",
    "命令面板": "command_palette",
    "搜索命令": "command_field",
    "插入 Picture 区域引用": "picture_command",
    "选择已收录的 Picture 文件": "picture_picker",
    "选择已收录的 Video 文件": "video_picker",
    "备忘录正文": "notes_editor",
}


def picker_snapshot(root, expected_pid, walk, atspi, *, deadline=None):
    from itertools import islice
    import time

    report = {"root_matches": False, "visited": 0, "nodes": [], "truncated": False}
    if root is None:
        return report
    if deadline is None:
        deadline = time.monotonic() + 3
    try:
        report["root_matches"] = root.get_process_id() == expected_pid
        if not report["root_matches"]:
            return report
        role_names = {
            atspi.Role.DIALOG: "dialog", atspi.Role.FRAME: "frame",
            atspi.Role.WINDOW: "window", atspi.Role.PUSH_BUTTON: "button",
            atspi.Role.LIST_ITEM: "list_item", atspi.Role.TEXT: "text",
            atspi.Role.LABEL: "label",
        }
        for node in islice(walk(root), 128):
            if time.monotonic() >= deadline:
                report["truncated"] = True
                break
            report["visited"] += 1
            role = role_names.get(node.get_role(), "other")
            name = PICKER_LABELS.get(node.get_name(), "other")
            state = node.get_state_set()
            focused = state.contains(atspi.StateType.FOCUSED)
            if name != "other" or focused or role in ("dialog", "frame", "window"):
                report["nodes"].append({
                    "role": role, "label": name, "focused": focused,
                    "showing": state.contains(atspi.StateType.SHOWING),
                    "sensitive": state.contains(atspi.StateType.SENSITIVE),
                })
                if len(report["nodes"]) >= 24:
                    report["truncated"] = True
                    break
        if report["visited"] == 128:
            report["truncated"] = True
    except Exception as error:
        report["error_type"] = type(error).__name__
    return report


def capture_owned_picker_failure(window, expected_pid, owner, output, *, sample=None):
    """Save a fixture window only, never root or a changed process's window."""
    import hashlib
    if not re.fullmatch(r"[0-9]+|0x[0-9a-fA-F]+", window):
        return {"outcome": "invalid_window"}
    try:
        if owner(window) != expected_pid:
            return {"outcome": "owner_before"}
        if sample is None:
            def sample():
                return subprocess.run(["import", "-window", window, "png:-"],
                                      capture_output=True, timeout=2, check=True).stdout
        png = sample()
        if owner(window) != expected_pid:
            return {"outcome": "owner_after"}
        if not isinstance(png, bytes) or len(png) > 2 * 1024 * 1024:
            return {"outcome": "size"}
        from PIL import Image
        with Image.open(BytesIO(png)) as image:
            width, height = image.size
            if image.format != "PNG" or not (0 < width <= 1280 and 0 < height <= 900):
                return {"outcome": "dimensions"}
            image.verify()
        with Path(output).open("xb") as stream:
            stream.write(png)
        return {"outcome": "saved", "width": width, "height": height,
                "bytes": len(png), "sha256": hashlib.sha256(png).hexdigest()}
    except Exception as error:
        return {"outcome": "unavailable", "error_type": type(error).__name__}


def picture_window_snapshot(prior, current, expected_pid, owner, *, runner=subprocess.run, limit=4):
    """Read-only bounded X11 topology for exact client classification and failure evidence."""
    import time
    from restart_handoff_receipt import client_geometry

    deadline = time.monotonic() + 4
    new = current - prior
    report = {"prior_count": len(prior), "current_count": len(current),
              "missing_prior": len(prior - current), "new_count": len(new), "windows": []}
    for window in sorted(new)[:min(8, limit)]:
        if not re.fullmatch(r"[0-9]+", window) or time.monotonic() >= deadline:
            continue
        row = {"window": int(window)}
        report["windows"].append(row)
        try:
            row["owner_matches"] = owner(window) == expected_pid
            if not row["owner_matches"]:
                continue
            raw = runner(["xwininfo", "-id", window, "-tree", "-stats"], check=True,
                         capture_output=True, text=True, timeout=1).stdout
            row["geometry"] = client_geometry(raw)
            for key, label in (("root", "Root window id"), ("parent", "Parent window id")):
                matches = re.findall(rf"^\s*{label}:\s+(0x[0-9a-fA-F]+)\b", raw, re.MULTILINE)
                if len(matches) == 1:
                    row[key] = int(matches[0], 16)
            redirects = re.findall(r"^\s*Override Redirect State:\s+(yes|no)\s*$", raw, re.MULTILINE)
            if len(redirects) == 1:
                row["override_redirect"] = redirects[0] == "yes"
            if time.monotonic() >= deadline:
                continue
            raw = runner(["xprop", "-id", window, "WM_TRANSIENT_FOR", "_NET_WM_WINDOW_TYPE"],
                         check=True, capture_output=True, text=True, timeout=1).stdout
            transient = re.findall(r"^WM_TRANSIENT_FOR\(WINDOW\): window id # (0x[0-9a-fA-F]+)\s*$",
                                   raw, re.MULTILINE)
            if len(transient) == 1:
                row["transient_for"] = int(transient[0], 16)
            allowed = {"NORMAL", "DIALOG", "UTILITY", "TOOLTIP", "POPUP_MENU", "DROPDOWN_MENU", "MENU", "NOTIFICATION"}
            types = re.findall(r"_NET_WM_WINDOW_TYPE_([A-Z_]+)", raw)
            row["types"] = sorted({v if v in allowed else "other" for v in types})
            row["owner_matches_after"] = owner(window) == expected_pid
        except Exception as error:
            row["error_type"] = type(error).__name__
    return report




def replacement_refusal_failure_receipt(commit, prior, prior_topology, samples,
                                         expected_pid, current_windows, owner, *,
                                         mixed_picture=False, snapshot=picture_window_snapshot):
    """Read-only timeout evidence; never admit a different window.

    Non-mixed failures need all surviving owned root clients, not only new
    IDs, so the pre-input witness can be compared to the bounded final one.
    Preserve the existing mixed-reader evidence shape and its decision gate.
    """
    failure = {"schema": 1, "commit": commit,
               "kind": "same-name-replacement-refusal",
               "samples": list(samples)[-8:], "prior_topology": prior_topology}
    try:
        current = current_windows()
        if mixed_picture:
            failure["x11"] = snapshot(prior, current, expected_pid, owner)
        else:
            failure["x11"] = snapshot(set(), current, expected_pid, owner, limit=8)
    except Exception as error:
        failure["x11_error_type"] = type(error).__name__
    return failure


def exact_new_window(prior, current, *, sample=None):
    """Original exact-one-new-XID gate, with bounded numeric evidence."""
    new, lost = current - prior, prior - current
    if sample is not None:
        sample.update(prior_windows=len(prior), current_windows=len(current),
                      missing_prior=len(lost), new_windows=len(new),
                      new_ids=sorted(v for v in new if v.isdecimal())[:4],
                      missing_ids=sorted(v for v in lost if v.isdecimal())[:4])
    return next(iter(new)) if prior <= current and len(new) == 1 else None


def exact_picture_reader_window(prior, current, expected_pid, owner, *, snapshot=picture_window_snapshot):
    """A GTK override-redirect MENU is not a second normal reader.

    Private X11 has no reparenting window manager. Admit only the witnessed
    normal-root-client + MENU combination, not arbitrary extra XIDs. The
    caller must separately establish one fresh, owned accessible frame and
    the exact source, region, image and pixels, and repeat ownership checks.
    """
    if not prior <= current:
        return None
    new = current - prior
    if len(new) not in (1, 2):
        return None
    report = snapshot(prior, current, expected_pid, owner)
    rows = report.get("windows", [])
    if (report.get("missing_prior") != 0 or report.get("new_count") != len(new)
            or len(rows) != len(new) or {str(row.get("window")) for row in rows} != new):
        return None
    normal = []
    menus = []
    for row in rows:
        geometry = row.get("geometry") or {}
        if (row.get("error_type") or row.get("owner_matches") is not True
                or row.get("owner_matches_after") is not True
                or not row.get("root") or row.get("parent") != row["root"]
                or geometry.get("map_state") != "IsViewable"
                or geometry.get("width", 0) <= 0 or geometry.get("height", 0) <= 0):
            return None
        if row.get("types") == ["NORMAL"] and row.get("override_redirect") is False:
            normal.append(row)
        elif row.get("types") == ["MENU"] and row.get("override_redirect") is True:
            menus.append(row)
        else:
            return None
    if len(normal) != 1 or len(menus) != len(new) - 1:
        return None
    if menus and normal[0]["root"] != menus[0]["root"]:
        return None
    return str(normal[0]["window"])



def exact_mixed_video_window(prior, current, prior_report, new_report, picture_window, *, allow_new_menu=False):
    """Require one fresh NORMAL reader; only a witnessed prior MENU may disappear.

    A real mixed fixture saw one old XID disappear and one new Files NORMAL
    appear, with the original Picture reader still visible. The lost XID's
    type was not recorded. Do not assume it was a menu: only a complete,
    pre-input topology observation can prove the narrow exception. The
    replacement-refusal stage additionally permits one proven new MENU;
    the actual new NORMAL and visible refusal must still be verified.
    """
    lost, added = prior - current, current - prior
    if picture_window not in prior or picture_window not in current:
        return None
    if len(added) not in ((1, 2) if allow_new_menu else (1,)) or len(lost) > 1:
        return None

    def rows_for(report, ids):
        rows = report.get("windows", [])
        if (report.get("new_count") != len(ids) or len(rows) != len(ids)
                or {str(row.get("window")) for row in rows} != ids):
            return None
        return {str(row["window"]): row for row in rows}

    def root_client(row, kind, redirect):
        geometry = row.get("geometry") or {}
        return (not row.get("error_type") and row.get("owner_matches") is True
                and row.get("owner_matches_after") is True and row.get("root")
                and row.get("parent") == row["root"]
                and row.get("types") == [kind] and row.get("override_redirect") is redirect
                and geometry.get("map_state") == "IsViewable"
                and geometry.get("width", 0) > 0 and geometry.get("height", 0) > 0)

    fresh = rows_for(new_report, added)
    if fresh is None:
        return None
    normals = [key for key, row in fresh.items() if root_client(row, "NORMAL", False)]
    menus = [row for row in fresh.values() if root_client(row, "MENU", True)]
    if len(normals) != 1 or len(menus) != len(added) - 1:
        return None
    new_id = normals[0]
    reader = fresh[new_id]
    if any(menu["root"] != reader["root"] for menu in menus):
        return None
    if lost:
        before = rows_for(prior_report, prior)
        if before is None:
            return None
        old = before[next(iter(lost))]
        picture = before[picture_window]
        if (not root_client(old, "MENU", True) or not root_client(picture, "NORMAL", False)
                or old["root"] != reader["root"] or picture["root"] != reader["root"]):
            return None
    return new_id


def exact_original_picture(nodes, expected_pid, atspi):
    """Select the unique showing IMAGE with the exact original-image alt text.

    GTK exposes Picture.alternative-text as an accessible description on
    some versions, not its name. The role, ownership and exact text all
    matter; unrelated image icons or labels cannot satisfy the pixel gate.
    """
    matching = [node for node in nodes
                if node.get_role() == atspi.Role.IMAGE
                and node.get_state_set().contains(atspi.StateType.SHOWING)
                and (node.get_name() == "原图" or node.get_description() == "原图")]
    if len(matching) != 1 or matching[0].get_process_id() != expected_pid:
        return None, len(matching)
    return matching[0], 1


def picture_accessible_snapshot(app, prior, expected_pid, walk, atspi, picture_path):
    """Bounded post-timeout receipt of only the fixed expected reader labels."""
    import time

    report = {"roots": []}
    deadline = time.monotonic() + 3
    try:
        count = app.get_child_count()
        report["app_children"] = count
        report["truncated"] = count > 16
        fresh = []
        for index in range(min(16, count)):
            if time.monotonic() >= deadline:
                report["truncated"] = True
                break
            node = app.get_child_at_index(index)
            if node and node not in prior:
                fresh.append(node)
        report["observed_new_accessibles"] = len(fresh)
        for node in fresh[:4]:
            if time.monotonic() >= deadline:
                report["truncated"] = True
                break
            row = {"owner_matches": node.get_process_id() == expected_pid,
                   "labels": {"located": False, "source": False, "region": False},
                   "image_count": 0, "image_role_count": 0, "image_description_matches": 0, "visited": 0}
            report["roots"].append(row)
            if not row["owner_matches"]:
                continue
            roles = {atspi.Role.FRAME: "frame", atspi.Role.DIALOG: "dialog", atspi.Role.WINDOW: "window"}
            row["role"] = roles.get(node.get_role(), "other")
            for item in walk(node):
                if row["visited"] >= 512 or time.monotonic() >= deadline:
                    report["truncated"] = True
                    break
                row["visited"] += 1
                if not item.get_state_set().contains(atspi.StateType.SHOWING):
                    continue
                label = item.get_name()
                row["labels"]["located"] |= label == "已定位图片摘录原文。"
                row["labels"]["source"] |= label == str(picture_path)
                row["labels"]["region"] |= label == "图片区域（9, 17）至（26, 49），原图 32 × 64 像素"
                row["image_count"] += label == "原图"
                if item.get_role() == atspi.Role.IMAGE:
                    row["image_role_count"] += 1
                    row["image_description_matches"] += item.get_description() == "原图"
        if len(fresh) > 4:
            report["truncated"] = True
    except Exception as error:
        report["error_type"] = type(error).__name__
    return report
