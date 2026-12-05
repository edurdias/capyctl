"""CPU-only worker protocol checks: the real remote.sh supervision, fake stages."""
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent
REMOTE = (HERE / 'remote.sh').read_text()
STAGES = '''
stage_t_ok() { echo fine; }
stage_t_fail() { echo broken; return 7; }
stage_t_selfterm() { kill -TERM "$BASHPID"; sleep 5; }
stage_t_hang() { sleep 300 & child=$!; echo "$child" >"$ROOT/childpid"; python3 "$HERE/session.py" pid-record "$ROOT/child.json" "$child"; : >"$ROOT/started"; wait; }
'''


def function_text(name):
    match = re.search(rf'^{name}\(\) \{{\n.*?^\}}\n', REMOTE, re.S | re.M)
    assert match, name
    return match.group(0)


def alive(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0] != 'Z'
    except FileNotFoundError:
        return False


def ours(identity, mention):
    """Only the process this test recorded, never a reused pid or group 1."""
    pid = identity['pid']
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 1 or pid == os.getpid():
        return False
    try:
        if Path(f'/proc/{pid}').stat().st_uid != os.geteuid():
            return False
        if Path('/proc/sys/kernel/random/boot_id').read_text().strip() != identity['boot']:
            return False
        if Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19] != identity['ticks']:
            return False
        command = Path(f'/proc/{pid}/cmdline').read_bytes().replace(b'\0', b' ').decode(errors='replace')
    except OSError:
        return False
    return mention in command


def kill_group(identity, mention):
    pid = identity['pid']
    try:
        # Only a group our recorded worker leads, never our own or group 1.
        if ours(identity, mention) and os.getpgid(pid) == pid != os.getpgrp():
            os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def until(condition, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if condition():
            return True
        time.sleep(.05)
    return False


class WorkerProtocol(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / 'rental'
        live = self.root / 'live'
        live.mkdir(parents=True)
        for name in ('remote.sh', 'session.py', 'e.sh'):
            shutil.copy(HERE / name, live / name)
        (live / 'ab.sh').write_text(STAGES)
        (live / 'cd.sh').write_text(':\n')
        (self.root / 'settings.env').write_text('RELEASE_VERSION=0.2.1\nUPGRADE_VERSION=0.2.1\n')
        (self.root / 'results').mkdir()
        (self.root / 'session.json').write_text(json.dumps({'release': '0.2.1', 'identity': {}}))
        self.env = {'PATH': os.environ['PATH'], 'HOME': self.tmp.name, 'WORKER_TIMEOUT': '2700'}
        self.addCleanup(self.reap)

    def reap(self):
        worker = self.root / 'worker.json'
        if worker.exists():
            kill_group(json.loads(worker.read_text()), str(self.root))
        child = self.root / 'child.json'
        if child.exists():
            identity = json.loads(child.read_text())
            if ours(identity, 'sleep'):
                try:
                    os.kill(identity['pid'], signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def remote(self, *args, **extra):
        return subprocess.run(['bash', str(self.root / 'live/remote.sh'), *args], env=self.env | extra,
                              capture_output=True, text=True, timeout=60)

    def pend(self, stage):
        (self.root / f'stage-{stage}.pending').write_text(f'{int(time.time())}\n')

    def exit_doc(self, stage):
        return json.loads((self.root / f'results/stage-{stage}-exit.json').read_text())

    def ledger(self):
        path = self.root / 'results/ledger.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def spawn(self, stage, **extra):
        env = self.env | extra | {'HERE': str(self.root / 'live'), 'ROOT': str(self.root), 'EVIDENCE': str(self.root / 'results')}
        env.setdefault('WORKER_KILL_AFTER', '10')
        script = function_text('worker_limit') + function_text('worker_spawn')
        subprocess.run(['bash', '-c', script + '\nworker_spawn "$1"', 'x', stage], env=env, check=True,
                       capture_output=True, timeout=30)

    def test_normal_exit_records_real_status(self):
        for stage, code in (('t-ok', 0), ('t-fail', 7)):
            self.pend(stage)
            self.assertEqual(self.remote('execute', stage).returncode, code)
            status = self.remote('status', stage)
            self.assertEqual((status.returncode, status.stdout.strip()), (0, str(code)))
            doc = self.exit_doc(stage)
            self.assertEqual((doc['exit'], doc['reason'], doc['observed']), (code, 'completed', True))
        self.assertEqual(self.ledger(), [])

    def test_portable_python_without_pidfds_does_not_delay_completion(self):
        portable = self.root / 'portable'
        portable.mkdir()
        (portable / 'sitecustomize.py').write_text("import os\nif hasattr(os, 'pidfd_open'): del os.pidfd_open\n")
        wrapper = portable / 'python3'
        wrapper.write_text(f'#!/bin/sh\nPYTHONPATH="{portable}" exec /usr/bin/python3 "$@"\n')
        wrapper.chmod(0o755)
        self.pend('t-ok')
        self.spawn('t-ok', PATH=str(portable) + os.pathsep + self.env['PATH'], WORKER_TIMEOUT='12')
        self.assertTrue(until(lambda: (self.root / 'results/stage-t-ok-exit.json').exists(), 3),
                        'A completed stage must not wait for its diagnostic watcher deadline')
        self.assertEqual((self.exit_doc('t-ok')['exit'], self.exit_doc('t-ok')['reason']), (0, 'completed'))

    def test_stage_killed_by_signal_is_interrupted_not_a_failure(self):
        self.pend('t-selfterm')
        self.assertEqual(self.remote('execute', 't-selfterm').returncode, 143)
        self.assertEqual(self.remote('status', 't-selfterm').stdout.strip(), '143')
        doc = self.exit_doc('t-selfterm')
        self.assertEqual((doc['reason'], doc['signal'], doc['observed']), ('stage_signal', 'TERM', False))
        self.assertEqual([row['verdict'] for row in self.ledger()], ['invalid'])

    def test_worker_signal_trap_records_status_and_stops_children(self):
        self.pend('t-hang')
        worker = subprocess.Popen(['bash', str(self.root / 'live/remote.sh'), 'execute', 't-hang'], env=self.env,
                                  start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.assertTrue(until(lambda: (self.root / 'started').exists()))
        child = int((self.root / 'childpid').read_text())
        worker.send_signal(signal.SIGTERM)
        self.assertEqual(worker.wait(timeout=30), 143)
        self.assertEqual((self.root / 'stage-t-hang.exit').read_text(), '143\n')
        doc = self.exit_doc('t-hang')
        self.assertEqual((doc['reason'], doc['signal'], doc['observed']), ('interrupted', 'TERM', False))
        self.assertTrue(until(lambda: not alive(child)))
        tree = json.loads((self.root / 'results/stage-t-hang-tree-signal.json').read_text())
        self.assertIn(child, [row['pid'] for row in tree['processes']])
        self.assertEqual(self.ledger()[0]['verdict'], 'invalid')

    def test_deadline_is_recorded_distinct_from_engine_failure(self):
        self.pend('t-hang')
        self.spawn('t-hang', WORKER_TIMEOUT='2')
        self.assertTrue(until((self.root / 'stage-t-hang.exit').exists))
        doc = self.exit_doc('t-hang')
        self.assertEqual((doc['reason'], doc['observed'], doc['exit']), ('deadline', False, 143))
        self.assertTrue((self.root / 'results/stage-t-hang-tree-late.json').exists())
        status = self.remote('status', 't-hang', WORKER_TIMEOUT='2')
        self.assertEqual((status.returncode, status.stdout.strip()), (0, '143'))

    def test_sigkilled_worker_is_lost_125_with_immediate_persistent_evidence(self):
        self.spawn('t-hang')
        self.assertTrue(until((self.root / 'started').exists))
        running = self.remote('status', 't-hang')
        self.assertEqual((running.returncode, running.stdout.strip()), (0, 'running'))
        identity = json.loads((self.root / 'worker.json').read_text())
        pid = identity['pid']
        kill_group(identity, str(self.root))
        self.assertTrue(until(lambda: not alive(pid)))
        for _ in range(2):
            status = self.remote('status', 't-hang')
            self.assertEqual((status.returncode, status.stdout.strip(), status.stderr), (0, '125', ''))
        doc = self.exit_doc('t-hang')
        self.assertEqual((doc['reason'], doc['observed'], doc['exit']), ('worker_lost', False, 125))
        self.assertEqual((self.root / 'stage-t-hang.exit').read_text(), '125\n')
        self.assertEqual([row['verdict'] for row in self.ledger()], ['invalid'])
        self.assertTrue((self.root / 'results/stage-t-hang-tree-lost.json').exists())

    def test_real_exit_is_never_overwritten_by_loss_synthesis(self):
        self.pend('t-ok')
        (self.root / 'stage-t-ok.exit').write_text('3\n')
        self.assertEqual(self.remote('status', 't-ok').stdout.strip(), '3')
        self.assertEqual(self.ledger(), [])
        # A dead worker that published concurrently: the first writer wins.
        self.pend('t-fail')
        self.assertEqual(self.remote('execute', 't-fail').returncode, 7)
        gone = subprocess.Popen(['true'])
        gone.wait()
        (self.root / 'worker.json').write_text(json.dumps({'pid': gone.pid, 'ticks': '0', 'boot': 'x'}))
        self.assertEqual(self.remote('status', 't-fail').stdout.strip(), '7')
        self.assertEqual(self.exit_doc('t-fail')['reason'], 'completed')

    def test_stale_pid_identity_is_not_a_live_worker(self):
        self.pend('t-hang')
        sleeper = subprocess.Popen(['sleep', '60'])
        self.addCleanup(sleeper.wait)
        self.addCleanup(sleeper.kill)
        subprocess.run(['python3', str(self.root / 'live/session.py'), 'pid-record', str(self.root / 'worker.json'),
                        str(sleeper.pid)], check=True)
        self.assertEqual(self.remote('status', 't-hang').stdout.strip(), 'running')
        doc = json.loads((self.root / 'worker.json').read_text())
        for field, value in (('ticks', str(int(doc['ticks']) + 1)), ('boot', 'another-boot')):
            self.root.joinpath('stage-t-hang.exit').unlink(missing_ok=True)
            (self.root / 'worker.json').write_text(json.dumps(doc | {field: value}))
            status = self.remote('status', 't-hang')
            self.assertEqual((status.returncode, status.stdout.strip()), (0, '125'), field)
        self.assertEqual(self.exit_doc('t-hang')['reason'], 'worker_lost')

    def test_per_stage_limits_cover_the_longest_legitimate_stage(self):
        script = function_text('worker_limit') + 'for stage in setup a-old-before b c d; do worker_limit "$stage"; done\n'
        run = lambda **extra: subprocess.run(['bash', '-c', script], env={'PATH': os.environ['PATH'], 'WORKER_TIMEOUT': '2700'} | extra,
                                              capture_output=True, text=True, check=True).stdout.split()
        self.assertEqual(run(), ['2700', '2700', '2700', '4800', '4500'])
        # D polls an installation for 3750 s; the outer cap must not cut it short.
        self.assertGreater(int(run()[4]), 3750)
        self.assertEqual(run(WORKER_TIMEOUT_C='60', WORKER_TIMEOUT_D='70'), ['2700', '2700', '2700', '60', '70'])

    def test_idle_counts_work_but_not_the_drivers_own_collection(self):
        old = time.time() - 4000
        for directory, _, names in os.walk(self.root):
            for name in names:
                os.utime(Path(directory) / name, (old, old))
        (self.root / 'export').mkdir()
        (self.root / 'export/copied.txt').write_text('x')
        (self.root / 'export-cache.json').write_text('{}')
        quiet = int(self.remote('idle').stdout)
        self.assertGreaterEqual(quiet, 3990)
        (self.root / 'results/progress.out').write_text('x')
        busy = int(self.remote('idle').stdout)
        self.assertLess(busy, 60)

    def test_library_ready_checks_real_state_and_distinguishes_checker_errors(self):
        env = self.env | {'ROOT': str(self.root), 'SESSION_ROOT': str(self.root),
                          'EVIDENCE': str(self.root / 'results'), 'BIN': '/bin/false',
                          'HF_HUB_OFFLINE': '1'}
        script = '''
source "$1" library
[[ $BIN == /bin/false && $HF_HUB_OFFLINE == 1 ]] || exit 98
cli() { if [[ $* == *--format* ]]; then cat "$ROOT/status.json"; else echo ready-text; fi; }
sleep() { echo unexpected-sleep >&2; return 99; }
ready deployment checked ready 1
'''
        for value, code in (('{"observed_state":"ready","ready_instances":1}', 0),
                            ('{"observed_state":"failed","ready_instances":0}', 1),
                            ('not-json', 2)):
            with self.subTest(value=value):
                (self.root / 'status.json').write_text(value)
                result = subprocess.run(['bash', '-c', script, 'test', str(self.root / 'live/remote.sh')],
                                        env=env, text=True, capture_output=True, timeout=5)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                self.assertNotIn('unexpected-sleep', result.stderr)
                if code == 2:
                    self.assertIn('Status checker failed', result.stderr)

    def test_stall_keeps_process_tree_and_records_an_invalid_row(self):
        self.pend('t-hang')
        self.spawn('t-hang')
        self.assertTrue(until((self.root / 'started').exists))
        stall = self.remote('stall', 't-hang', '400', '300')
        self.assertEqual(stall.returncode, 0, stall.stderr)
        tree = json.loads((self.root / 'results/stage-t-hang-tree-stall.json').read_text())
        self.assertTrue(tree['root_alive'])
        self.assertIn(int((self.root / 'childpid').read_text()), [row['pid'] for row in tree['processes']])
        row = self.ledger()[-1]
        self.assertEqual(row['verdict'], 'invalid')
        self.assertIn('No progress for 400s', row['reason'])

    def test_supervision_refuses_pids_that_reach_everything(self):
        # Scan only (victims never signals): a root of 0, 1 or below must be refused
        # before any process table is read, so no id above can become a target.
        code = REMOTE.split('worker_py() {', 1)[1].split("<<'PY'\n", 1)[1].split('\ncommand, args = sys.argv', 1)[0]
        namespace = {'__name__': 'worker_scan'}
        exec(compile(code, 'remote.sh', 'exec'), namespace)
        for root in (0, 1, -1, -4242):
            with self.subTest(root=root), self.assertRaisesRegex(SystemExit, 'refusing to supervise'):
                namespace['victims'](root)

    def test_unlaunched_stage_is_an_immediate_error(self):
        status = self.remote('status', 't-hang')
        self.assertEqual(status.returncode, 1)
        self.assertIn('not launched', status.stderr)

    def test_setup_installs_only_the_selected_release_in_continuation_mode(self):
        script = function_text('setup_versions') + 'setup_versions\n'
        def run(**mode):
            return subprocess.run(['bash', '-c', script], env={'PATH': os.environ['PATH'], 'RELEASE_VERSION': '0.2.1'} | mode,
                                  capture_output=True, text=True, check=True).stdout.split()
        self.assertEqual(run(), ['0.1.12', '0.2.0', '0.2.1'])
        self.assertEqual(run(SESSION_MODE='full'), ['0.1.12', '0.2.0', '0.2.1'])
        self.assertEqual(run(SESSION_MODE='continuation-cd'), ['0.2.1'])
        self.assertEqual(run(SESSION_MODE='continuation-d'), [])

    def test_d_only_setup_prepares_tools_without_installing_c_engine_environments(self):
        tools = self.root / 'tools'
        tools.mkdir()
        (self.root / 'assets').mkdir()
        uv = tools / 'uv'
        uv.write_text('''#!/bin/bash
case $1 in
    venv) destination=${@: -1}; mkdir -p "$destination/bin"; ln -s /bin/true "$destination/bin/python3" ;;
    pip) printf '%s\\n' "${@:5}" >"$(dirname "$(dirname "$4")")/installed.txt" ;;
esac
''')
        uv.chmod(0o700)
        installer = self.root / 'envs/installer-tools'
        env = self.env | {'ROOT': str(self.root), 'SESSION_ROOT': str(self.root),
                          'EVIDENCE': str(self.root / 'results'), 'SESSION_MODE': 'continuation-d',
                          'D_ENV': str(installer), 'SG_ENV': str(self.root / 'envs/sglang'),
                          'VLLM_ENV': str(self.root / 'envs/vllm'), 'MODEL_REPO': 'model',
                          'MODEL_REV': 'revision', 'MODEL_PATH': str(self.root / 'model')}
        script = '''
source "$1" library
python3() { :; }
setup_toolkit() { :; }
sha256sum() { :; }
tar() { :; }
nvidia-smi() { :; }
fingerprint() { :; }
record() { echo "$4"; }
stage_setup
'''
        result = subprocess.run(['bash', '-c', script, 'test', str(self.root / 'live/remote.sh')],
                                env=env, text=True, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((installer / 'installed.txt').read_text().strip(), 'huggingface-hub==1.33.0')
        self.assertFalse((self.root / 'envs/sglang').exists())
        self.assertFalse((self.root / 'envs/vllm').exists())
        self.assertIn('no C engine environments', result.stdout)

    def test_init_passes_session_mode_after_existing_arguments(self):
        live = self.root / 'live'
        (live / 'session.py').write_text('import json, sys\nopen(sys.argv[2] + "/argv.json", "a").write(json.dumps(sys.argv[1:]) + "\\n")\n')
        (self.root / 'settings.env').write_text('RELEASE_VERSION=0.2.1\nUPGRADE_VERSION=0.2.1\nWITH_INSTALL=1\nWITH_ADOPT=0\nMAX_SECONDS=99\n')
        for mode, expected in (({}, 'full'), ({'SESSION_MODE': 'continuation-cd'}, 'continuation-cd')):
            (self.root / 'argv.json').unlink(missing_ok=True)
            self.assertEqual(self.remote('init', **mode).returncode, 0)
            first = json.loads((self.root / 'argv.json').read_text().splitlines()[0])
            self.assertEqual(first, ['init', str(self.root), '0.2.1', '1', '99', '0', expected])


if __name__ == '__main__':
    unittest.main()
