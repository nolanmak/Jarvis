"""Send approved WhatsApp messages through WhatsApp Desktop on the Mac (#2838).

The agent queues approved messages in its WhatsApp outbox. This sender, on the
Mac where WhatsApp Desktop is signed in, claims one item at a time through the
agent's CLI (the iMessage sender's transport: locally or over SSH), opens
`whatsapp://send?phone=<digits>&text=<text>`, and presses Return in WhatsApp
through System Events.

Pressing Return is not proof. The sender reports `dispatched`, and the agent
marks the action sent only when the WhatsApp archive shows the message.

Accessibility: pressing Return needs the Accessibility permission for the
Python that runs this sender. Without it the sender reports the fixed
diagnostic below in its heartbeat and claims nothing, so the agent falls back
to handing the owner the text. It never tries to work around the permission.

At most once: the item is journalled before WhatsApp is opened. A sender that
dies mid-send reports the journalled item `unknown` on its next run and never
types it again.
"""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import urllib.parse

# Appended, not prepended: this directory's send.py must win over imessage/send.py.
sys.path.append(str(Path(__file__).resolve().parent.parent / "imessage"))
from imessage_send import AgentCli, AgentError, Busy  # noqa: E402

OSASCRIPT = "/usr/bin/osascript"
OPEN = "/usr/bin/open"
OSASCRIPT_TIMEOUT_S = 60
DEFAULT_CHAT_WAIT_S = 4

ACCESSIBILITY_MISSING = (
    "Accessibility permission missing for the WhatsApp sender: allow the scheduled "
    "Python in System Settings > Privacy & Security > Accessibility"
)

# `UI elements enabled` is System Events' own report of the Accessibility
# grant for this process. It sends no input.
PROBE = 'tell application "System Events" to get UI elements enabled'

# The wait is argv, never part of the script source. Return is pressed only
# when WhatsApp is the frontmost app, so it can never land in another app.
PRESS_RETURN = """on run argv
tell application "WhatsApp" to activate
delay (item 1 of argv as number)
tell application "System Events"
if name of first application process whose frontmost is true is not "WhatsApp" then error "WhatsApp is not the frontmost app" number 9001
key code 36
end tell
end run"""

PHONE_RE = re.compile(r"[1-9][0-9]{7,14}")
ACCESSIBILITY_ERRORS = ("assistive access", "not allowed to send keystrokes", "(-1719)", "(-25211)", "1002")


def build_url(phone, text):
    """`whatsapp://send` for one phone (digits, country code first) and text."""
    if not PHONE_RE.fullmatch(phone or ""):
        raise ValueError("phone must be 8-15 digits, country code first")
    if not (text or "").strip():
        raise ValueError("empty message")
    return f"whatsapp://send?phone={phone}&text={urllib.parse.quote(text, safe='')}"


class WhatsappAgentCli(AgentCli):
    """Runs `augmentagent whatsapp outbox …` on the agent host."""

    GROUP = "whatsapp"

    def complete(self, action_id, status, reason=None):
        if not re.fullmatch(r"[A-Za-z0-9-]{1,64}", action_id or ""):
            raise AgentError("invalid action id from the outbox")
        args = ["outbox", "complete", action_id, "--status", status]
        if reason:
            args += ["--reason", reason[:300]]
        self._run(args)


class Sender:
    def __init__(self, agent, state_dir, runner=subprocess.run, chat_wait_s=DEFAULT_CHAT_WAIT_S,
                 max_items=5):
        self.agent = agent
        self.state_dir = Path(state_dir)
        self.runner = runner
        self.chat_wait_s = chat_wait_s
        self.max_items = max_items

    @property
    def journal(self):
        return self.state_dir / "journal.json"

    @contextlib.contextmanager
    def lock(self):
        self.state_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        with (self.state_dir / ".send.lock").open("a") as fh:
            try:
                fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as e:
                raise Busy("another sender is running") from e
            yield

    def _write_journal(self, entry):
        tmp = self.journal.with_suffix(".tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as fh:
            json.dump(entry, fh)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, self.journal)

    def _osascript(self, script, *args):
        cmd = [OSASCRIPT, "-e", script]
        if args:
            cmd += ["--", *args]
        return self.runner(cmd, capture_output=True, text=True, timeout=OSASCRIPT_TIMEOUT_S)

    def accessibility_granted(self):
        try:
            done = self._osascript(PROBE)
        except (OSError, subprocess.TimeoutExpired):
            return False
        return done.returncode == 0 and done.stdout.strip() == "true"

    def run_once(self):
        """Reconcile an interrupted item, then send up to `max_items`.
        Returns how many items were handled (0 without the permission)."""
        if not self.accessibility_granted():
            self.agent.heartbeat(ACCESSIBILITY_MISSING)
            print(ACCESSIBILITY_MISSING, file=sys.stderr, flush=True)
            return 0
        try:
            with self.lock():
                self._reconcile_journal()
                self.agent.heartbeat()
                handled = 0
                while handled < self.max_items:
                    item = self.agent.claim()
                    if item is None:
                        break
                    self._process(item)
                    handled += 1
                return handled
        except Busy:
            return 0

    def _reconcile_journal(self):
        if not self.journal.exists():
            return
        entry = json.loads(self.journal.read_text())
        outcome = entry.get("outcome") or {
            "status": "unknown", "reason": "sender was interrupted mid-send; check WhatsApp"}
        self._report(entry, outcome)

    def _report(self, entry, outcome):
        entry["outcome"] = outcome
        self._write_journal(entry)
        self.agent.complete(entry["action_id"], outcome["status"], reason=outcome.get("reason"))
        self.journal.unlink()
        print(f"item {entry['action_id']}: {outcome['status']}", flush=True)

    def _process(self, item):
        entry = {"action_id": item.get("action_id", ""), "state": "dispatching"}
        try:
            url = build_url(item.get("phone", ""), item.get("body", ""))
        except ValueError as error:
            self._report(entry, {"status": "failed", "reason": f"invalid outbox item: {error}"})
            return
        self._write_journal(entry)
        try:
            opened = self.runner([OPEN, url], capture_output=True, text=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired) as error:
            self._report(entry, {"status": "failed", "reason": f"could not open WhatsApp: {error}"})
            return
        if opened.returncode != 0:
            self._report(entry, {"status": "failed",
                                 "reason": "could not open WhatsApp Desktop; is it installed and signed in?"})
            return
        try:
            done = self._osascript(PRESS_RETURN, str(self.chat_wait_s))
        except subprocess.TimeoutExpired:
            self._report(entry, {"status": "unknown", "reason": "WhatsApp did not respond; check the chat"})
            return
        if done.returncode != 0:
            err = (done.stderr or "").strip()
            if any(marker in err for marker in ACCESSIBILITY_ERRORS):
                self.agent.heartbeat(ACCESSIBILITY_MISSING)
                reason = ACCESSIBILITY_MISSING
            elif "9001" in err:
                reason = "WhatsApp was not the frontmost app, so Return was not pressed"
            else:
                reason = f"pressing Return failed (osascript exit {done.returncode})"
            # Return was never pressed: the text may sit unsent in the chat's composer.
            self._report(entry, {"status": "failed", "reason": reason})
            return
        self._report(entry, {"status": "dispatched"})
