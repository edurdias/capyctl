"""Offline end-to-end process cleanup; no GPU or engine operations."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import v020
from session import identity


class ContextSafetyTests(unittest.TestCase):
    def test_loading_cleanup_ends_recorded_group_not_unrelated_process(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(v020.os.environ):
            root = Path(directory)
            ctx = v020.Context(root, {})
            owned = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'],
                                     start_new_session=True)
            unrelated = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'],
                                         start_new_session=True)
            try:
                state = root / 'state/standalone/server'
                state.mkdir(parents=True)
                with sqlite3.connect(state / 'srv.sqlite3') as db:
                    db.execute('CREATE TABLE runtime_bindings(ownership TEXT, identities_json TEXT)')
                    db.execute('INSERT INTO runtime_bindings VALUES (?, ?)',
                               ('managed', json.dumps([identity(owned.pid)])))
                ctx.deployments = [('standalone', 'loading')]
                ctx.status = lambda *args: {'observed_state': 'loading'}
                def managed_delete(*args, **kwargs):
                    self.assertEqual(args, ('delete', 'deployment', 'loading', '--stop'))
                    self.assertIsNotNone(owned.poll(), 'Loading cleanup relied on lifecycle stop')
                ctx.cli = managed_delete
                ctx.cleanup()
                self.assertEqual(ctx.deployments, [])
                self.assertIsNotNone(owned.poll())
                self.assertIsNone(unrelated.poll())
            finally:
                for process in (owned, unrelated):
                    if process.poll() is None:
                        process.kill()
                    process.wait(timeout=2)

    def test_final_down_fences_recorded_roles_even_if_managed_cleanup_fails(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(v020.os.environ):
            ctx = v020.Context(Path(directory), {})
            process = ctx.spawn([sys.executable, '-c', 'import time; time.sleep(30)'], 'role')
            try:
                ctx.cleanup = mock.Mock(side_effect=AssertionError('managed cleanup failed'))
                with self.assertRaisesRegex(AssertionError, 'managed cleanup failed'):
                    ctx.down()
                self.assertIsNotNone(process.poll())
            finally:
                if process.poll() is None:
                    process.kill()
                process.wait(timeout=2)


if __name__ == '__main__':
    unittest.main()
