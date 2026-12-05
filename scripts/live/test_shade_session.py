"""Supervisor signal safety; never contact a provider."""
import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('rental_supervisor', Path(__file__).with_name('shade_session.py'))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class SupervisorSignalSafety(unittest.TestCase):
    def test_unsafe_recorded_ids_cannot_signal_a_group(self):
        for pid in (-1, 0, 1, True, os.getpid(), os.getpgrp()):
            with self.subTest(pid=pid), patch.object(module.os, 'killpg') as send:
                with self.assertRaises(ValueError):
                    module.signal_owned_group(SimpleNamespace(pid=pid, poll=lambda: None), 'unknown', signal.SIGTERM)
                send.assert_not_called()

    def test_wrong_birth_is_refused_and_our_unchanged_child_can_be_stopped(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], start_new_session=True)
        started = Path(f'/proc/{child.pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
        try:
            with patch.object(module.os, 'killpg') as send:
                with self.assertRaisesRegex(ValueError, 'identity changed'):
                    module.signal_owned_group(child, 'not-the-recorded-start', signal.SIGTERM)
                send.assert_not_called()
            self.assertIsNone(child.poll())
        finally:
            module.signal_owned_group(child, started, signal.SIGTERM)
            child.wait(timeout=3)
        self.assertEqual(child.returncode, -signal.SIGTERM)


if __name__ == '__main__':
    unittest.main()
