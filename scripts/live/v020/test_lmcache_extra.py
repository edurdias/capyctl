"""LC12/LC17/LC18 CPU protocol tests; these are not native qualification."""
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import lmcache_builds
import v020
from rows import lmcache_extra as extra


class CacheExtraTests(unittest.TestCase):
    def test_lc12_is_unified_only_and_rows_are_unique(self):
        catalog=v020.rows()
        for key in ('LC12','LC17','LC18'):
            self.assertEqual(sum(row['id']==key for row in catalog),1)
        row=next(row for row in catalog if row['id']=='LC12')
        self.assertTrue(row['unified'])
        self.assertIsNotNone(v020.skip_reason(row,False,False))

    def test_lc17_configs_include_occupied_room_cases(self):
        ctx=SimpleNamespace()
        with patch.object(extra,'pool_case',return_value=dict(verdict='pass',reason='',evidence=[])) as case:
            result=extra.sizing(ctx,dict(id='LC17'))
        self.assertEqual(result['verdict'],'pass')
        calls=[call.args[2:] for call in case.call_args_list]
        self.assertEqual(len(calls),7)
        self.assertIn(('raised-cap','24GiB',65536,15,False,None,False,False),calls)
        self.assertIn(('room3','4GiB',32768,3,True,None,False,True),calls)
        self.assertIn(('room0','1GiB',32768,0,False,None,False,True),calls)
        self.assertIn(('stated','24GiB',32768,15,False,'15GiB',False,False),calls)
        # T45 / ADR0034 LC17: rounded display GiB is not a valid byte quantity.
        self.assertIn(('auto32','13067437998B',32768,8,False,None,True,False),calls)
        self.assertIn(('derived-cap','13067437998B',65536,12,True,None,False,False),calls)

    def test_lc17_failure_is_not_masked(self):
        with patch.object(extra,'pool_case',return_value=dict(verdict='fail',reason='missing hit',evidence=[])):
            self.assertEqual(extra.sizing(None,dict(id='LC17'))['verdict'],'fail')

    # T45: startup failures without a binding must retain controller diagnostics.
    def test_extra_failure_retains_sanitized_logs(self):
        ctx=SimpleNamespace(save=Mock(),logs=Mock(return_value='sanitized startup error'))
        with patch.object(extra,'sizing',side_effect=AssertionError('isolated role exited before ready')):
            result=extra.run(ctx,dict(id='LC17'))
        self.assertEqual(result['verdict'],'fail')
        ctx.save.assert_called_once_with('failure-logs',dict(logs='sanitized startup error'))

    # T45 / ADR0034 LC18: off has no server and cannot restart-park.
    def test_lc18_uses_restart_only_and_fifteen_full_hits(self):
        records=[]
        ctx=SimpleNamespace(unified=False)
        p=extra.ExtraProtocol(ctx,dict(id='LC18'),'sglang')
        self.assertEqual(p.residency,'restart_only')
        self.assertEqual(p.transfer,'engine_driven')
        p.deploy=Mock(side_effect=['off','on'])
        p.retire=Mock()
        p.lifecycle=Mock()
        p.memory=Mock(return_value={})
        p.server_check=Mock()
        p.footprint=Mock()
        p.record=Mock()
        def request(name,fixture,label,**kwargs):
            records.append((name,label,kwargs))
            return dict(answer=fixture['answer'])
        p.request=request
        labels=['same']+['new-'+str(i) for i in range(1,15,2)]
        extra.endurance(p,dict(fixtures={label:dict(answer=label) for label in labels}))
        hits=[item for item in records if item[2].get('hit')]
        self.assertEqual(len(hits),15)
        self.assertTrue(all(item[0]=='on' for item in hits))
        self.assertEqual([item[2]['expected'] for item in hits],
                         ['same' if i%2==0 else 'new-'+str(i) for i in range(15)])
        self.assertEqual(p.server_check.call_count,31)
        self.assertEqual(p.lifecycle.call_count,30)
        self.assertTrue(all(call.args[1]=='on' for call in p.lifecycle.call_args_list))
        p.footprint.assert_not_called()

    def test_sglang_uses_its_own_offline_version_fingerprint(self):
        ctx=SimpleNamespace(engines={'LMCACHE':'/engine','MODEL_CHAT':'/model'},save=Mock())
        ctx.command=Mock(return_value=SimpleNamespace(stdout=json.dumps(dict(
            fixtures={},versions={'sglang':'0.5.23','lmcache':'0.5.7','transformers':'5'}))))
        ctx.assertion=lambda condition,reason: self.assertTrue(condition,reason)
        extra.fixtures(ctx,[],'sglang')
        script=ctx.command.call_args.args[0][2]
        self.assertIn("('sglang', 'lmcache', 'transformers')",script)
        self.assertNotIn('("vllm", "lmcache", "transformers")',script)

    def test_historical_build_rows_are_blocked_before_context_access(self):
        for row in ('LC12', 'LC18'):
            with self.subTest(row=row):
                result = extra.run(None, dict(id=row))
                self.assertEqual(result['verdict'], 'blocked')
                self.assertIn('regeneration', result['reason'])
                self.assertTrue(next(item for item in extra.ROWS if item['id'] == row)['blocked'])
                with self.assertRaisesRegex(RuntimeError, 'regeneration'):
                    with extra.qualification_build(None, row):
                        self.fail('historical qualification binary was enabled')

    def test_historical_patch_builds_refuse_before_tools_or_source_writes(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / 'source'
            source.mkdir()
            sentinel = source / 'sentinel'
            sentinel.write_text('unchanged source\n')
            for row in ('lc12', 'lc18'):
                destination = Path(directory) / row
                with self.subTest(row=row), patch('subprocess.run') as run, \
                     patch('shutil.copytree') as copy:
                    with self.assertRaisesRegex(RuntimeError, 'regeneration'):
                        lmcache_builds.prepare(source, destination, extra.HERE / ('lmcache-' + row + '.patch'))
                    run.assert_not_called()
                    copy.assert_not_called()
                    self.assertFalse(destination.exists())
                    self.assertEqual(sentinel.read_text(), 'unchanged source\n')

    def test_direct_build_command_reports_blocker_before_writes(self):
        for row in ('LC12', 'LC18'):
            with self.subTest(row=row), tempfile.TemporaryDirectory() as directory:
                root = Path(directory) / 'not-created'
                with patch('sys.argv', ['lmcache_builds.py', '--source', str(root),
                                       '--root', str(root), '--only', row, '--unified']), \
                     patch('subprocess.run') as run, patch('shutil.copytree') as copy:
                    with self.assertRaisesRegex(SystemExit, 'regeneration'):
                        lmcache_builds.main()
                    run.assert_not_called()
                    copy.assert_not_called()
                    self.assertFalse(root.exists())
                self.assertEqual(lmcache_builds.selected_builds(row, True), [])

    def test_pool_status_reads_only_instance_lmcache_fields(self):
        status = dict(warning='unrelated warning', pool_basis='unrelated basis', instances=[
            dict(lmcache=dict(pool_source='auto', pool_basis='qwen3: 229376 bytes_per_token, 32768 tokens',
                             pool_bytes=8 * extra.GIB, pool_tokens=37449, warning='raise host_kv_limit or set lmcache_pool'))])
        fields = extra.pool_status(status)
        self.assertEqual(fields['pool_source'], ['auto'])
        self.assertEqual(fields['warning'], ['raise host_kv_limit or set lmcache_pool'])
        self.assertEqual(fields['pool_basis'], [status['instances'][0]['lmcache']['pool_basis']])

    def test_finish_cannot_pass_partial_measurement_mode(self):
        ctx=SimpleNamespace(unified=False,functional_only=True,save=Mock())
        p=extra.ExtraProtocol(ctx,dict(id='LC18'),'vllm')
        self.assertEqual(p.finish()['verdict'],'skip')
        p.check(False,'missing GPU charge')
        self.assertEqual(p.finish()['verdict'],'fail')


if __name__=='__main__':
    unittest.main()
