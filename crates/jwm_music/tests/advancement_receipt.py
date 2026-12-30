"""Small passive receipt for the existing explicit-open slider predicate."""

from collections import deque
import math
import time


class AdvancementReceipt:
    def __init__(self):
        self.started_ns = time.monotonic_ns()
        self.first = []
        self.tail = deque(maxlen=12)
        self.observations = 0

    def observe(self, maximum, current):
        # A missing current means the old short-circuit did not read it.
        sample = {
            "elapsed_ms": round((time.monotonic_ns() - self.started_ns) / 1e6, 3),
            "maximum": maximum if math.isfinite(maximum) else None,
            "current": current if current is not None and math.isfinite(current) else None,
        }
        self.observations += 1
        if len(self.first) < 4:
            self.first.append(sample)
        self.tail.append(sample)

    def report(self):
        return {"observations": self.observations, "first": self.first, "last": list(self.tail)}


def after_timeout(property_value, explicit_uri):
    """Read three properties only after failure; no new input or acceptance."""
    report = {}
    for name in ("PlaybackStatus", "Position", "Metadata"):
        try:
            value = property_value(name)
            if name == "Metadata":
                uri = value.lookup_value("xesam:url", None)
                length = value.lookup_value("mpris:length", None)
                report["explicit_source"] = uri is not None and uri.unpack() == explicit_uri
                report["length_us"] = length.unpack() if length is not None else None
            else:
                report[name] = value.unpack()
        except Exception as error:
            report[name + "_error"] = type(error).__name__
    return report
