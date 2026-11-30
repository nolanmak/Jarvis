"""The phone compatibility receipt must reject failed, skipped or filtered phases."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

PATH = Path(__file__).resolve().parents[1] / "phone-upgrade-test.py"
PHASES = ["seed", "upgrade", "rollback", "reupgrade"]
SUMMARY = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n"

def load():
    spec = importlib.util.spec_from_file_location("phone_upgrade", PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module

class PhoneUpgradeCiTest(unittest.TestCase):
    def run_phases(self, module, output, outputs):
        """Drive the phase loop with synthetic cargo output; git stays mocked."""
        def run(command, **kwargs):
            if command[0] == "git":
                return SimpleNamespace(returncode=0, stdout="")
            stdout, returncode = outputs[kwargs["env"]["PHONE_UPGRADE_FIXTURE_PHASE"]]
            return SimpleNamespace(returncode=returncode, stdout=stdout)
        status, failure = None, None
        with mock.patch.object(sys, "argv", [str(PATH), "--output", str(output)]), \
                mock.patch.object(module.subprocess, "check_output", return_value="synthetic-commit\n"), \
                mock.patch.object(module.subprocess, "run", side_effect=run) as calls, \
                mock.patch.object(module.shutil, "copyfile"), \
                contextlib.redirect_stdout(io.StringIO()):
            try:
                status = module.main()
            except RuntimeError as error:
                failure = str(error)
        return SimpleNamespace(
            status=status, failure=failure,
            cargo=[call for call in calls.call_args_list if call.args[0][0] != "git"],
            receipt=json.loads((output.resolve() / "receipt.json").read_text()))

    def test_phase_rejects_failed_skipped_filtered_and_non_unique_summaries(self):
        module = load()
        good = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s"
        self.assertEqual(module.validate_output(good, 0), 1)
        for output, code in [("", 0), (good, 1), (good + "\n" + good, 0),
                             (good.replace("result: ok", "result: FAILED"), 0),
                             (good.replace("1 passed", "0 passed"), 0),
                             (good.replace("1 passed", "2 passed"), 0),
                             (good.replace("0 failed", "1 failed"), 0),
                             (good.replace("0 ignored", "1 ignored"), 0),
                             (good.replace("0 measured", "1 measured"), 0),
                             (good.replace("0 filtered out", "1 filtered out"), 0)]:
            with self.subTest(output=output, code=code):
                with self.assertRaises(ValueError) as caught:
                    module.validate_output(output, code)
                self.assertTrue(str(caught.exception))

    def test_every_completed_phase_is_recorded_with_command_status_and_validation(self):
        module = load()
        with tempfile.TemporaryDirectory() as directory:
            result = self.run_phases(module, Path(directory) / "phone-upgrade",
                                     {phase: (SUMMARY, 0) for phase in PHASES})
        self.assertEqual((result.status, result.failure), (0, None))
        self.assertTrue(result.receipt["passed"])
        self.assertEqual([(item["phase"], item["exit_status"], item["passed"]) for item in result.receipt["phases"]],
                         [(phase, 0, True) for phase in PHASES])
        self.assertTrue(all("error" not in item for item in result.receipt["phases"]))
        self.assertEqual(len(result.cargo), len(PHASES))
        for call in result.cargo:
            self.assertEqual(call.args[0][1:3], ["test", "--locked"])
            self.assertEqual(call.args[0][-3:], ["--", "--ignored", "--exact"])
            self.assertEqual(call.kwargs["env"]["AUGMENTAGENT_GH_DISABLE"], "1")
            self.assertEqual(call.kwargs["env"]["AUGMENTAGENT_PHONE_ENABLED"], "0")

    def test_rejected_phase_records_a_reason_and_leaves_later_phases_unclaimed(self):
        broken = [("upgrade", (SUMMARY, 1)),
                  ("rollback", (SUMMARY.replace("0 ignored", "1 ignored"), 0)),
                  ("reupgrade", ("", 0))]
        for phase, phase_output in broken:
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as directory:
                module = load()
                outputs = dict({name: (SUMMARY, 0) for name in PHASES}, **{phase: phase_output})
                output = Path(directory) / "phone-upgrade"
                result = self.run_phases(module, output, outputs)
                self.assertTrue(result.failure)
                self.assertFalse(result.receipt["passed"])
                failed = result.receipt["phases"][-1]
                self.assertEqual(failed["phase"], phase)
                self.assertEqual(failed["exit_status"], phase_output[1])
                self.assertFalse(failed["passed"])
                self.assertTrue(failed["error"])
                self.assertEqual([item["phase"] for item in result.receipt["phases"]],
                                 PHASES[:PHASES.index(phase) + 1])
                self.assertEqual(len(result.cargo), len(result.receipt["phases"]))
                self.assertTrue((output.resolve() / (phase + ".log")).exists())

if __name__ == "__main__":
    unittest.main()
