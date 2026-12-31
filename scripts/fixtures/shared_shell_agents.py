"""Registered session acceptance shared by the X11 and native Wayland fixtures."""
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

from .shell_screenshots import wait_for_header_change


@dataclass
class AgentHeader:
    bar: str
    evidence: Path
    capture: Callable
    msg: Callable
    wait_for: Callable

    def publish_and_locate(self, publish, width):
        """Check both visible transitions and a repeated waiting heartbeat."""
        log = self.evidence / "session.log"
        idle = self.capture("agent-summary-idle")
        publish("running", 1)
        self.wait_for(lambda: self.msg("get_agent_summary")["running"] == 1,
                      "registered running transition")
        if self.bar == "xilem_bar":
            self.wait_for(lambda: "agent summary: Agents 1 run" in log.read_text(),
                          "running summary reaches Xilem title")
        else:
            wait_for_header_change(idle, self.capture, self.wait_for, "agent-summary-running")

        publish("waiting", 2)
        self.wait_for(lambda: self.msg("get_agent_summary")["waiting"] == 1,
                      "registered waiting transition")
        self.wait_for(lambda: "shared agents: Agents 0 run · 1 wait" in log.read_text(),
                      "waiting summary reaches sidebar")

        def notice_ids():
            return [row["id"] for row in self.msg("get_notifications")["notifications"]
                    if row["app"] == "JWM Agents"]

        notices = self.wait_for(notice_ids, "waiting transition creates a notification")
        assert len(notices) == 1, notices
        publish("waiting", 3)
        assert notice_ids() == notices, "waiting heartbeat duplicated its notification"
        if self.bar == "xilem_bar":
            self.capture("agent-summary-waiting")
            point = width // 2, 25
        else:
            point = wait_for_header_change(self.evidence / "agent-summary-running.png",
                                           self.capture, self.wait_for, "agent-summary-waiting")
        return point, notices[0]

    def exercise(self, point, click, key, artifact):
        def panel(kind):
            return self.msg("get_system_ui")["kind"] == kind

        def dismiss():
            key("Escape")
            self.wait_for(lambda: not self.msg("get_system_ui")["active"],
                          "header picker releases modal focus")

        # Xilem has a direct title action. Shared live activities expose the
        # list on primary click and the current activity on secondary click.
        click(*point)
        if self.bar != "xilem_bar":
            self.wait_for(lambda: panel("live_activities"), "primary click opens live activities")
            self.capture("agent-live-activities")
            key("Return")
            self.wait_for(lambda: panel("launcher"), "activating the Agent row opens the picker")
            dismiss()
            click(*point, button=3)
        self.wait_for(lambda: panel("launcher"), "header summary opens the same session picker")
        self.capture(artifact)
        dismiss()
