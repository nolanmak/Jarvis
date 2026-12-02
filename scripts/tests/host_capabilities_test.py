"""The CI switch that turns a missing sandbox from a skip into a failure (#1048).

Hosts that cannot enforce the command sandbox skip those tests locally. CI sets
REQUIRE_ENFORCEABLE_SANDBOX=1 so a runner that loses Landlock, libseccomp or
Poppler fails the job instead of passing with zero sandbox coverage. These
tests fake a non-enforceable report; no probe of this host is involved.

The same switch covers the Linux-only facilities behind the native VM and
bridge suites (#3175): the classes below load those suites with this host
reported as a Mac and check that their kernel-bound paths skip with the
facility named, while their portable paths still run.
"""
import importlib.util
import io
import os
from pathlib import Path
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location(
    'host_capabilities', Path(__file__).with_name('host_capabilities.py'))
capabilities = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(capabilities)

FAKE_REASON = 'kernel Landlock ABI is 3; the command sandbox needs ABI 6+ (Linux 6.12+)'

# #3175: the paths of these suites that need a Linux kernel facility, the word
# their skip reason must name, and the portable paths that must still run.
LINUX_ONLY = {
    'native_vm': (Path(__file__).parents[1] / 'test-native-provider-vm.py', {
        'NativeVmTests.test_preflight_waits_for_complete_readiness_publication': 'subreaper',
        'NativeVmTests.test_preflight_rejects_malformed_readiness_without_admission': 'subreaper',
        'NativeVmTests.test_cancel_partial_readiness_reaps_worker_without_admission': 'subreaper',
        'NativeVmTests.test_preflight_ready_does_not_dispatch_without_controller_admission': 'subreaper',
        'NativeVmTests.test_cancel_waiting_vm_cleans_without_model_dispatch': 'subreaper',
    }, ['NativeVmTests.test_undeclared_runtime_sibling_refuses_launch']),
    'bridge': (Path(__file__).with_name('codex_tool_bridge_test.py'), {
        'ToolPolicyTests.test_command_cannot_read_outside_scope': 'command sandbox',
        'ToolPolicyTests.test_command_cannot_read_credential_files_inside_read_scope': 'command sandbox',
        'BuildScratchTests.test_two_cargo_calls_in_a_session_reuse_the_target_directory': 'mke2fs',
        'BuildScratchTests.test_session_close_removes_its_scratch_and_records_its_owner': 'mke2fs',
    }, ['BuildScratchTests.test_missing_or_unsafe_scratch_root_fails_closed_naming_the_path',
        'BuildScratchTests.test_default_space_limits_are_documented_values']),
}


def darwin():
    """Report this host the way a Mac does, for probes that read the platform."""
    return mock.patch.multiple(capabilities.platform, system=lambda: 'Darwin',
                               machine=lambda: 'arm64')


def run_case(case):
    """Run one synthetic TestCase class and return its result."""
    result = unittest.TestResult()
    unittest.defaultTestLoader.loadTestsFromTestCase(case).run(result)
    return result


def load_suite(path, name):
    """Load a suite while the host reports itself as macOS.

    Requirements are decided when the suite is imported, so the probes must
    see the non-Linux host there, not when its tests run.
    """
    with darwin():
        spec = importlib.util.spec_from_file_location(name, path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    return module


def run_names(module, names, require=None):
    """Run named `Class.method` tests of a loaded suite and return the result."""
    suite = unittest.TestSuite()
    for name in names:
        case, method = name.split('.')
        suite.addTest(getattr(module, case)(method))
    result = unittest.TestResult()
    with switch(require):
        suite.run(result)
    return result


def observed_skips(result):
    return {'.'.join(test.id().split('.')[-2:]): reason for test, reason in result.skipped}


def switch(value):
    environment = {key: item for key, item in os.environ.items() if key != capabilities.REQUIRE_ENV}
    if value is not None:
        environment[capabilities.REQUIRE_ENV] = value
    return mock.patch.dict(os.environ, environment, clear=True)


class RequirementTests(unittest.TestCase):
    def synthetic_cases(self, reason):
        ran = []

        class Method(unittest.TestCase):
            @capabilities.requirement(reason)
            def test_confined(self):
                ran.append('method')

        @capabilities.requirement(reason)
        class Whole(unittest.TestCase):
            def test_confined(self):
                ran.append('class')

        return Method, Whole, ran

    def test_unavailable_capability_skips_with_its_reason_when_the_switch_is_off(self):
        for value in (None, '', '0'):
            with self.subTest(switch=value), switch(value):
                for case in self.synthetic_cases(FAKE_REASON)[:2]:
                    result = run_case(case)
                    self.assertTrue(result.wasSuccessful())
                    self.assertEqual([reason for _, reason in result.skipped], [FAKE_REASON])

    def test_unavailable_capability_fails_when_the_switch_is_on(self):
        with switch('1'):
            *cases, ran = self.synthetic_cases(FAKE_REASON)
            for case in cases:
                result = run_case(case)
                self.assertFalse(result.wasSuccessful())
                self.assertEqual(result.skipped, [])
                self.assertEqual(len(result.failures), 1)
                message = result.failures[0][1]
                self.assertIn(capabilities.REQUIRE_ENV + '=1', message)
                self.assertIn(FAKE_REASON, message)
            self.assertEqual(ran, [], 'a failing requirement must not run the confined body')

    def test_available_capability_runs_regardless_of_the_switch(self):
        for value in (None, '1'):
            with self.subTest(switch=value), switch(value):
                *cases, ran = self.synthetic_cases(None)
                for case in cases:
                    self.assertTrue(run_case(case).wasSuccessful())
                self.assertEqual(sorted(ran), ['class', 'method'])


class ReportTests(unittest.TestCase):
    def report(self, value, sandbox=None, poppler=None):
        out, err = io.StringIO(), io.StringIO()
        with switch(value), \
                mock.patch.object(capabilities, 'landlock_abi', return_value=3), \
                mock.patch.object(capabilities, 'sandbox_unavailable_reason', return_value=sandbox), \
                mock.patch.object(capabilities, 'poppler_unavailable_reason', return_value=poppler), \
                mock.patch('sys.stdout', out), mock.patch('sys.stderr', err):
            return capabilities.main(), out.getvalue(), err.getvalue()

    def test_report_fails_only_when_the_switch_is_on_and_enforcement_is_missing(self):
        code, out, _ = self.report(None, sandbox=FAKE_REASON)
        self.assertEqual(code, 0)
        self.assertIn('command sandbox: ' + FAKE_REASON, out)

        code, _, err = self.report('1', sandbox=FAKE_REASON)
        self.assertEqual(code, 1)
        self.assertIn(capabilities.REQUIRE_ENV + '=1', err)
        self.assertIn(FAKE_REASON, err)

        missing = 'Poppler is not installed (apt install poppler-utils): missing /usr/bin/pdftoppm'
        code, _, err = self.report('1', poppler=missing)
        self.assertEqual(code, 1)
        self.assertIn(missing, err)

    def test_report_passes_with_the_switch_on_when_everything_is_enforceable(self):
        code, out, err = self.report('1')
        self.assertEqual(code, 0)
        self.assertIn('command sandbox: enforceable', out)
        self.assertIn('PDF renderer: installed', out)
        self.assertEqual(err, '')


class LinuxFacilityTests(unittest.TestCase):
    """#3175: the supervisor and build-cache probes name facility and host."""

    def test_non_linux_host_has_neither_supervision_nor_a_build_cache(self):
        with darwin():
            supervisor = capabilities.supervisor_unavailable_reason()
            cache = capabilities.build_cache_unavailable_reason()
        for reason, facility in [(supervisor, 'subreaper'), (cache, 'mke2fs')]:
            self.assertIn(facility, reason)
            self.assertIn('Darwin', reason)
        self.assertIn('/proc/self/task/<tid>/children', supervisor)

    def test_a_linux_host_that_has_the_facilities_runs_the_tests(self):
        # A readable file stands in for the kernel's children list and mke2fs.
        with mock.patch.object(capabilities.platform, 'system', lambda: 'Linux'), \
                mock.patch.object(capabilities, 'PROC_CHILDREN', __file__), \
                mock.patch.object(capabilities, 'MKE2FS', (__file__,)):
            self.assertIsNone(capabilities.supervisor_unavailable_reason())
            self.assertIsNone(capabilities.build_cache_unavailable_reason())

    def test_a_linux_host_missing_a_facility_names_what_to_install(self):
        with mock.patch.object(capabilities.platform, 'system', lambda: 'Linux'), \
                mock.patch.object(capabilities, 'PROC_CHILDREN', '/synthetic/absent/children'), \
                mock.patch.object(capabilities, 'MKE2FS', ('/synthetic/absent/mke2fs',)):
            self.assertIn('CONFIG_PROC_CHILDREN', capabilities.supervisor_unavailable_reason())
            self.assertIn('e2fsprogs', capabilities.build_cache_unavailable_reason())


class LinuxOnlySuiteTests(unittest.TestCase):
    """#3175: off Linux the VM and bridge suites skip, never fail or error."""

    @classmethod
    def setUpClass(cls):
        cls.suites = {key: load_suite(path, 'jarvis_suite_' + key)
                      for key, (path, _linux_only, _portable) in LINUX_ONLY.items()}

    def test_kernel_bound_paths_skip_and_name_the_missing_facility(self):
        for key, (_path, linux_only, _portable) in LINUX_ONLY.items():
            with self.subTest(suite=key):
                result = run_names(self.suites[key], linux_only)
                self.assertEqual(result.failures + result.errors, [])
                skipped = observed_skips(result)
                self.assertEqual(sorted(skipped), sorted(linux_only))
                for name, facility in linux_only.items():
                    self.assertIn(facility, skipped[name])
                    self.assertIn('Darwin', skipped[name])

    def test_portable_paths_still_run_off_linux(self):
        for key, (_path, _linux_only, portable) in LINUX_ONLY.items():
            with self.subTest(suite=key):
                result = run_names(self.suites[key], portable)
                self.assertEqual(result.skipped, [], 'a portable test must not skip off Linux')
                self.assertTrue(result.wasSuccessful(), result.failures + result.errors)

    def test_a_missing_facility_still_fails_under_the_ci_switch(self):
        for key, (_path, linux_only, _portable) in LINUX_ONLY.items():
            name = sorted(linux_only)[0]
            with self.subTest(suite=key):
                result = run_names(self.suites[key], [name], require='1')
                self.assertEqual(result.skipped, [])
                self.assertEqual(len(result.failures), 1)
                self.assertIn(capabilities.REQUIRE_ENV + '=1', result.failures[0][1])


if __name__ == '__main__':
    unittest.main()
