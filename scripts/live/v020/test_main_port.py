"""Current-main harness contracts; no engine or host operations."""
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import v020
import setup_selection


class MainPortTests(unittest.TestCase):
    def test_holdout_is_catalogued_but_not_release_gate(self):
        catalog = [dict(id=name, priority=1, budget=1, criteria='criterion')
                   for name in ('EM1', 'TR1', 'P3-TENSORRT_LLM_121')]
        records = [dict(id='EM1', verdict='pass', reason='observed')]
        report = v020.aggregate(catalog, records, {row['id'] for row in catalog})
        self.assertTrue(report['qualified'])
        self.assertTrue(report['selected_pass'])
        self.assertEqual(report['release_scope'], ['EM1'])
        self.assertEqual(report['held_out'], ['TR1', 'P3-TENSORRT_LLM_121'])
        self.assertEqual([row['verdict'] for row in report['rows']], ['pass', 'skip', 'skip'])
        self.assertEqual([row['release_scope'] for row in report['rows']], [True, False, False])

    def test_blocked_cell_remains_blocked_even_after_pass(self):
        catalog = [dict(id='EM8', priority=1, budget=1, criteria='criterion')]
        records = [dict(id='EM8', verdict='blocked', reason='issue #301'),
                   dict(id='EM8', verdict='pass', reason='later')]
        report = v020.aggregate(catalog, records, {'EM8'})
        self.assertEqual(report['rows'][0]['verdict'], 'blocked')
        self.assertFalse(report['qualified'])
        self.assertFalse(report['selected_pass'])

    def test_stale_qualification_patches_provision_nothing(self):
        self.assertEqual(setup_selection.dependencies('LC12,LC18', unified=True), set())
        self.assertEqual(setup_selection.dependencies('LC18'), set())

    def test_private_run_overrides_ambient_role_and_source_settings(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ, {
                'CAPYCTL_CONFIG': '/unrelated/config', 'CAPYCTL_STATE_DIR': '/unrelated/state',
                'CAPYCTL_MODEL_SOURCES_PATH': '/unrelated/models', 'CAPYCTL_VLLM_BIN': '/unrelated/engine'}):
            root = Path(directory)
            ctx = v020.Context(root, {})
            self.assertNotIn('CAPYCTL_CONFIG', os.environ)
            self.assertNotIn('CAPYCTL_STATE_DIR', os.environ)
            self.assertNotIn('CAPYCTL_VLLM_BIN', os.environ)
            self.assertEqual(os.environ['XDG_STATE_HOME'], str(root / 'state/default'))
            self.assertEqual(os.environ['XDG_CONFIG_HOME'], str(root / 'state/config'))
            self.assertEqual(os.environ['CAPYCTL_MODEL_SOURCES_PATH'], str(root / 'sources'))
            self.assertEqual(ctx.model_store, root / 'models-local')

    def test_old_binary_json_spelling_is_translated(self):
        with tempfile.TemporaryDirectory() as directory:
            ctx = v020.Context(Path(directory), {})
            info = dict(binary=ctx.binary(old=True), state=Path(directory) / 'state')
            ctx.role = lambda role: info
            calls = []
            ctx.command = lambda argv, **kwargs: calls.append(argv)
            ctx.cli('list', 'hosts', '--json', role='old-server')
            self.assertEqual(calls[0][-2:], ['--output', 'json'])
            self.assertNotIn('--json', calls[0])

    def test_host_sources_path_is_private_even_with_supplied_models(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ):
            root = Path(directory)
            ctx = v020.Context(root, {})
            host = root / 'state/server/host'
            host.mkdir(parents=True)
            config = host / 'host.yaml'
            calls = []
            def command(argv, **kwargs):
                calls.append(argv)
                if argv[1:3] == ['init', 'host']:
                    config.write_text('name: generated\nstate_dir: private\n')
            ctx.roles['server'] = dict(state=host.parent, port=19843)
            ctx.cli = lambda *args, **kwargs: None
            ctx.command = command
            ctx.spawn_host = lambda *args: None
            with mock.patch('v020.time.sleep'):
                ctx.enroll('server')
            self.assertIn('model_sources:\n  path: ' + str(root / 'sources'), config.read_text())


if __name__ == '__main__':
    unittest.main()
