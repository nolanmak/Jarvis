"""Tests for the Mac-side WhatsApp sender (#2838).

osascript and `open` are a fake runner and the agent is a fake, so the suite
runs anywhere without WhatsApp, Accessibility or a real send.
"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import whatsapp_send as snd  # noqa: E402
import send as cli  # noqa: E402

PHONE = "15555550100"  # pii-ok synthetic
ITEM = {"action_id": "0b6c1f7e-1111-4222-8333-444455556666", "phone": PHONE, "body": "buy milk & eggs?"}


class FakeAgent:
    def __init__(self, items=()):
        self.items = list(items)
        self.completed = []
        self.heartbeats = []
        self.claims = 0

    def claim(self):
        self.claims += 1
        return self.items.pop(0) if self.items else None

    def heartbeat(self, error=None):
        self.heartbeats.append(error)

    def complete(self, action_id, status, reason=None):
        self.completed.append((action_id, status, reason))


class FakeRunner:
    """Records commands; scripted results per command kind."""

    def __init__(self, probe="true", open_rc=0, press_rc=0, press_err="", press_timeout=False):
        self.calls = []
        self.probe, self.open_rc, self.press_rc = probe, open_rc, press_rc
        self.press_err, self.press_timeout = press_err, press_timeout

    def __call__(self, cmd, **kw):
        self.calls.append(cmd)
        if cmd[0] == snd.OPEN:
            return subprocess.CompletedProcess(cmd, self.open_rc, "", "")
        if cmd[2] == snd.PROBE:
            return subprocess.CompletedProcess(cmd, 0 if self.probe else 1, f"{self.probe}\n", "")
        if self.press_timeout:
            raise subprocess.TimeoutExpired(cmd, 60)
        return subprocess.CompletedProcess(cmd, self.press_rc, "", self.press_err)

    def kinds(self):
        return ["open" if c[0] == snd.OPEN else ("probe" if c[2] == snd.PROBE else "press") for c in self.calls]


class UrlTests(unittest.TestCase):
    def test_url_encodes_text_and_validates_phone(self):
        url = snd.build_url(PHONE, "buy milk & eggs?\nnow #1 100%")
        parsed = urllib.parse.urlsplit(url)
        self.assertEqual((parsed.scheme, parsed.netloc), ("whatsapp", "send"))
        query = urllib.parse.parse_qs(parsed.query)
        self.assertEqual(query["phone"], [PHONE])
        self.assertEqual(query["text"], ["buy milk & eggs?\nnow #1 100%"])
        self.assertNotIn(" ", url)
        self.assertNotIn("\n", url)
        for bad in ["+15555550100", "0155555501", "1234567", "1" * 16, "abc", ""]:
            with self.assertRaises(ValueError):
                snd.build_url(bad, "hi")
        with self.assertRaises(ValueError):
            snd.build_url(PHONE, "  ")


class SenderTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.state = Path(self.tmp.name) / "state"

    def tearDown(self):
        self.tmp.cleanup()

    def sender(self, agent, runner):
        return snd.Sender(agent, self.state, runner=runner, chat_wait_s=0)

    def test_dispatches_once_with_url_then_return(self):
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner()
        self.assertEqual(self.sender(agent, runner).run_once(), 1)
        self.assertEqual(runner.kinds(), ["probe", "open", "press"])
        self.assertEqual(runner.calls[1][1], snd.build_url(PHONE, ITEM["body"]))
        self.assertEqual(runner.calls[2][-2:], ["--", "0"], "wait is argv after --")
        self.assertEqual(agent.completed, [(ITEM["action_id"], "dispatched", None)])
        self.assertEqual(agent.heartbeats, [None])
        self.assertFalse((self.state / "journal.json").exists())

    def test_missing_accessibility_reports_and_claims_nothing(self):
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner(probe="false")
        self.assertEqual(self.sender(agent, runner).run_once(), 0)
        self.assertEqual(agent.heartbeats, [snd.ACCESSIBILITY_MISSING])
        self.assertEqual(agent.claims, 0)
        self.assertEqual(runner.kinds(), ["probe"], "never opens WhatsApp or presses keys")

    def test_keystroke_refused_fails_with_the_accessibility_reason(self):
        err = "System Events got an error: osascript is not allowed to send keystrokes. (1002)"
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner(press_rc=1, press_err=err)
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed, [(ITEM["action_id"], "failed", snd.ACCESSIBILITY_MISSING)])
        self.assertIn(snd.ACCESSIBILITY_MISSING, agent.heartbeats)

    def test_whatsapp_not_frontmost_never_presses_return(self):
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner(press_rc=1, press_err="error (9001)")
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed[0][1], "failed")
        self.assertIn("frontmost", agent.completed[0][2])

    def test_open_failure_and_bad_items_fail_without_keystrokes(self):
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner(open_rc=1)
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed[0][1], "failed")
        self.assertNotIn("press", runner.kinds())
        agent, runner = FakeAgent([dict(ITEM, phone="+1 555")]), FakeRunner()
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed[0][1], "failed")
        self.assertEqual(runner.kinds(), ["probe"])

    def test_timeout_is_unknown(self):
        agent, runner = FakeAgent([dict(ITEM)]), FakeRunner(press_timeout=True)
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed[0][1], "unknown")

    def test_an_interrupted_send_is_reported_unknown_and_never_retyped(self):
        self.state.mkdir(parents=True)
        (self.state / "journal.json").write_text(json.dumps({"action_id": ITEM["action_id"], "state": "dispatching"}))
        agent, runner = FakeAgent(), FakeRunner()
        self.sender(agent, runner).run_once()
        self.assertEqual(agent.completed, [(ITEM["action_id"], "unknown", "sender was interrupted mid-send; check WhatsApp")])
        self.assertEqual(runner.kinds(), ["probe"])


class AgentCliTests(unittest.TestCase):
    def test_commands_use_the_whatsapp_group_over_the_shared_transport(self):
        calls = []

        def runner(cmd, **kw):
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, '{"version":1,"item":null}\n', "")

        agent = snd.WhatsappAgentCli("/home/agent/Jarvis", remote="agent@agent-host", runner=runner)
        self.assertIsNone(agent.claim())
        agent.complete(ITEM["action_id"], "dispatched")
        self.assertEqual(calls[0][0], "ssh")
        self.assertIn("whatsapp outbox claim --json", calls[0][-1])
        self.assertIn(f"whatsapp outbox complete {ITEM['action_id']} --status dispatched", calls[1][-1])
        with self.assertRaises(snd.AgentError):
            agent.complete("x; rm -rf /", "dispatched")

    def test_cli_main_wires_the_sender(self):
        seen = {}

        class FakeSender:
            def __init__(self, agent, state_dir, chat_wait_s, max_items):
                seen.update(agent=agent, wait=chat_wait_s)

            def run_once(self):
                return 0

        rc = cli.main(["--agent-dir", "/home/agent/Jarvis", "--chat-wait", "2"], sender_factory=FakeSender)
        self.assertEqual(rc, 0)
        self.assertIsInstance(seen["agent"], snd.WhatsappAgentCli)
        self.assertEqual(seen["wait"], 2.0)


class ScheduleTests(unittest.TestCase):
    def test_send_job_plist_runs_send_py_every_few_seconds(self):
        import schedule
        plist = schedule.make_plist(["--remote", "agent@agent-host", "--agent-dir", "/home/agent/Jarvis"],
                                    30, home="/Users/test", job="send", interval_s=15)
        self.assertEqual(plist["Label"], "org.augmentagent.whatsapp-send")
        self.assertTrue(plist["ProgramArguments"][1].endswith("whatsapp/send.py"))
        self.assertEqual(plist["StartInterval"], 15)
        self.assertTrue(plist["StandardOutPath"].endswith("whatsapp-send.log"))
        self.assertEqual(schedule.make_plist([], 30, home="/Users/test")["Label"], schedule.LABEL)


if __name__ == "__main__":
    unittest.main()
