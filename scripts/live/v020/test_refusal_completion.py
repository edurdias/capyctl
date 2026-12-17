#!/usr/bin/env python3
"""Issue #463: a refused session still completes and keeps ownership until collection."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import session

FAKE_SMI = '''#!/bin/sh
case "$*" in
  *compute-apps*) [ -n "$FAKE_GPU_FAIL" ] && exit 9; printf '%s' "$FAKE_GPU_PIDS" ;;
  *) echo 'Fake GPU, 0.0, 0' ;;
esac
'''


class RefusalCompletionTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name)
        self.root = self.home / 'keystone-v020'
        self.marker = self.home / 'LIVE-SESSION-IN-USE.txt'
        tools = self.home / 'fakebin'
        tools.mkdir()
        smi = tools / 'nvidia-smi'
        smi.write_text(FAKE_SMI)
        smi.chmod(0o755)
        self.env = {**os.environ, 'HOME': str(self.home), 'V020': str(self.root),
                    'PATH': f'{tools}:{os.environ["PATH"]}', 'ONLY': 'LC13'}

    def remote(self, *args, **env):
        return subprocess.run(['bash', str(HERE / 'remote.sh'), *args], capture_output=True,
                              text=True, timeout=120, env={**self.env, **env}, check=False)

    def assert_refused(self, result, reason):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        record = json.loads((self.root / 'completion.json').read_text())
        self.assertNotEqual(record['exit_code'], 0)
        self.assertEqual(record['verdict'], 'refused')
        self.assertIn(reason, record['refusal']['reason'])
        exported = json.loads((self.root / 'export/completion.json').read_text())
        self.assertEqual(exported['verdict'], 'refused')
        self.assertEqual(self.marker.read_text().strip(), str(self.root))
        return record

    def test_busy_gpu_refusal_writes_completion_and_keeps_marker(self):
        record = self.assert_refused(self.remote('all', FAKE_GPU_PIDS='4242\n'),
                                     'GPU compute processes exist')
        self.assertEqual(record['refusal']['gpu_pids'], [4242])
        self.assertFalse((self.root / 'gpu-before.json').exists())

    def test_gpu_query_failure_writes_completion_and_keeps_marker(self):
        self.assert_refused(self.remote('all', FAKE_GPU_FAIL='1'), 'query failed')

    def test_runner_release_ends_ownership_after_collection(self):
        self.assert_refused(self.remote('all', FAKE_GPU_PIDS='4242\n'), 'GPU compute')
        result = self.remote('release', FAKE_GPU_PIDS='')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.marker.exists())

    def test_release_never_removes_another_sessions_marker(self):
        self.root.mkdir()
        self.marker.write_text('other-session\n')
        result = self.remote('release', FAKE_GPU_PIDS='')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.marker.read_text(), 'other-session\n')

    def test_down_alone_keeps_the_marker(self):
        self.root.mkdir()
        self.marker.write_text(str(self.root) + '\n')
        old = os.environ.get('HOME')
        os.environ['HOME'] = str(self.home)
        self.addCleanup(lambda: os.environ.__setitem__('HOME', old))
        session.down(self.root)
        self.assertTrue(self.marker.exists())
        session.release(str(self.root))
        self.assertFalse(self.marker.exists())

    def test_begin_archives_a_previous_refusal(self):
        self.root.mkdir()
        (self.root / 'completion.json').write_text('{}')
        (self.root / 'refusal.json').write_text('{}')
        old = os.environ.get('HOME')
        os.environ['HOME'] = str(self.home)
        self.addCleanup(lambda: os.environ.__setitem__('HOME', old))
        session.begin(self.root)
        self.assertFalse((self.root / 'refusal.json').exists())
        self.assertEqual(len(list((self.root / 'attempts').glob('*/refusal.json'))), 1)


if __name__ == '__main__':
    unittest.main()
