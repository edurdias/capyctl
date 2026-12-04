"""Fake-harness checks for the GPU boot campaign; not GPU qualification."""
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('rental_e', HERE / 'e.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class FakeCampaign(module.Campaign):
    mutate_refusal = False
    recovered_by_migration = False
    early_refusal = False

    def policy(self, profile, domains, revision=1, name='fixture-host'):
        state = self.state(profile)
        (state / 'server').mkdir(parents=True, exist_ok=True)
        connection = sqlite3.connect(state / 'server/srv.sqlite3')
        try:
            connection.executescript('''
                CREATE TABLE IF NOT EXISTS host_resource_policies(host_id TEXT,revision INTEGER,policy_json TEXT);
                CREATE TABLE IF NOT EXISTS host_resource_namespaces(host_id TEXT,policy_key TEXT,kind TEXT);
                CREATE TABLE IF NOT EXISTS deployments(id TEXT,name TEXT,revision INTEGER);
                CREATE TABLE IF NOT EXISTS effective_revisions(deployment_id TEXT,revision INTEGER,fingerprint TEXT);
                DELETE FROM host_resource_policies;
                DELETE FROM host_resource_namespaces;
            ''')
            document = {'version': 1, 'host_id': name, 'revision': revision,
                        'context': {'domain_ids': domains},
                        'controls': {'domains': {domain: {'memory': 'device' if domain.startswith('gpu') else 'distinct'} for domain in domains}}}
            connection.execute('INSERT INTO host_resource_policies VALUES(?,?,?)', (name, revision, json.dumps(document)))
            connection.execute('INSERT INTO host_resource_namespaces VALUES(?,?,?)', ('embedded', name, 'embedded'))
            connection.commit()
        finally:
            connection.close()

    def attempt(self, label, profile, mode, want_ready=True):
        self.calls.append(label)
        result = {'label': label, 'profile': profile, 'mode': mode, 'started': True,
                  'ready': True, 'exit': None, 'elapsed': .2, 'injection_verified': True}
        log = ''
        if label == 'e1':
            self.policy(profile, ['gpu0', 'system'])
        elif label == 'e2':
            result.update(ready=False, exit=4, elapsed=.1 if self.early_refusal else 30.2)
            log = 'device_unobserved: nvidia-smi failed. Make nvidia-smi answer and start again; use a new, empty state directory if the card was removed on purpose.'
            if self.mutate_refusal:
                (self.state(profile) / 'unexpected-write').write_text('wrongly touched state')
        elif label == 'e3':
            result['elapsed'] = 10.2
        elif label == 'e5-failing':
            self.policy(profile, ['unified'], name='standalone')
            log = 'warning: nvidia-smi failed; the role is starting with one unified memory domain'
        elif label == 'e5-recovery':
            if self.recovered_by_migration:
                self.policy(profile, ['gpu0', 'system'], revision=2)
                log = "warning: this machine's memory shape changed"
            else:
                result.update(ready=False, exit=2)
                log = 'host_name_changed: restore the previous hostname or use a new state directory'
        (self.evidence / (label + '-role.log')).write_text(log)
        self.save(label + '-attempt', result)
        return result

    def stop(self, result):
        if result['ready']:
            result['stop_exit'] = 0
        return result

    def live(self, profile, label):
        return {'hosts': {'hosts': [{'id': 'embedded'}]}, 'deployments': [], 'host_records': []}


class StageETests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'results').mkdir()
        (self.root / 'session-token').write_text('fake-session')
        (self.root / 'session.json').write_text(json.dumps({
            'release': '0.2.2', 'mode': 'continuation-e', 'session_scope': 'Fake harness only', 'identity': {}}))

    def campaign(self, **settings):
        campaign = FakeCampaign(self.root, Path('/bin/true'))
        campaign.calls = []
        for name, value in settings.items():
            setattr(campaign, name, value)
        campaign.run()
        rows = [line.split('\t', 3) for line in (self.root / 'results/results.tsv').read_text().splitlines()]
        return campaign, {(row[0], row[1]): row for row in rows}

    def test_a_refusal_that_writes_state_fails_but_later_rows_still_run(self):
        campaign, rows = self.campaign(mutate_refusal=True)
        row = rows['E2', 'failed-existing']
        self.assertEqual(row[2], 'fail')
        self.assertIn('state', row[3].lower())
        self.assertIn('e3', campaign.calls)
        self.assertIn('e4', campaign.calls)
        self.assertIn('e5-recovery', campaign.calls)
        self.assertIn(('E6', 'cleanup'), rows)

    def test_the_unchanged_refusal_records_retry_time_and_full_state_proof(self):
        _, rows = self.campaign()
        self.assertEqual(rows['E2', 'failed-existing'][2], 'pass')
        self.assertIn('30.2', rows['E2', 'failed-existing'][3])
        self.assertEqual(json.loads((self.root / 'results/e2-state-before.json').read_text()),
                         json.loads((self.root / 'results/e2-state-after.json').read_text()))
        self.assertEqual(rows['E3', 'transient-existing'][2], 'pass')
        self.assertEqual(rows['E4', 'real-recovery'][2], 'pass')

    def test_immediate_exit_four_is_not_counted_as_a_successful_retry_window(self):
        _, rows = self.campaign(early_refusal=True)
        self.assertEqual(rows['E2', 'failed-existing'][2], 'fail')
        self.assertIn('elapsed', rows['E2', 'failed-existing'][3])

    def test_fresh_fallback_and_both_documented_recovery_outcomes_are_distinguished(self):
        _, rows = self.campaign()
        self.assertEqual(rows['E5', 'fresh-failed'][2], 'pass')
        self.assertIn('host_name_changed', rows['E5', 'fresh-recovery'][3])
        other = self.root / 'other'
        other.mkdir()
        (other / 'results').mkdir()
        (other / 'session-token').write_text('other-fake-session')
        (other / 'session.json').write_text((self.root / 'session.json').read_text())
        campaign = FakeCampaign(other, Path('/bin/true'))
        campaign.calls = []
        campaign.recovered_by_migration = True
        campaign.run()
        row = next(line for line in (other / 'results/results.tsv').read_text().splitlines()
                   if line.startswith('E5\tfresh-recovery\t'))
        self.assertIn('\tpass\t', row)
        self.assertIn('migration', row)

    def test_immutable_store_inspection_does_not_create_journals_or_change_the_tree(self):
        campaign = FakeCampaign(self.root, Path('/bin/true'))
        campaign.policy('primary', ['gpu0', 'system'])
        state = campaign.state('primary')
        before = module.snapshot(state)
        stored = module.read_store(state)
        self.assertEqual(before, module.snapshot(state))
        self.assertEqual(stored['policies'][0]['revision'], 1)
        self.assertEqual(stored['deployments'], [])
        self.assertFalse(list(state.rglob('*-wal')))
        self.assertFalse(list(state.rglob('*-shm')))

    def test_live_wrapper_without_a_role_marker_prevents_state_deletion(self):
        campaign = FakeCampaign(self.root, Path('/bin/true'))
        campaign.policy('primary', ['gpu0', 'system'])
        run = campaign.scope / 'runs/e2'
        run.mkdir()
        module.pid_record(os.getpid(), run / 'wrapper.json')
        with self.assertRaisesRegex(ValueError, 'cleanup not proved'):
            campaign.cleanup()
        self.assertTrue(campaign.state('primary').exists())


    def test_recorded_zero_one_negative_and_self_pids_are_never_signalled(self):
        for pid in (-1, 0, 1, True, os.getpid()):
            with self.subTest(pid=pid), patch.object(module.signal, 'pidfd_send_signal') as kill:
                with self.assertRaises(ValueError):
                    module.stop_recorded(self.root, Path('/bin/true'), {'pid': pid})
                kill.assert_not_called()


if __name__ == '__main__':
    unittest.main()
