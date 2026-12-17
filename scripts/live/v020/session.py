#!/usr/bin/env python3
"""Clean only recorded session processes and paths; never signal by process name."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import sys
import threading
import time


# The runner stages this same helper beside session.py on the session host.
sys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'matrix'))
from signal_owned import live_identity

_OWNERSHIP_LOCK = threading.RLock()
_KEYS = ('pid', 'start_ticks', 'boot_id')


def identity(pid):
    live = live_identity(pid)
    if live is None or live['state'] == 'Z':
        return None
    return dict(pid=pid, start_ticks=live['ticks'],
                boot_id=Path('/proc/sys/kernel/random/boot_id').read_text().strip())


def verified(record):
    """Reuse the matrix proc parser; include an unreaped leader for group cleanup."""
    pid = record['pid']
    if not isinstance(pid, int) or pid <= 1:
        return None
    live = live_identity(pid)
    if (live is None or live['ticks'] != record['start_ticks'] or
            Path('/proc/sys/kernel/random/boot_id').read_text().strip() != record['boot_id']):
        return None
    return live


def matches(record):
    live = verified(record)
    return live is not None and live['state'] != 'Z'


def gpu_pids():
    result = subprocess.run(['nvidia-smi', '--query-compute-apps=pid', '--format=csv,noheader,nounits'],
                            capture_output=True, text=True, timeout=5, check=True)
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    if any(not line.isdigit() or int(line) <= 1 for line in lines):
        raise RuntimeError('GPU compute PID query returned invalid data')
    return {int(line) for line in lines}


def records(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def ledger_records(root):
    """Only run-private managed bindings and host launch journals authorize engines."""
    state = Path(root) / 'state'
    for path in sorted([*state.rglob('*.sqlite3'), *state.rglob('*.sqlite')]):
        with contextlib.closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True, timeout=1)) as db:
            db.execute('PRAGMA query_only=1')
            tables = {row[0] for row in db.execute("SELECT name FROM sqlite_schema WHERE type='table'")}
            if 'runtime_bindings' in tables:
                for (text,) in db.execute("SELECT identities_json FROM runtime_bindings WHERE ownership='managed'"):
                    yield from json.loads(text or '[]')
            if 'group_members' in tables:
                for (text,) in db.execute('SELECT identities_json FROM group_members'):
                    for role, pid, boot, ticks in json.loads(text or '[]'):
                        yield dict(role=role, pid=pid, boot_id=boot, start_ticks=ticks)
            if {'commands', 'processes'} <= tables:
                for pid, boot, ticks in db.execute('SELECT pid,boot,ticks FROM processes'):
                    yield dict(pid=pid, boot_id=boot, start_ticks=ticks)


def group_members(leaders):
    """Capture members only while the independently recorded leader still verifies."""
    groups = {}
    for record in leaders:
        live = verified(record)
        if live and live['pgid'] == record['pid']:
            groups[record['pid']] = record
    if not groups:
        return []
    members = []
    for path in Path('/proc').iterdir():
        if not path.name.isdigit():
            continue
        pid = int(path.name)
        live = live_identity(pid)
        if not live or live['pgid'] not in groups:
            continue
        leader = groups[live['pgid']]
        if live['ticks'] < leader['start_ticks'] or not verified(leader):
            continue
        members.append(dict(pid=pid, start_ticks=live['ticks'], boot_id=leader['boot_id'],
                            pgid=live['pgid']))
    return members


def capture_owned(root):
    """Persist identity-verified groups before a stop/delete can erase the binding."""
    root = Path(root)
    with _OWNERSHIP_LOCK:
        path = root / 'engine-processes.jsonl'
        previous = records(path)
        found = group_members(list(ledger_records(root)))
        known = {tuple(record[key] for key in (*_KEYS, 'pgid')) for record in previous}
        with path.open('a') as stream:
            for record in found:
                key = tuple(record[key] for key in (*_KEYS, 'pgid'))
                if key not in known:
                    stream.write(json.dumps(record) + '\n')
                    previous.append(record)
                    known.add(key)
        return previous


def signal_group(record, signum):
    """A captured live member pins the original group even after its leader exits."""
    live = verified(record)
    pgid = record.get('pgid', record['pid'])
    if live is None or pgid <= 1 or live['pgid'] != pgid or pgid == os.getpgrp():
        return False
    try:
        os.killpg(pgid, signum)
    except ProcessLookupError:
        return False
    return True


def stop_owned(root, roles=True, grace=2):
    """No lifecycle stop is needed: terminate only ledger-verified engine groups."""
    root = Path(root)
    with _OWNERSHIP_LOCK:
        engines = capture_owned(root)
        if roles:
            # Fence launches before the final ledger read: Loading may complete
            # asynchronously after the first engine snapshot.
            _stop_groups(group_members(records(root / 'processes.jsonl')), grace)
            engines = capture_owned(root)
        _stop_groups(engines, grace)


def _stop_groups(owned, grace):
    for signum, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 2)):
        signalled = set()
        for record in reversed(owned):
            pgid = record['pgid']
            if pgid not in signalled and signal_group(record, signum):
                signalled.add(pgid)
        deadline = time.monotonic() + wait
        while any(matches(record) for record in owned) and time.monotonic() < deadline:
            time.sleep(.02)
        if not any(matches(record) for record in owned):
            return
    raise RuntimeError('owned process group did not stop; purge refused')


class SessionSafetyError(BaseException):
    """Safety violations abort the entire session, not just its current row."""


class Guard:
    """Poll even while a row is blocked in an HTTP request, CLI command or sleep."""
    def __init__(self, root, abort, interval=.5):
        self.root, self.abort, self.interval = Path(root), abort, interval
        self.error = None
        self.stopped = threading.Event()
        self.thread = None

    def _sample(self):
        compute = gpu_pids()
        with _OWNERSHIP_LOCK:
            owned = capture_owned(self.root)
            # Harness subprocess groups also cover software launched directly by rows.
            owned += group_members(records(self.root / 'processes.jsonl'))
        groups = set()
        for record in owned:
            live = verified(record)
            if live and live['pgid'] == record['pgid']:
                groups.add(record['pgid'])
        unexpected = []
        for pid in sorted(compute):
            live = live_identity(pid)
            # A PID can exit between the driver query and procfs read. Absence
            # is not an unowned running process; unreadable procfs still fails.
            if live is not None and live['state'] != 'Z' and live['pgid'] not in groups:
                unexpected.append(pid)
        if unexpected:
            raise RuntimeError('GPU compute processes not started by this run: ' +
                               ','.join(map(str, unexpected)))

    def _latch(self, error):
        self.error = SessionSafetyError(str(error))
        path = self.root / 'evidence/session-safety.json'
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(dict(verdict='fail', reason=str(self.error))) + '\n')
        except OSError as failure:
            self.error = SessionSafetyError(str(error) + '; safety evidence write failed: ' + type(failure).__name__)

    def start(self):
        try:
            self._sample()
        except Exception as error:
            self._latch(error)
            self.check()
        self.thread = threading.Thread(target=self._watch, name='session-gpu-guard', daemon=True)
        self.thread.start()
        return self

    def _watch(self):
        while not self.stopped.wait(self.interval):
            try:
                self._sample()
            except Exception as error:
                self._latch(error)
                self.abort(self.error)
                return

    def check(self):
        if self.error is not None:
            raise self.error

    def close(self):
        self.stopped.set()
        if self.thread is not None:
            self.thread.join()


def down(root):
    runner = root / 'runner.json'
    if runner.exists():
        record = json.loads(runner.read_text())
        if record['pid'] != os.getpid() and matches(record):
            os.kill(record['pid'], signal.SIGTERM)
            deadline = time.monotonic() + 180
            while matches(record) and time.monotonic() < deadline:
                time.sleep(1)
            if matches(record):
                raise RuntimeError('runner did not stop; cleanup/purge refused')
    stop_owned(root)
    before = root / 'gpu-before.json'
    if before.exists():
        original = set(json.loads(before.read_text()))
        final = gpu_pids()
        evidence = root / 'evidence/final-gpu-processes.json'
        evidence.parent.mkdir(parents=True, exist_ok=True)
        evidence.write_text(json.dumps(dict(preexisting=sorted(original), final=sorted(final),
                                           no_compute_processes_remain=not final)) + '\n')
        if final:
            raise RuntimeError('GPU processes remain; purge refused')


def release(owner):
    """Issue #463: only the runner releases the marker, after it has collected."""
    marker = Path.home() / 'LIVE-SESSION-IN-USE.txt'
    if owner and marker.exists() and marker.read_text().strip() == owner:
        marker.unlink()


def begin(root):
    """Retain earlier attempts while giving a resumed setup fresh role state."""
    if not (root / 'completion.json').exists():
        return
    down(root)
    archive = root / 'attempts' / str(time.time_ns())
    archive.mkdir(parents=True, mode=0o700)
    evidence = root / 'evidence'
    if evidence.exists():
        evidence.rename(archive / 'evidence')
        evidence.mkdir(mode=0o700)
        for path in (archive / 'evidence').iterdir():
            if path.is_file() and not path.name.startswith(('result-', 'ISSUE', 'LC', 'EM', 'OT', 'TF', 'TR', 'P3-')):
                shutil.copy2(path, evidence / path.name)
    for name in ('state', 'export', 'completion.json', 'refusal.json', 'summary.json', 'summary.txt', 'runner.json',
                 'processes.jsonl', 'engine-processes.jsonl'):
        path = root / name
        if path.exists():
            path.rename(archive / name)
    for path in root.glob('*.log'):
        path.rename(archive / path.name)


def purge(root, owner=None):
    down(root)
    if root.name != 'keystone-v020' or root.parent != Path.home():
        raise RuntimeError('unsafe session root; purge refused')
    paths = root / 'created.txt'
    if paths.exists():
        for text in reversed(paths.read_text().splitlines()):
            path = Path(text)
            if path == root:
                continue
            home = Path.home().resolve()
            if not path.is_absolute() or path == home or home not in path.parents:
                raise RuntimeError('unsafe created path; purge refused')
            if path.is_symlink() or path.is_file():
                path.unlink(missing_ok=True)
            elif path.exists():
                shutil.rmtree(path)
    shutil.rmtree(root, ignore_errors=False)
    release(owner)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['begin', 'down', 'purge', 'release'])
    parser.add_argument('--root', required=True, type=Path)
    parser.add_argument('--owner', default='')
    args = parser.parse_args()
    if args.command == 'down':
        down(args.root)
    elif args.command == 'purge':
        purge(args.root, args.owner)
    elif args.command == 'release':
        release(args.owner)
    else:
        begin(args.root)


if __name__ == '__main__':
    main()
