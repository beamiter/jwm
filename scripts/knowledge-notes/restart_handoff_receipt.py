"""Bounded, passive evidence for the original Files → Notes restart gate."""
from dataclasses import dataclass
import re
import subprocess


@dataclass(frozen=True)
class Node:
    path: tuple
    role: str
    name: str
    showing: bool
    sensitive: bool
    selected: bool
    focused: bool
    actionable: bool = False
    exact_saved_body: bool = False


def summarize(nodes, basename, parent, full_path):
    """Compare only fixture identities/known labels; never emit arbitrary text."""
    rows = {}
    matches = []
    reader_title = False
    statuses = set()
    allowed_status = {
        "正在核对来源…": "checking-source",
        "选择资料以阅读原文": "no-reader",
        "来源已被替换。": "replaced-source",
        "媒体版本已变化。请重新读取后保存新摘录。": "changed-media",
    }
    for node in nodes:
        if node.role == "row":
            rows[node.path] = [node, 0, 0]
        if node.name == "在 Notes 中编辑":
            matches.append({
                "button": node.role == "button", "showing": node.showing,
                "sensitive": node.sensitive, "actionable": node.actionable,
            })
        if node.name == full_path and node.showing and node.role == "label":
            reader_title = True
        if node.showing and node.name in allowed_status:
            statuses.add(allowed_status[node.name])
        if (node.showing and node.role == "label" and isinstance(node.name, str)
                and node.name.startswith("知识库操作失败")):
            statuses.add("knowledge-operation-failed")
    for node in nodes:
        if node.role != "label" or node.name not in (basename, parent):
            continue
        owner = next((rows[node.path[:i]] for i in range(len(node.path) - 1, -1, -1)
                      if node.path[:i] in rows), None)
        if owner is not None and node.showing:
            owner[1 if node.name == basename else 2] += 1
    exact = [row for row, titles, parents in rows.values() if titles == parents == 1]
    return {
        "exact_row_count": len(exact),
        "exact_rows": [
            {"showing": row.showing, "sensitive": row.sensitive,
             "selected": row.selected, "focused": row.focused}
            for row in exact[:8]
        ],
        "reader_fixture_path_label": reader_title, "known_reader_statuses": sorted(statuses),
        "exact_saved_body_count": sum(node.showing and node.exact_saved_body for node in nodes),
        "edit_label_count": len(matches), "edit_labels": matches[:8],
        "observed_nodes": len(nodes),
    }


def snapshot(root, expected_pid, basename, parent, full_path, atspi, observations, action_index, transient, expected_body=None):
    if root is None:
        return {"result": "missing-root"}
    try:
        if root.get_process_id() != expected_pid:
            return {"result": "wrong-process"}
        roles = {atspi.Role.LIST_ITEM: "row", atspi.Role.LABEL: "label", atspi.Role.PUSH_BUTTON: "button"}
        def observe(node):
            state = node.get_state_set()
            role = roles.get(node.get_role(), "other")
            name = node.get_name()
            exact_body = False
            if expected_body is not None and state.contains(atspi.StateType.SHOWING):
                iface = node.get_text_iface()
                if iface is not None and atspi.Text.get_character_count(iface) == len(expected_body):
                    exact_body = atspi.Text.get_text(iface, 0, len(expected_body)) == expected_body
            return (
                role, name,
                state.contains(atspi.StateType.SHOWING),
                state.contains(atspi.StateType.SENSITIVE),
                state.contains(atspi.StateType.SELECTED),
                state.contains(atspi.StateType.FOCUSED),
                name == "在 Notes 中编辑" and action_index(node) is not None,
                exact_body,
            )
        nodes = [Node(path, *data) for path, _, data in observations(root, observe, transient)]
        return {"result": "observed", **summarize(nodes, basename, parent, full_path)}
    except Exception as error:
        return {"result": "unavailable", "error_type": type(error).__name__}


def pointer_sample(raw):
    """Keep only the four integer fields from the existing pointer witness."""
    values = {}
    for key in ("X", "Y", "SCREEN", "WINDOW"):
        matches = re.findall(rf"^{key}=(-?\d+)$", raw, re.MULTILINE)
        if len(matches) == 1:
            value = int(matches[0])
            if key in ("X", "Y") or value >= 0:
                values[key.lower()] = value
    return values


def client_geometry(raw):
    """X11 client geometry, not a window title or arbitrary xwininfo output."""
    result = {}
    for label, key in (("Absolute upper-left X", "x"), ("Absolute upper-left Y", "y"),
                       ("Width", "width"), ("Height", "height")):
        matches = re.findall(rf"^\s*{label}:\s+(-?\d+)\s*$", raw, re.MULTILINE)
        if len(matches) == 1:
            result[key] = int(matches[0])
    states = re.findall(r"^\s*Map State:\s+(IsViewable|IsUnviewable|IsUnMapped)\s*$",
                        raw, re.MULTILINE)
    if len(states) == 1:
        result["map_state"] = states[0]
    return result


def geometry_receipt(window, center, pointer, *, runner=subprocess.run):
    """Post-input diagnostic only; never grants click authorization."""
    result = {"pointer": pointer}
    try:
        raw = runner(["xwininfo", "-id", window], check=True,
                     capture_output=True, text=True, timeout=3).stdout
    except (OSError, subprocess.SubprocessError) as error:
        result["error_type"] = type(error).__name__
        return result
    client = client_geometry(raw)
    result["client_after_input"] = client
    if all(key in client for key in ("x", "y", "width", "height")):
        x, y = client["x"] + center[0], client["y"] + center[1]
        result["translated_root_center_after_input"] = [x, y]
        result["center_inside_client"] = (0 <= center[0] < client["width"]
                                          and 0 <= center[1] < client["height"])
        if "x" in pointer and "y" in pointer:
            result["pointer_matches_translated_center"] = (pointer["x"], pointer["y"]) == (x, y)
    return result


def root_pointer_witness(window, center, receipt):
    """Independent server hit test for the harness's private, unmanaged X11."""
    import ctypes as c
    import os

    if os.environ.get("JWM_EDITOR_PRIVATE_X11") != "1":
        return False
    try:
        x = c.CDLL("libX11.so.6")
        ptr, wid, integer = c.c_void_p, c.c_ulong, c.c_int
        x.XOpenDisplay.argtypes, x.XOpenDisplay.restype = [c.c_char_p], ptr
        x.XDefaultRootWindow.argtypes, x.XDefaultRootWindow.restype = [ptr], wid
        x.XCloseDisplay.argtypes, x.XCloseDisplay.restype = [ptr], integer
        x.XQueryPointer.argtypes = [
            ptr, wid, c.POINTER(wid), c.POINTER(wid),
            c.POINTER(integer), c.POINTER(integer), c.POINTER(integer),
            c.POINTER(integer), c.POINTER(c.c_uint),
        ]
        x.XQueryPointer.restype = integer
        display = x.XOpenDisplay(None)
        if not display:
            return False
        try:
            root = x.XDefaultRootWindow(display)

            def query(target):
                r, child = wid(), wid()
                rx, ry, cx, cy = integer(), integer(), integer(), integer()
                mask = c.c_uint()
                same_screen = x.XQueryPointer(
                    display, target, c.byref(r), c.byref(child), c.byref(rx),
                    c.byref(ry), c.byref(cx), c.byref(cy), c.byref(mask))
                if not same_screen or r.value != root:
                    return None
                return {"child": child.value, "root_point": [rx.value, ry.value],
                        "client_point": [cx.value, cy.value]}

            return verify_root_hit(query, root, int(window), center, receipt)
        finally:
            x.XCloseDisplay(display)
    except (OSError, ValueError) as error:
        receipt["root_witness_error"] = type(error).__name__
        return False


def verify_root_hit(query, root, window, center, receipt):
    hit = query(root)
    receipt["root_hit"] = hit
    if hit is None or hit["child"] != window:
        return False
    client = query(window)
    receipt["client_hit"] = client
    # Recheck root ownership after the client-relative query.
    after = query(root)
    receipt["root_hit_after"] = after
    return (client is not None and client["client_point"] == list(center)
            and client["root_point"] == hit["root_point"] and after == hit)
