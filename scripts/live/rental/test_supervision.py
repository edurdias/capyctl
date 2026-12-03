"""Exercise the real wrapper with a fake provider CLI, never a rental API."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('rental_supervisor', HERE.parent / 'shade_session.py')
supervisor = importlib.util.module_from_spec(spec)
spec.loader.exec_module(supervisor)


class Supervision(unittest.TestCase):
    def exercise(self, outcome):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            events = root / 'events'
            provider = root / 'shade'
            provider.write_text('''#!/usr/bin/env python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ['FAKE_RENTAL_ROOT'])
action = sys.argv[2]
with (root / 'events').open('a') as stream: stream.write(action + '\\n')
if action == 'delete':
    (root / 'deleted').touch()
    print('{}')
else:
    print(json.dumps({'status': 'deleted' if (root / 'deleted').exists() else 'active'}))
''')
            provider.chmod(0o700)
            child = root / 'child.py'
            child.write_text('''import os, pathlib, signal, sys, time
root = pathlib.Path(os.environ['FAKE_RENTAL_ROOT'])
def cleanup(*args):
    with (root / 'events').open('a') as stream: stream.write('cleanup\\n')
    raise SystemExit(0)
if sys.argv[1] == 'deadline':
    signal.signal(signal.SIGTERM, cleanup)
    time.sleep(10)
else:
    with (root / 'events').open('a') as stream: stream.write('cleanup\\n')
    raise SystemExit(7 if sys.argv[1] == 'failure' else 0)
''')
            prior = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
            real_sleep = time.sleep
            try:
                with patch.dict(os.environ, {'PATH': str(root) + os.pathsep + os.environ['PATH'],
                                             'FAKE_RENTAL_ROOT': str(root)}), \
                     patch.object(sys, 'argv', ['shade_session.py', '--instance',
                         '00000000-0000-0000-0000-000000000000', '--out', str(root / 'out'),
                         '--max-seconds', '1', '--', sys.executable, str(child), outcome]), \
                     patch.object(supervisor.time, 'sleep', lambda seconds: real_sleep(min(seconds, .01))), \
                     contextlib.redirect_stdout(io.StringIO()):
                    result = supervisor.main()
            finally:
                for sig, handler in prior.items():
                    signal.signal(sig, handler)
            lines = events.read_text().splitlines()
            self.assertLess(lines.index('cleanup'), lines.index('delete'))
            self.assertTrue(json.loads((root / 'out/rental-deletion.json').read_text())['deletion_requested'])
            self.assertEqual(json.loads((root / 'out/rental-deletion.json').read_text())['status'], 'deleted')
            return result

    def test_success_cleans_before_provider_deletion(self):
        self.assertEqual(self.exercise('success'), 0)

    def test_failure_still_deletes_after_cleanup(self):
        self.assertEqual(self.exercise('failure'), 7)

    def test_deadline_allows_child_cleanup_then_deletes(self):
        self.assertEqual(self.exercise('deadline'), 124)


if __name__ == '__main__':
    unittest.main()
