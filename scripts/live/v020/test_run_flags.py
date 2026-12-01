"""Lab target flags reject unsafe plans before any remote operation."""
from pathlib import Path
import subprocess
import tempfile
import unittest


RUNNER = Path(__file__).with_name('run.sh')


class RunFlagTests(unittest.TestCase):
    def run_plan(self, *flags):
        return subprocess.run(['bash', str(RUNNER), *flags, '--dry-run'],
                              capture_output=True, text=True, timeout=5)

    def test_host_b_requires_current_owner_release(self):
        result = self.run_plan('--host', 'b')
        self.assertEqual(result.returncode, 2)
        self.assertIn('host B requires current owner release', result.stderr)

    def test_lab_hosts_cannot_install_engine_prerequisites(self):
        result = self.run_plan('--host', 'a')
        self.assertEqual(result.returncode, 2)
        self.assertIn('existing environments are read-only', result.stderr)

    def test_approved_host_a_plan_uses_read_only_mapping_without_remote_access(self):
        with tempfile.TemporaryDirectory() as directory:
            mapping = Path(directory) / 'engines.env'
            mapping.write_text('')
            result = self.run_plan('--host', 'a', '--skip-setup', '--engines', str(mapping),
                                   '--only', 'EM1')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('EM1', result.stdout)
            self.assertNotIn('P3-vllm033 [', result.stdout)


if __name__ == '__main__':
    unittest.main()
