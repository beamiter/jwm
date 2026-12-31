"""Configure the inherited shell theme without changing the generated bar selection."""
try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10
    import tomli as tomllib


def select_shell_theme(text, mode):
    """The shell inherits appearance.ui_theme, which takes priority over xbar.theme."""
    from private_x11_glx import FIXTURE

    theme = {"light": "glass", "dark": "glass-dark"}[mode]
    return FIXTURE.edit_setting(text, "appearance", "ui_theme", f'"{theme}"'), theme


def check_shell_theme(msg, wait_for, theme):
    """Verify both the live global setting and the snapshot used by the shell."""
    current = msg("get_ui_theme")
    assert current["source"] == "global_default" and current["theme"] == theme, current
    expected = {"glass": "Light", "glass-dark": "Dark"}[theme]

    def updated():
        outputs = msg("get_desktop_shell")["outputs"]
        return outputs and all(output["snapshot"]["theme"] == expected for output in outputs)

    wait_for(updated, f"all shell outputs inherit {theme}")
    return current["theme"]


def generated_status_bar(text, expected_name):
    """Return the complete generated table, rejecting forced/invalid defaults."""
    status = tomllib.loads(text).get("status_bar")
    assert isinstance(status, dict), "generated status_bar table missing"
    assert status.get("name") == expected_name, (status, expected_name)
    assert status.get("show_bar") is True, status
    assert status.get("layout") == "single" and status.get("position") == "top", status
    return status
