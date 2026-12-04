"""Offline local-release and owned-worker shutdown checks, never rental access."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('rental_session', Path(__file__).with_name('session.py'))
session = importlib.util.module_from_spec(spec)
probe_spec = importlib.util.spec_from_file_location('rental_probe', Path(__file__).with_name('probe.py'))
probe = importlib.util.module_from_spec(probe_spec)
probe_spec.loader.exec_module(probe)
spec.loader.exec_module(session)


class AssetsAndShutdown(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def assets(self):
        files = {'install.sh': b'#!/bin/sh\nexit 0\n',
                 'capyctl-0.2.1-linux-x86_64.tar.gz': b'checksum fixture, not executed'}
        for name, content in files.items():
            (self.root / name).write_bytes(content)
        manifest = ''.join(hashlib.sha256(value).hexdigest() + '  ' + name + '\n'
                           for name, value in files.items())
        (self.root / 'SHA256SUMS').write_text(manifest)
        return manifest

    def test_verified_local_release_fingerprints_manifest(self):
        manifest = self.assets()
        self.assertEqual(session.verify_assets(self.root, '0.2.1'), hashlib.sha256(manifest.encode()).hexdigest())

    def test_modified_installer_is_refused_before_execution(self):
        self.assets()
        (self.root / 'install.sh').write_text('changed')
        with self.assertRaisesRegex(ValueError, 'checksum'):
            session.verify_assets(self.root, '0.2.1')

    def test_missing_draft_assets_are_explicit(self):
        with self.assertRaisesRegex(ValueError, 'missing'):
            session.verify_assets(self.root, '0.2.1')

    def test_quiesce_stops_only_verified_detached_worker(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'], start_new_session=True)
        self.addCleanup(child.wait, timeout=2)
        self.addCleanup(lambda: child.kill() if child.poll() is None else None)
        identity = self.root / 'worker.json'
        session.pid_record(child.pid, identity)
        session.terminate_worker(identity, seconds=1)
        self.assertFalse(session.pid_alive(identity))
        child.wait(timeout=2)

    def test_stale_worker_identity_cannot_signal_current_process(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'], start_new_session=True)
        self.addCleanup(child.wait, timeout=2)
        self.addCleanup(lambda: child.kill() if child.poll() is None else None)
        identity = self.root / 'worker.json'
        session.pid_record(child.pid, identity)
        data = json.loads(identity.read_text())
        data['ticks'] = 'different'
        identity.write_text(json.dumps(data))
        session.terminate_worker(identity, seconds=1)
        self.assertIsNone(child.poll())
        child.terminate()
        child.wait(timeout=2)

    def test_group_signal_target_is_never_init_or_everything(self):
        # owned_group only validates; it never signals. killpg(1, sig) is kill(-1, sig).
        for value in (1, 0, -1, True, '1', None, os.getpid(), os.getpgrp()):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'cleanup refused'):
                session.owned_group(value)
        leader = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], start_new_session=True)
        self.addCleanup(leader.wait, timeout=2)
        self.addCleanup(leader.kill)
        self.assertEqual(session.owned_group(leader.pid), leader.pid)
        # A child in our own group is not a group leader: refused, never signalled.
        member = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
        self.addCleanup(member.wait, timeout=2)
        self.addCleanup(member.kill)
        with self.assertRaisesRegex(ValueError, 'process-group leader'):
            session.owned_group(member.pid)

    def test_ubuntu_2204_glibc_is_refused(self):
        with self.assertRaisesRegex(SystemExit, 'Ubuntu 24.04'):
            probe.check_glibc('glibc 2.35')

    def test_ubuntu_2404_glibc_is_accepted(self):
        self.assertEqual(probe.check_glibc('glibc 2.39'), 'glibc 2.39')

    def test_cuda_thirteen_requires_driver_580(self):
        with self.assertRaisesRegex(SystemExit, '580'):
            probe.check_driver('Driver Version: 550.54.15 CUDA Version: 12.4')
        self.assertEqual(probe.check_driver('Driver Version: 580.178.04 CUDA Version: 13.0'), '580.178.04')


if __name__ == '__main__':
    unittest.main()
