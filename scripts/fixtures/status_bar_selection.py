"""Guard a native fixture that must use the clean generated bar selection."""
import tomllib


def generated_status_bar(text, expected_name):
    """Return the complete generated table, rejecting forced/invalid defaults."""
    status = tomllib.loads(text).get("status_bar")
    assert isinstance(status, dict), "generated status_bar table missing"
    assert status.get("name") == expected_name, (status, expected_name)
    assert status.get("show_bar") is True, status
    assert status.get("layout") == "single" and status.get("position") == "top", status
    return status
