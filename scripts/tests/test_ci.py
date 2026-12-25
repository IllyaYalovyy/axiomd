"""Exercise the CI gate boundary with executable fixture gates, not source matching."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

DRIVER = Path(__file__).resolve().parents[1] / 'ci.py'


class GateTests(unittest.TestCase):
    def run_gate(self, body):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'scripts').mkdir()
            gate = root / 'scripts/quality.sh'
            gate.write_text('#!/bin/bash\nset -eu\n' + body)
            gate.chmod(0o755)
            result = subprocess.run(
                [sys.executable, str(DRIVER), 'test'], cwd=root,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                env={**os.environ, 'AXIOMD_PERF_SOAK': '0'},
            )
            log = root / 'out/ci/quality.log'
            return result, log.read_text() if log.exists() else ''

    def test_success_preserves_output_and_enables_the_soak(self):
        result, log = self.run_gate(
            'test "$AXIOMD_PERF_SOAK" = 1\n'
            'test "$RUST_TEST_THREADS" = 1\n'
            'echo "fixture executed"\necho "==> Quality gate passed"\n'
        )
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn('fixture executed', log)

    def test_nonzero_gate_cannot_publish_even_after_success_message(self):
        result, log = self.run_gate('echo "==> Quality gate passed"\nexit 17\n')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Quality gate passed', log)

    def test_missing_packaging_checks_fail_despite_zero_exit(self):
        for message in ('flatpak: NOT CHECKED', 'flatpak parity: NOT MEASURED',
                        '==> Skipping Rust checks: cargo not found'):
            with self.subTest(message=message):
                result, log = self.run_gate(
                    f'echo "{message}"\necho "==> Quality gate passed"\n'
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, log)

    def test_silent_noop_is_not_a_successful_gate(self):
        result, _ = self.run_gate('true\n')
        self.assertNotEqual(result.returncode, 0)


if __name__ == '__main__':
    unittest.main()
