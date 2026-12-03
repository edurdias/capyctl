#!/usr/bin/env python3
"""Offline executable-driver tests; never contacts a provider or host."""
import hashlib
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent


class DriverTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.out = self.root / 'out'
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        self.log = self.root / 'calls'
        self.env = dict(os.environ, PATH=f'{self.bin}:{os.environ["PATH"]}', CALLS=str(self.log))
        for name in ('ssh', 'rsync', 'gh', 'shade', 'git'):
            script = self.bin / name
            script.write_text('''#!/usr/bin/env python3
import os, pathlib, sys, time
name = pathlib.Path(sys.argv[0]).name
args = ' '.join(sys.argv[1:])
with open(os.environ['CALLS'], 'a') as f: f.write(name + ' ' + args + '\\n')
if name == 'gh': sys.exit(99)
if name == 'shade': sys.exit(0)
if name == 'git': sys.exit(0)
if name == 'rsync':
    if os.environ.get('FAIL_COPY') and '/export/' in args: sys.exit(1)
    sys.exit(0)
if 'python3 - preflight' in args:
    if os.environ.get('FAIL_IMAGE_PREFLIGHT'):
        print('image preflight: insufficient root-filesystem space', file=sys.stderr)
        sys.exit(1)
    print('{"cuda_toolkit": "session_private_planned"}')
    sys.exit(0)
if 'CS_GNU_LIBC_VERSION' in args and os.environ.get('OLD_GLIBC'): sys.exit(3)
if 'CS_GNU_LIBC_VERSION' in args and os.environ.get('NO_SSH'): sys.exit(255)
if 'test -f' in args and 'session.json' in args: sys.exit(0 if os.environ.get('EXISTING') else 1)
if 'cmp settings.env settings.candidate' in args and os.environ.get('MISMATCH'): sys.exit(1)
if args.endswith(' init') and os.environ.get('FAIL_INIT'): sys.exit(1)
if args.endswith(' next'):
    if os.environ.get('SIGNAL_NEXT'):
        time.sleep(0.5)
    marker = pathlib.Path(os.environ['CALLS'] + '.reboot')
    if os.environ.get('REBOOT_NEXT') and not marker.exists():
        marker.touch()
        print('reboot')
    else: print('done')
if args.endswith(' arm'): print('new')
if args.endswith(' purge'): print('CLEANUP_OK')
''')
            script.chmod(0o700)
        self.local = self.root / 'local'
        self.release(self.local, '0.2.1')
        for version in ('0.1.12', '0.2.0'):
            self.release(self.out / 'assets' / version, version)
        uv = self.out / 'assets' / 'uv-x86_64-unknown-linux-gnu.tar.gz'
        uv.write_bytes(b'uv')
        uv.with_name(uv.name + '.sha256').write_text(self.checksum(uv))
        sleep = self.bin / 'sleep'
        sleep.write_text('#!/bin/sh\nexit 0\n')
        sleep.chmod(0o700)

    @staticmethod
    def checksum(path):
        return hashlib.sha256(path.read_bytes()).hexdigest() + '  ' + path.name + '\n'

    def release(self, directory, version):
        directory.mkdir(parents=True)
        installer = directory / 'install.sh'
        installer.write_text('#!/bin/sh\nexit 0\n')
        archive = directory / f'capyctl-{version}-linux-x86_64.tar.gz'
        archive.write_bytes(b'archive')
        archive.with_name(archive.name + '.sha256').write_text(self.checksum(archive))
        (directory / 'SHA256SUMS').write_text(self.checksum(installer) + self.checksum(archive))

    def run_driver(self, *extra, **environment):
        return subprocess.run(['bash', str(HERE / 'run.sh'), '--ssh', 'fake-host', '--out', str(self.out),
                               '--owner-confirmed', '--persistent-reboot', '--local-assets', str(self.local),
                               *extra], env=dict(self.env, **environment), capture_output=True, text=True, timeout=12)

    def calls(self):
        return self.log.read_text() if self.log.exists() else ''

    def test_local_selected_release_and_success_cleanup(self):
        result = self.run_driver()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.calls()
        self.assertNotIn('gh ', calls)
        self.assertTrue((self.out / 'assets/0.2.1/install.sh').exists())
        self.assertLess(calls.index('python3 - preflight'), calls.index('mkdir -m'))
        self.assertIn(str(HERE / 'reboot.py'), calls)
        self.assertLess(calls.index(' quiesce'), calls.rindex(' export'))
        self.assertLess(calls.rindex('/export/'), calls.index(' purge'))
        self.assertIn('UPGRADE_VERSION=0.2.1', (self.out / 'settings.env').read_text())

    def test_term_quiesces_collects_and_purges(self):
        command = ['bash', str(HERE / 'run.sh'), '--ssh', 'fake-host', '--out', str(self.out),
                   '--owner-confirmed', '--persistent-reboot', '--local-assets', str(self.local)]
        with subprocess.Popen(command, env=dict(self.env, SIGNAL_NEXT='1'),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                              start_new_session=True) as process:
            deadline = time.monotonic() + 8
            while ' next' not in self.calls() and process.poll() is None and time.monotonic() < deadline:
                time.sleep(0.01)
            os.killpg(process.pid, signal.SIGTERM)
            stdout, stderr = process.communicate(timeout=5)
            result = subprocess.CompletedProcess(command, process.returncode, stdout, stderr)
        self.assertEqual(result.returncode, 143, result.stdout + result.stderr)
        self.assertIn(' quiesce', self.calls())
        self.assertIn(' purge', self.calls())
        self.assertNotIn('BrokenPipeError', result.stdout + result.stderr)

    def test_failed_final_copy_retains_root(self):
        result = self.run_driver(FAIL_COPY='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(' quiesce', self.calls())
        self.assertNotIn(' purge', self.calls())

    def test_dry_shade_never_contacts_any_service(self):
        result = self.run_driver('--dry-run', '--reboot-mode', 'shade', '--instance',
                                 '00000000-0000-0000-0000-000000000001')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), '')

    def test_dry_run_rejects_corrupt_assets(self):
        (self.local / 'install.sh').write_text('corrupt')
        result = self.run_driver('--dry-run')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.calls(), '')

    def test_missing_local_assets_fail_before_contact(self):
        result = self.run_driver('--local-assets', str(self.root / 'missing'), '--dry-run')
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(result.stderr)
        self.assertEqual(self.calls(), '')

    def test_shade_restart_after_arm_and_copy(self):
        result = self.run_driver('--reboot-mode', 'shade', '--instance',
                                 '00000000-0000-0000-0000-000000000001', REBOOT_NEXT='1')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.calls()
        self.assertEqual(calls.count('shade instances restart '), 1)
        self.assertLess(calls.index(' arm'), calls.index('/export/'))
        self.assertLess(calls.index('/export/'), calls.index('shade instances restart '))
        self.assertNotIn('00000000-0000-0000-0000-000000000001',
                         (self.out / 'settings.env').read_text())

    def test_failed_reboot_copy_prevents_api_restart(self):
        result = self.run_driver('--reboot-mode', 'shade', '--instance',
                                 '00000000-0000-0000-0000-000000000001',
                                 REBOOT_NEXT='1', FAIL_COPY='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('shade ', self.calls())

    def test_bootstrap_failure_removes_owned_root_without_purge(self):
        result = self.run_driver(FAIL_INIT='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('rm -rf --', self.calls())
        self.assertNotIn(' purge', self.calls())

    def test_existing_settings_mismatch_does_not_own_remote_root(self):
        result = self.run_driver(EXISTING='1', MISMATCH='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn(' quiesce', self.calls())
        self.assertNotIn(' purge', self.calls())
        self.assertNotIn('rm -rf --', self.calls())

    def test_unreachable_machine_is_not_reported_as_an_old_libc(self):
        result = self.run_driver(NO_SSH='1')
        self.assertNotEqual(result.returncode, 0)
        output = result.stdout + result.stderr
        self.assertIn('No SSH connection', output)
        self.assertNotIn('glibc 2.39 or newer required', output)
        ssh_calls = [line for line in self.calls().splitlines() if line.startswith('ssh ')]
        self.assertEqual(len(ssh_calls), 60)
        self.assertNotIn('rsync ', self.calls())

    def test_old_glibc_rejected_before_remote_inspection_or_mutation(self):
        result = self.run_driver(EXISTING='1', OLD_GLIBC='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('glibc 2.39 or newer required', result.stdout + result.stderr)
        ssh_calls = [line for line in self.calls().splitlines() if line.startswith('ssh ')]
        self.assertEqual(len(ssh_calls), 1)
        self.assertIn('CS_GNU_LIBC_VERSION', ssh_calls[0])
        self.assertNotIn('rsync ', self.calls())
        self.assertNotIn(' quiesce', self.calls())
        self.assertNotIn(' purge', self.calls())

    def test_probe_only_checks_image_without_downloading_or_installing(self):
        result = self.run_driver('--probe-only', '--out', str(self.root / 'probe'),
                                 '--local-assets', str(self.root / 'does-not-exist'))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.calls()
        self.assertIn('python3 - preflight', calls)
        for forbidden in ('gh ', 'rsync ', 'mkdir -m', ' init', ' launch', ' quiesce', ' purge'):
            self.assertNotIn(forbidden, calls)
        self.assertTrue((self.root / 'probe/image-preflight.json').exists())

    def test_probe_only_dry_run_never_connects(self):
        result = self.run_driver('--probe-only', '--dry-run')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.calls(), '')

    def test_probe_only_does_not_need_reboot_permission(self):
        result = subprocess.run(
            ['bash', str(HERE / 'run.sh'), '--ssh', 'fake-host', '--out', str(self.out),
             '--owner-confirmed', '--probe-only'], env=self.env, capture_output=True,
            text=True, timeout=12)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_image_preflight_failure_does_not_own_or_create_remote_root(self):
        result = self.run_driver(FAIL_IMAGE_PREFLIGHT='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('insufficient root-filesystem space', result.stdout + result.stderr)
        for forbidden in ('rsync ', 'mkdir -m', ' init', ' quiesce', ' purge', 'rm -rf --'):
            self.assertNotIn(forbidden, self.calls())

if __name__ == '__main__':
    unittest.main()
