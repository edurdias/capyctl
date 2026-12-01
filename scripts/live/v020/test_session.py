#!/usr/bin/env python3
"""Offline session ownership and cleanup regressions."""
import contextlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import session


class SessionTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def ledger(self, records, ownership='managed'):
        path = self.root / 'state/standalone/server/srv.sqlite3'
        path.parent.mkdir(parents=True, exist_ok=True)
        with contextlib.closing(sqlite3.connect(path)) as db:
            with db:
                db.execute('CREATE TABLE IF NOT EXISTS runtime_bindings (ownership TEXT, identities_json TEXT)')
                db.execute('DELETE FROM runtime_bindings')
                db.execute('INSERT INTO runtime_bindings VALUES (?,?)', (ownership, json.dumps(records)))
        return path

    def child(self, code='import time; time.sleep(60)'):
        process = subprocess.Popen([sys.executable, '-c', code], start_new_session=True,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def reap():
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=3)
        self.addCleanup(reap)
        return process

    def test_unowned_gpu_pid_aborts_including_preexisting_work(self):
        outsider = self.child()
        (self.root / 'gpu-before.json').write_text(json.dumps([outsider.pid]))
        aborts = []
        with mock.patch.object(session, 'gpu_pids', return_value={outsider.pid}):
            guard = session.Guard(self.root, aborts.append)
            with self.assertRaises(session.SessionSafetyError):
                guard.start()
        self.assertIsNone(outsider.poll())

    def test_guard_keeps_watching_while_runner_is_blocked(self):
        outsider = self.child()
        appeared, aborted = threading.Event(), threading.Event()
        def gpu():
            return {outsider.pid} if appeared.is_set() else set()
        with mock.patch.object(session, 'gpu_pids', side_effect=gpu):
            guard = session.Guard(self.root, lambda error: aborted.set(), interval=.01)
            guard.start()
            self.addCleanup(guard.close)
            appeared.set()
            self.assertTrue(aborted.wait(2), 'guard did not interrupt a blocked session')
            with self.assertRaises(session.SessionSafetyError):
                guard.check()
        self.assertIsNone(outsider.poll())

    def test_loading_engine_group_is_owned_and_stopped_without_cli(self):
        engine = self.child()
        self.ledger([dict(session.identity(engine.pid), role='api')])
        with mock.patch.object(session, 'gpu_pids', return_value={engine.pid}):
            guard = session.Guard(self.root, lambda error: None)
            guard.start()
            guard.check()
            guard.close()
        session.stop_owned(self.root, roles=False, grace=.1)
        engine.wait(timeout=3)
        self.assertIsNotNone(engine.returncode)

    def test_stale_identity_and_external_binding_never_signal_outsider(self):
        outsider = self.child()
        record = session.identity(outsider.pid)
        self.ledger([dict(record, start_ticks=record['start_ticks'] + 1)])
        session.stop_owned(self.root, grace=0)
        self.ledger([record], ownership='external')
        session.stop_owned(self.root, grace=0)
        self.assertIsNone(outsider.poll())

    def test_cleanup_keeps_captured_identity_after_binding_disappears(self):
        engine = self.child()
        record = session.identity(engine.pid)
        self.ledger([record])
        session.capture_owned(self.root)
        self.ledger([])
        session.stop_owned(self.root, roles=False, grace=.1)
        engine.wait(timeout=3)

    def test_guard_allows_owned_group_worker_but_not_an_unrelated_group(self):
        engine, outsider = self.child(), self.child()
        self.ledger([session.identity(engine.pid)])
        with mock.patch.object(session, 'gpu_pids', return_value={engine.pid}):
            guard = session.Guard(self.root, lambda error: None)
            guard.start()
            guard.close()
        with mock.patch.object(session, 'gpu_pids', return_value={outsider.pid}):
            with self.assertRaises(session.SessionSafetyError):
                session.Guard(self.root, lambda error: None).start()
        self.assertIsNone(outsider.poll())

    def test_group_signal_refuses_identity_that_is_not_group_leader(self):
        record = session.identity(os.getpid())
        with mock.patch.object(session.os, 'killpg') as kill:
            session.signal_group(record, signal.SIGTERM)
        kill.assert_not_called()

    def test_gpu_query_failure_aborts_instead_of_treating_gpu_as_empty(self):
        with mock.patch.object(session, 'gpu_pids', side_effect=RuntimeError('query failed')):
            with self.assertRaises(session.SessionSafetyError):
                session.Guard(self.root, lambda error: None).start()

    def test_purge_requires_cleanup_before_removing_created_paths(self):
        created = self.root / 'created-file'
        created.write_text('keep')
        (self.root / 'created.txt').write_text(str(created) + '\n')
        with mock.patch.object(session, 'down', side_effect=RuntimeError('GPU remains')):
            with self.assertRaisesRegex(RuntimeError, 'GPU remains'):
                session.purge(self.root)
        self.assertTrue(created.exists())


    def test_pending_host_journal_authorizes_loading_engine(self):
        engine = self.child()
        record = session.identity(engine.pid)
        path = self.root / 'state/host/commands.sqlite'
        path.parent.mkdir(parents=True)
        with contextlib.closing(sqlite3.connect(path)) as db:
            with db:
                db.execute('CREATE TABLE commands (command_id TEXT)')
                db.execute('CREATE TABLE processes (pid INTEGER, boot TEXT, ticks INTEGER)')
                db.execute('INSERT INTO processes VALUES (?,?,?)',
                           (record['pid'], record['boot_id'], record['start_ticks']))
        session.stop_owned(self.root, roles=False, grace=.1)
        engine.wait(timeout=3)

    def test_group_cleanup_escalates_after_leader_exits_without_hitting_outsider(self):
        ready = self.root / 'worker-ready'
        worker_pid = self.root / 'worker-pid'
        worker_code = ('import os,signal,time; from pathlib import Path; '
                       'signal.signal(signal.SIGTERM, signal.SIG_IGN); '
                       f'Path({str(ready)!r}).touch(); time.sleep(60)')
        leader_code = ('import subprocess,sys,time; from pathlib import Path; '
                       f'p=subprocess.Popen([sys.executable,\"-c\",{worker_code!r}]); '
                       f'Path({str(worker_pid)!r}).write_text(str(p.pid)); time.sleep(60)')
        engine, outsider = self.child(leader_code), self.child()
        self.ledger([session.identity(engine.pid)])
        deadline = session.time.monotonic() + 2
        while not ready.exists() and session.time.monotonic() < deadline:
            session.time.sleep(.01)
        self.assertTrue(ready.exists())
        worker = session.identity(int(worker_pid.read_text()))
        self.addCleanup(lambda: os.killpg(engine.pid, signal.SIGKILL)
                        if session.matches(worker) else None)
        with mock.patch.object(session, 'gpu_pids', return_value={worker['pid']}):
            guard = session.Guard(self.root, lambda error: None)
            guard.start()
            guard.close()
        session.stop_owned(self.root, roles=False, grace=.05)
        self.assertFalse(session.matches(worker))
        self.assertIsNone(outsider.poll())

    def test_role_cleanup_collects_engines_launched_during_role_shutdown(self):
        engine = self.child()
        self.ledger([])
        role = self.child()
        (self.root / 'processes.jsonl').write_text(json.dumps(session.identity(role.pid)) + '\n')
        stop = session._stop_groups
        def stop_and_publish(owned, grace):
            stop(owned, grace)
            if engine.poll() is None:
                self.ledger([session.identity(engine.pid)])
        with mock.patch.object(session, '_stop_groups', side_effect=stop_and_publish):
            session.stop_owned(self.root, grace=.05)
        engine.wait(timeout=3)
        role.wait(timeout=3)

    def test_gpu_query_rejects_malformed_output(self):
        result = subprocess.CompletedProcess([], 0, stdout='not a pid\\n', stderr='')
        with mock.patch.object(session.subprocess, 'run', return_value=result):
            with self.assertRaisesRegex(RuntimeError, 'invalid data'):
                session.gpu_pids()

    def test_exited_gpu_pid_does_not_trigger_a_false_session_abort(self):
        with mock.patch.object(session, 'gpu_pids', return_value={2147483647}):
            guard = session.Guard(self.root, lambda error: None)
            guard.start()
            guard.check()
            guard.close()
    def test_begin_preserves_ownership_evidence_when_previous_cleanup_fails(self):
        (self.root / 'completion.json').write_text('{}')
        owned = self.root / 'engine-processes.jsonl'
        owned.write_text('{}\\n')
        with mock.patch.object(session, 'down', side_effect=RuntimeError('owned group remains')):
            with self.assertRaisesRegex(RuntimeError, 'owned group remains'):
                session.begin(self.root)
        self.assertTrue(owned.exists())
        self.assertFalse((self.root / 'attempts').exists())



if __name__ == '__main__':
    unittest.main()
