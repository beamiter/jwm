"""Private software-composited X11 desktop for pixel and input checks."""

import importlib.util
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("private_desktop", ROOT / "eva/tests/desktop-ipc.py")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)

# Production fails closed on unknown power. Give just the test compositor
# a powered display, without changing production policy or the X server.
POWER_ON = b"""
#include <X11/Xlib.h>
#include <X11/extensions/dpms.h>
Bool DPMSQueryExtension(Display *d, int *event, int *error) {
    *event = *error = 0;
    return True;
}
Bool DPMSCapable(Display *d) { return True; }
Status DPMSInfo(Display *d, CARD16 *level, BOOL *enabled) {
    *level = DPMSModeOn;
    *enabled = True;
    return 1;
}
"""


def private_desktop(work, children):
    env = FIXTURE.isolated_environment()
    for name in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_CACHE_HOME",
                 "XDG_STATE_HOME", "XDG_DATA_HOME"):
        (work / name).mkdir(mode=0o700)
        env[name] = str(work / name)
    env.update(LIBGL_ALWAYS_SOFTWARE="1", JWM_COMPOSITOR_API="glx", JWM_DESKTOP_CLOCK="0",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"))
    env["DISPLAY"] = children.display("Xvfb", env, work)
    ipc = work / "XDG_RUNTIME_DIR/jwm-ipc.sock"
    power = work / "power-on.so"
    subprocess.run(["cc", "-shared", "-fPIC", "-o", power, "-x", "c", "-"],
                   input=POWER_ON, env=env, check=True, timeout=30)
    return env, ipc, power
