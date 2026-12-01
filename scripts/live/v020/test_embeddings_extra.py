"""T47/T17: CPU protocol tests only, never native-engine qualification."""
import asyncio
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

import em6_observer
import v020
from rows import embeddings_extra as em


def require(condition, reason):
    if not condition:
        raise AssertionError(reason)


def varint(value):
    result = bytearray()
    while value > 127:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def field(number, value):
    return varint(number*8+2)+varint(len(value))+value


class EmbeddingProtocolTests(unittest.TestCase):
    def test_t47_em9_waits_for_latest_same_launch_sample(self):
        valid = dict(last_step_id='current', stop_operation_id=None)
        ctx = SimpleNamespace(assertion=require, remaining=lambda: 60,
                              sql=mock.Mock(side_effect=[[], [dict(valid, last_step_id='old')], [valid]]))
        with mock.patch.object(em, 'latest_park', return_value=[
                dict(id='current', state='completed', evidence=dict(milestones=['memory_released']))]), \
             mock.patch.object(em.time, 'sleep'), \
             mock.patch.object(em, 'process_memory', side_effect=RuntimeError('sample accepted')):
            with self.assertRaisesRegex(RuntimeError, 'sample accepted'):
                em.parked_proof(ctx, 'embed', 'vllm033', 'server')
        self.assertEqual(ctx.sql.call_count, 3)

    def test_t47_em7_reads_stored_policy_for_both_memory_topologies(self):
        for memory, domain in [('device', 'host/gpu0'), ('unified', 'host/system'),
                               ('unified', 'host/domain/unified')]:
            policy = dict(context=dict(device_domains={'host/device/gpu0': domain}),
                          controls=dict(domains={domain: dict(memory=memory, managed_limit=60)}))
            ctx = SimpleNamespace(sql=lambda _: [dict(policy_json=json.dumps(policy))])
            self.assertEqual(em.policy_limit(ctx), 60)
            records = [dict(name='embed', footprint_json=json.dumps(dict(
                phase='ready', allocations=[[domain, 55, 0]])))]
            self.assertEqual(em.device_charge(records, 'embed', memory == 'unified'), (domain, 55))

    def test_t47_em5_uses_supported_deadline(self):
        ctx = SimpleNamespace(deploy=mock.Mock(), save=mock.Mock())
        with mock.patch.object(em, 'EMBEDDING_ENGINES', ['vllm033']), \
             mock.patch.object(em, 'isolated_role'), mock.patch.object(em, 'cut_batch'), \
             mock.patch.object(em, 'stopped'):
            em.em5(ctx, {})
        self.assertEqual(ctx.deploy.call_args.kwargs['extra']['request_deadline'], '30s')

    def test_catalog_replaces_skips_without_duplicates(self):
        catalog = v020.rows()
        for key in ('EM3', 'EM5', 'EM6', 'EM7', 'EM9'):
            matching = [row for row in catalog if row['id'] == key]
            self.assertEqual(len(matching), 1)
            self.assertEqual(matching[0]['module'], 'embeddings_extra')
            self.assertTrue(matching[0]['measurement'])
            self.assertGreater(matching[0]['budget'], 1)
            self.assertNotIn('not implemented', matching[0]['criteria'])

    def test_em3_pins_a_hundred_distinct_sentences(self):
        sentences = json.loads(em.FIXTURE.read_text())
        self.assertEqual(len(sentences), 100)
        self.assertEqual(len(set(sentences)), 100)
        self.assertTrue(all(isinstance(item, str) and item.strip() for item in sentences))

    def test_relative_tolerance_has_margin_and_qualification_ceiling(self):
        same = em.similarity([.6, .8], [.6, .8])
        self.assertAlmostEqual(same['relative_distance'], 0)
        self.assertAlmostEqual(same['cosine'], 1)
        shifted = em.similarity([.6, .8], [.619, .8])
        self.assertAlmostEqual(shifted['relative_distance'], .019)
        result = em.tolerance([same, shifted])
        self.assertAlmostEqual(result['margin'], .0019)
        self.assertGreater(result['measured_tolerance'], result['qualification_ceiling'])
        self.assertAlmostEqual(em.tolerance([same])['measured_tolerance'], .001)

    def test_similarity_rejects_dimension_and_nonfinite_changes(self):
        for observed in ([], [1, 2, 3], [float('nan'), 1], [0, 0]):
            with self.assertRaises(AssertionError):
                em.similarity([.6, .8], observed)

    def test_em3_exercises_exact_lifecycle_and_concurrent_batch_protocol(self):
        counts = {}
        launches = []
        def deploy(name, engine, **kwargs):
            launches.append((name, engine, kwargs))
        def request(name, **kwargs):
            inputs = kwargs['body']['input']
            count = len(inputs) if isinstance(inputs, list) else 1
            counts.setdefault(name, []).append(count)
            return dict(status=200, body=dict(model=name, data=[dict(index=i, embedding=[.6, .8]) for i in range(count)]))
        ctx = SimpleNamespace(deploy=deploy, request=request, remaining=lambda: 60,
                              assertion=require, save=lambda *args: None, lifecycle=lambda *args: None)
        with mock.patch.object(em, 'reference', return_value=dict(vector=[.6, .8], tolerance=.02)), \
             mock.patch.object(em, 'passing_canary', return_value={'passed': True}), \
             mock.patch.object(em, 'stopped'):
            evidence = {}
            em.em3(ctx, evidence)
        self.assertEqual(len(launches), 3)
        for name, engine, _ in launches:
            self.assertEqual(counts[name].count(1), 40 if engine.startswith('llama') else 60)
            self.assertEqual(counts[name].count(64), 20)
            self.assertEqual(counts[name].count(100), 1)
        self.assertEqual(len(evidence['cross_engine']), 3)
        self.assertTrue(all(len(pair['observations']) == 100 for pair in evidence['cross_engine'].values()))

    def test_protobuf_decodes_only_residency_fields_and_refuses_truncation(self):
        message = field(10, field(1, b'parked')+field(4, b'saver_mapped_after.0'))
        outer = list(em.protobuf_fields(message))
        self.assertEqual(outer[0][0], 10)
        self.assertEqual(list(em.protobuf_fields(outer[0][1])), [(1, b'parked'), (4, b'saver_mapped_after.0')])
        for data in (b'\x80', b'\x52\x08abc', b'\x00', b'\x0b'):
            with self.assertRaises(ValueError):
                list(em.protobuf_fields(data))

    def test_em9_reads_actual_host_journal_saver_counts(self):
        with tempfile.TemporaryDirectory() as root:
            state = Path(root)
            journal = state/'host/state/journal'
            journal.mkdir(parents=True)
            data = field(10, field(1, b'parked')+field(4, b'memory_released')+
                         field(4, b'saver_mapped_before.8000')+field(4, b'saver_mapped_after.0'))
            with closing(sqlite3.connect(journal/'commands.sqlite')) as db, db:
                db.executescript('CREATE TABLE commands(sequence INTEGER,command_id TEXT,deployment TEXT);'
                                 'CREATE TABLE native_results(command_id TEXT,result BLOB);')
                db.execute('INSERT INTO commands VALUES(1,?,?)', ('park-command', 'deployment'))
                db.execute('INSERT INTO native_results VALUES(?,?)', ('park-command', data))
            ctx = SimpleNamespace(status=lambda *args: dict(id='deployment'),
                                  role=lambda *args: dict(state=state), assertion=require)
            result = em.host_saver_evidence(ctx, 'model', 'enrolled')
            self.assertEqual(result['before_mapped_bytes'], 8000)
            self.assertEqual(result['after_mapped_bytes'], 0)
            self.assertEqual(result['command_id'], 'park-command')

    def test_em7_uses_actual_ready_resource_grants(self):
        records = [dict(name='embed', footprint_json=json.dumps(dict(phase='ready',
                       allocations=[['host/gpu0', 55, 0], ['host/system', 2, 0]])))]
        self.assertEqual(em.device_charge(records, 'embed'), ('host/gpu0', 55))
        records[0]['footprint_json'] = json.dumps(dict(phase='parked', allocations=[['host/gpu0', 1, 0]]))
        with self.assertRaises(AssertionError):
            em.device_charge(records, 'embed')

    def test_em6_does_not_qualify_other_engines_from_vllm_observation(self):
        with mock.patch.object(em, 'em6', side_effect=lambda ctx, evidence: evidence.update(vllm='observed')):
            result = em.run(SimpleNamespace(), dict(id='EM6'))
        self.assertEqual(result['verdict'], 'pass')
        self.assertEqual(result['evidence']['vllm'], 'observed')
        self.assertEqual(result['evidence']['scope'], 'vllm only')
        self.assertIn('-BIS', result['evidence']['unobserved_engines']['sglang'])
        self.assertIn('not an ASGI', result['evidence']['unobserved_engines']['llamacpp'])

    def test_em5_requires_its_own_answer_receipt_and_preserves_connection(self):
        for has_receipt in (True, False):
            with self.subTest(has_receipt=has_receipt):
                connection = mock.Mock()
                active = [dict(id='lease', cancelled_at_ms=None)]
                cancelling = [dict(id='lease', cancelled_at_ms=1000, engine_answered=0)]
                receipt = [dict(kind='request_cancellation_acknowledged',
                                payload_json='lease: settled on its answer')] if has_receipt else []
                ctx = SimpleNamespace(assertion=require, events=mock.Mock(side_effect=[[], receipt]))
                identities = [dict(pid=123)]
                with mock.patch.object(em, 'send_batch', return_value=connection), \
                     mock.patch.object(em, 'live_identities', return_value=identities), \
                     mock.patch.object(em, 'work_gauge', return_value=dict(running=1)), \
                     mock.patch.object(em, 'connection_states', return_value=[dict(inode='socket')]), \
                     mock.patch.object(em, 'leases', side_effect=[active, cancelling, cancelling, []]), \
                     mock.patch.object(em, 'signal_owned') as signals, \
                     mock.patch.object(em, 'wait_for', side_effect=lambda ctx, predicate, *args, **kwargs: predicate()), \
                     mock.patch.object(em.time, 'sleep'):
                    if has_receipt:
                        result = em.cut_batch(ctx, 'embed', 'vllm033', 'hangup', 0)
                        self.assertEqual(result['lease_id'], 'lease')
                        self.assertEqual(result['held_while_engine_stopped'], cancelling)
                        self.assertEqual(result['settlement'], receipt)
                    else:
                        with self.assertRaisesRegex(AssertionError, 'complete-answer settlement receipt'):
                            em.cut_batch(ctx, 'embed', 'vllm033', 'hangup', 0)
                    self.assertEqual([call.args[2] for call in signals.call_args_list],
                                     [em.signal.SIGSTOP, em.signal.SIGCONT])

    def test_em6_observer_preserves_response_and_never_reads_header_values(self):
        class Secret:
            def __str__(self):
                raise AssertionError('header value read')
            def decode(self, *args):
                raise AssertionError('header value decoded')
        sent = []
        records = []
        payload = b'x'*140000
        async def app(scope, receive, send):
            await receive()
            await send(dict(type='http.response.start', status=200, headers=[]))
            await send(dict(type='http.response.body', body=payload, more_body=False))
        async def receive():
            return dict(type='http.request', body=b'fixture', more_body=False)
        async def send(message):
            sent.append(message)
        scope = dict(type='http', path='/v1/embeddings',
                     headers=[(b'authorization', Secret()), (b'content-type', Secret())])
        with mock.patch.object(em6_observer, 'record', side_effect=lambda item: records.append(dict(item))):
            asyncio.run(em6_observer.Observe(app)(scope, receive, send))
        bodies = [item for item in sent if item['type'] == 'http.response.body']
        self.assertEqual(b''.join(item['body'] for item in bodies), payload)
        self.assertTrue(all(len(item['body']) <= 65536 for item in bodies))
        self.assertEqual([item['more_body'] for item in bodies], [True, True, False])
        self.assertEqual(records[0]['header_names'], ['authorization', 'content-type'])
        self.assertEqual(records[-1]['request_bytes'], 7)
        self.assertEqual(records[-1]['response_bytes'], len(payload))
        self.assertNotIn('header_values', json.dumps(records))

    def test_em1_requires_structured_status_and_ready_memory_grants(self):
        from rows import measurements
        import contextlib
        @contextlib.contextmanager
        def sampler(ctx):
            yield [dict(gpu_used_bytes=1, mem_available_bytes=1, router_rss_bytes=1)]
        vector = [.1]*2560
        def embedding(ctx, name, inputs):
            count = len(inputs) if isinstance(inputs, list) else 1
            return dict(status=200, body=dict(model=name,
                data=[dict(index=i, embedding=vector) for i in range(count)]))
        for invalid in (None, 'certification', 'lmcache', 'charge'):
            with self.subTest(invalid=invalid):
                status = dict(api='embeddings', certification='uncertified',
                    instances=[dict(lmcache=dict(state='off', reason='embeddings_unsupported'))])
                footprint = dict(phase='ready', allocations=[['host/gpu0', 55, 0], ['host/system', 0, 0]])
                if invalid == 'certification':
                    status.pop('certification')
                    status['note'] = 'uncertified'
                elif invalid == 'lmcache':
                    status['instances'][0]['lmcache']['reason'] = 'host_off'
                    status['note'] = 'embeddings_unsupported'
                elif invalid == 'charge':
                    footprint['phase'] = 'parked'
                ctx = SimpleNamespace(assertion=require, deploy=mock.Mock(), status=lambda name: status,
                    sql=lambda *args: [dict(owner_id='owner', footprint_json=json.dumps(footprint))],
                    request=lambda name, **kwargs: dict(status=200,
                        body=dict(data=[dict(id=name, capyctl=dict(api='embeddings'))])))
                settings = dict(runner='pooling', embeddings=True, **{'is-embedding': True,
                    'batch-size': '512', 'ubatch-size': '512'})
                with mock.patch.object(measurements, 'sampling', sampler), \
                        mock.patch.object(measurements, 'embedding', embedding), \
                        mock.patch.object(measurements, 'argv_settings', return_value=settings), \
                        mock.patch.object(measurements, 'stopped'):
                    if invalid is None:
                        evidence = {}
                        measurements.em1(ctx, evidence)
                        self.assertEqual(len(evidence), 3)
                    else:
                        with self.assertRaises(AssertionError):
                            measurements.em1(ctx, {})

    def test_isolated_role_keeps_registry_and_defaults_in_private_state(self):
        from rows import measurements
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            state = root/'state/isolated-private'
            process = mock.Mock()
            process.pid = 1234
            record = dict(pid=1234, start_ticks=10, boot_id='test-boot')
            process.poll.return_value = None
            def spawn(argv, **kwargs):
                (state/'identity').mkdir()
                (state/'identity/credentials').touch()
                (root/'private.log').write_text('ready')
                return process
            ctx = SimpleNamespace(root=root, roles={}, registered=set(), deployments=[], model_store=root,
                binary=lambda: Path('capyctl'), remaining=lambda: 30, cleanup=mock.Mock(), assertion=require)
            with mock.patch.dict(em.os.environ, XDG_CONFIG_HOME='original-config', XDG_STATE_HOME='original-state'), \
                    mock.patch('subprocess.Popen', side_effect=spawn) as popen, \
                    mock.patch('session.identity', return_value=record), \
                    mock.patch('session.signal_group', return_value=True) as signal_group, \
                    mock.patch.object(measurements.socket, 'socket') as socket:
                socket.return_value.__enter__.return_value.connect_ex.return_value = 111
                with measurements.isolated_role(ctx, 'private') as info:
                    self.assertEqual(info['state'], state)
                    self.assertEqual(em.os.environ['XDG_CONFIG_HOME'], str(state/'config'))
                    self.assertEqual(em.os.environ['XDG_STATE_HOME'], str(state/'default'))
                    self.assertEqual(popen.call_args.kwargs['env']['XDG_STATE_HOME'], str(state/'default'))
                    argv = popen.call_args.args[0]
                    self.assertEqual(argv[argv.index('--state-dir')+1], str(state))
                    self.assertEqual(argv[argv.index('--output')+1], 'json')
                    self.assertEqual(json.loads((root/'processes.jsonl').read_text()), record)
                self.assertEqual(em.os.environ['XDG_CONFIG_HOME'], 'original-config')
                self.assertEqual(em.os.environ['XDG_STATE_HOME'], 'original-state')
                signal_group.assert_called_once_with(record, em.signal.SIGTERM)

    def test_isolated_role_escalates_only_with_recorded_replacement_identity(self):
        from rows import measurements
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            state = root/'state/isolated-replacement'
            original = mock.Mock(pid=1234)
            replacement = mock.Mock(pid=5678)
            replacement.wait.side_effect = [em.subprocess.TimeoutExpired('controller', 30), None]
            initial = dict(pid=1234, start_ticks=10, boot_id='test-boot')
            current = dict(pid=5678, start_ticks=20, boot_id='test-boot')
            def spawn(argv, **kwargs):
                (state/'identity').mkdir()
                (state/'identity/credentials').touch()
                (root/'replacement.log').write_text('ready')
                return original
            ctx = SimpleNamespace(root=root, roles={}, registered=set(), deployments=[], model_store=root,
                binary=lambda: Path('capyctl'), remaining=lambda: 30, cleanup=mock.Mock(), assertion=require)
            with mock.patch.dict(em.os.environ, XDG_CONFIG_HOME='private-config'), \
                    mock.patch('subprocess.Popen', side_effect=spawn), \
                    mock.patch('session.identity', return_value=initial), \
                    mock.patch('session.signal_group', return_value=True) as signal_group, \
                    mock.patch.object(measurements.socket, 'socket') as socket:
                socket.return_value.__enter__.return_value.connect_ex.return_value = 111
                with measurements.isolated_role(ctx, 'replacement') as info:
                    info['process'] = replacement
                    with (root/'processes.jsonl').open('a') as stream:
                        stream.write(json.dumps(current)+'\n')
                self.assertEqual(signal_group.call_args_list, [
                    mock.call(current, em.signal.SIGTERM), mock.call(current, em.signal.SIGKILL)])
            original.terminate.assert_not_called()
            original.kill.assert_not_called()
            replacement.terminate.assert_not_called()
            replacement.kill.assert_not_called()
            self.assertEqual(ctx.roles, {})

    def test_direct_sglang_records_each_launch_before_requests_and_signals_verified_groups(self):
        from rows import measurements
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            processes = [mock.Mock(pid=pid) for pid in (1234, 5678, 9012)]
            for process in processes:
                process.poll.return_value = None
            captured = [dict(pid=process.pid, start_ticks=index+10, boot_id='test-boot')
                        for index, process in enumerate(processes)]
            ctx = SimpleNamespace(root=root, engines=dict(MODEL_CHAT='model'),
                installation=lambda key: str(root), remaining=lambda: 30, assertion=require)
            response = mock.Mock(status=200)
            response.read.return_value = b'{"usage":{"completion_tokens":10}}'
            connection = mock.Mock()
            connection.getresponse.return_value = response
            def connect(*args, **kwargs):
                self.assertTrue((root/'processes.jsonl').is_file())
                return connection
            with mock.patch('subprocess.Popen', side_effect=processes), \
                    mock.patch('session.identity', side_effect=captured), \
                    mock.patch('session.signal_group', return_value=True) as signal_group, \
                    mock.patch.object(measurements.http.client, 'HTTPConnection', side_effect=connect):
                result = measurements.sglang_levels(ctx)
            self.assertEqual(set(result), {'off', '1', '3'})
            self.assertEqual([json.loads(line) for line in (root/'processes.jsonl').read_text().splitlines()], captured)
            self.assertEqual(signal_group.call_args_list, [mock.call(record, em.signal.SIGTERM) for record in captured])
            for process in processes:
                process.terminate.assert_not_called()
                process.kill.assert_not_called()

    def test_measurement_launches_refuse_missing_process_identity(self):
        from rows import measurements
        for direct in (False, True):
            with self.subTest(direct=direct), tempfile.TemporaryDirectory() as root:
                root = Path(root)
                ctx = SimpleNamespace(root=root, roles={}, registered=set(), deployments=[], model_store=root,
                    binary=lambda: Path('capyctl'), remaining=lambda: 30, assertion=require,
                    engines=dict(MODEL_CHAT='model'), installation=lambda key: str(root))
                with mock.patch.dict(em.os.environ, XDG_CONFIG_HOME='private-config'), \
                        mock.patch('subprocess.Popen', return_value=mock.Mock(pid=1234)), \
                        mock.patch('session.identity', return_value=None), \
                        mock.patch('session.signal_group') as signal_group:
                    with self.assertRaisesRegex(AssertionError, 'process identity unavailable'):
                        if direct:
                            measurements.sglang_levels(ctx)
                        else:
                            with measurements.isolated_role(ctx, 'missing'):
                                self.fail('unidentified controller was admitted')
                self.assertFalse((root/'processes.jsonl').exists())
                signal_group.assert_not_called()

    def test_em8_body_size_matches_context_json(self):
        from rows import measurements
        for name in ('em8-vllm033', 'embedding-\u00e9'):
            for batch, length in ((1, 1), (16, 32), (256, 512)):
                actual = json.dumps(dict(input=[[100]*length for _ in range(batch)], model=name)).encode()
                self.assertEqual(measurements.embedding_body_bytes(name, batch, length), len(actual))
        largest = measurements.embedding_body_bytes('em8-vllm033', 256, 8192)
        self.assertGreater(largest, measurements.HOST_INGRESS_BODY_BYTES)
        self.assertLess(largest, measurements.ENROLLED_ROUTER_BODY_BYTES)

    def test_em8_load_uses_enrolled_host_and_keeps_response_validation(self):
        from rows import measurements
        ctx = SimpleNamespace(assertion=require, request=mock.Mock(return_value=dict(status=200, seconds=.1,
            body=dict(model='embed', data=[dict(index=0, embedding=[.6, .8])]))))
        result = measurements.embedding_load(ctx, 'embed', 1, 32, 4, role='em8-server')
        self.assertEqual(result['verdict'], 'pass')
        self.assertEqual(len(result['seconds']), 12)
        self.assertTrue(all(call.kwargs['role'] == 'em8-server' for call in ctx.request.call_args_list))
        self.assertEqual(ctx.request.call_args.kwargs['body']['input'], [[100]*32])
        ctx.request.return_value['status'] = 400
        with self.assertRaisesRegex(AssertionError, 'embedding request failed'):
            measurements.embedding_load(ctx, 'embed', 1, 32, 1, role='em8-server')

    def em8_fixture(self, root):
        from rows import measurements
        import base64
        import contextlib
        binary = Path(root)/'capyctl'
        binary.write_bytes(b'fixed binary')
        sample = dict(router_rss_bytes=100, gpu_used_bytes=1, mem_available_bytes=1000)
        @contextlib.contextmanager
        def sampling(ctx):
            yield [dict(sample, router_rss_bytes=101)]
        def request(name, **kwargs):
            encoding = kwargs['body']['encoding_format']
            vector = [0.0]*4096 if encoding == 'float' else base64.b64encode(bytes(4096*4)).decode()
            return dict(status=200, body=dict(model=name,
                data=[dict(index=index, embedding=vector) for index in range(2048)]))
        ctx = SimpleNamespace(engines={}, deploy=mock.Mock(), binary=lambda: binary, assertion=require,
            save=mock.Mock(), stop=mock.Mock(), owned=lambda *args: [], sample=lambda: sample,
            request=mock.Mock(side_effect=request), logs=lambda: 'failure diagnostic')
        load = mock.Mock(side_effect=lambda ctx, name, batch, length, clients, role: dict(
            batch=batch, input_tokens=length, clients=clients, role=role, verdict='pass'))
        return ctx, load, sampling

    def test_em8_issue301_blocks_only_large_uploads_on_enrolled_host(self):
        from rows import measurements
        with tempfile.TemporaryDirectory() as root:
            ctx, load, sampler = self.em8_fixture(root)
            with mock.patch.object(measurements, 'embedding_load', load), \
                    mock.patch.object(measurements, 'sampling', sampler):
                result = measurements.run(ctx, dict(id='EM8'))
        self.assertEqual(result['verdict'], 'blocked')
        evidence = result['evidence']
        self.assertIn('issue301', result['reason'])
        self.assertEqual(len(evidence['blocked_cells']), 9)
        self.assertEqual(len(load.call_args_list), 72)
        self.assertEqual(evidence['transport']['role'], 'em8-server')
        for engine in ('vllm033', 'sglang0523', 'llamacpp090'):
            matrix = evidence[engine]['matrix']
            self.assertEqual(len(matrix), 27)
            self.assertEqual(sum(cell['verdict'] == 'pass' for cell in matrix), 24)
            self.assertEqual(evidence[engine]['last_completed_cell'], dict(batch=256, input_tokens=512, clients=16))
        for cell in evidence['blocked_cells']:
            self.assertEqual((cell['batch'], cell['input_tokens']), (256, 8192))
            self.assertEqual(cell['verdict'], 'blocked')
            self.assertEqual(cell['issue'], 301)
            self.assertGreater(cell['request_body_bytes'], cell['host_ingress_body_bound_bytes'])
            self.assertLess(cell['request_body_bytes'], cell['router_body_bound_bytes'])
        self.assertTrue(all(call.kwargs['role'] == 'em8-server' for call in ctx.deploy.call_args_list))
        self.assertTrue(all(call.kwargs['role'] == 'em8-server' for call in load.call_args_list))
        self.assertEqual({call.kwargs['body']['encoding_format'] for call in ctx.request.call_args_list},
                         {'float', 'base64'})
        self.assertTrue(all(call.kwargs['role'] == 'em8-server' for call in ctx.request.call_args_list))
        self.assertEqual(evidence['float']['bound_bytes'], 2048*4096*4)
        self.assertEqual(evidence['base64']['peak_delta_bytes'], 1)
        self.assertEqual(len(evidence['binary_sha256']), 64)

    def test_em8_runnable_failure_overrides_already_blocked_cells(self):
        from rows import measurements
        with tempfile.TemporaryDirectory() as root:
            ctx, load, sampler = self.em8_fixture(root)
            success = load.side_effect
            def fail(ctx, name, *args, **kwargs):
                if name == 'em8-sglang0523':
                    raise AssertionError('runnable transport failed')
                return success(ctx, name, *args, **kwargs)
            load.side_effect = fail
            with mock.patch.object(measurements, 'embedding_load', load), \
                    mock.patch.object(measurements, 'sampling', sampler):
                result = measurements.run(ctx, dict(id='EM8'))
        self.assertEqual(result['verdict'], 'fail')
        self.assertEqual(result['reason'], 'runnable transport failed')
        self.assertEqual(len(result['evidence']['blocked_cells']), 3)

    def test_em8_memory_bound_remains_strict_despite_blocked_uploads(self):
        from rows import measurements
        import contextlib
        @contextlib.contextmanager
        def oversized(ctx):
            yield [dict(router_rss_bytes=100+2048*4096*4, gpu_used_bytes=1, mem_available_bytes=1000)]
        with tempfile.TemporaryDirectory() as root:
            ctx, load, _ = self.em8_fixture(root)
            with mock.patch.object(measurements, 'embedding_load', load), \
                    mock.patch.object(measurements, 'sampling', oversized):
                result = measurements.run(ctx, dict(id='EM8'))
        self.assertEqual(result['verdict'], 'fail')
        self.assertIn('complete decoded answer', result['reason'])

    def test_em8_checkpoints_largest_runnable_cell_before_execution(self):
        from rows import measurements
        snapshots = []
        evidence = {}
        class ReachedCell(Exception):
            pass
        with tempfile.TemporaryDirectory() as root:
            ctx, load, _ = self.em8_fixture(root)
            ctx.save = lambda name, data: snapshots.append(json.loads(json.dumps(data)))
            def stop_at_cell(ctx, name, batch, length, clients, role):
                if (batch, length, clients) == (256, 512, 16):
                    raise ReachedCell
                return dict(batch=batch, input_tokens=length, clients=clients)
            load.side_effect = stop_at_cell
            with mock.patch.object(measurements, 'embedding_load', load):
                with self.assertRaises(ReachedCell):
                    measurements.em8(ctx, evidence)
        self.assertEqual(snapshots[-1]['current_cell'], dict(batch=256, input_tokens=512, clients=16))
        self.assertEqual(snapshots[-1]['last_completed_cell'], dict(batch=256, input_tokens=512, clients=4))

    def test_em9_canary_query_excludes_old_launches_and_other_api_kinds(self):
        with closing(sqlite3.connect(':memory:')) as db:
            db.row_factory = sqlite3.Row
            db.executescript('''
                CREATE TABLE deployments(id TEXT,name TEXT);
                CREATE TABLE wake_canaries(deployment_id TEXT,instance_index INTEGER,generation INTEGER,
                    incarnation TEXT,kind TEXT,mismatch_operation_id TEXT);
                CREATE TABLE runtime_bindings(deployment_id TEXT,instance_index INTEGER,incarnation TEXT,state TEXT);
                CREATE TABLE deployment_instances(deployment_id TEXT,instance_index INTEGER,generation INTEGER);
                CREATE TABLE operations(id TEXT,deployment_id TEXT,kind TEXT);
                CREATE TABLE journal_entries(operation_id TEXT,state TEXT);
                INSERT INTO deployments VALUES('d','embed');
                INSERT INTO deployment_instances VALUES('d',0,2),('d',1,2);
                INSERT INTO runtime_bindings VALUES('d',0,'current','live'),('d',1,'other','live');
                INSERT INTO wake_canaries VALUES('d',0,1,'current','embedding',NULL),
                    ('d',0,2,'current','embedding',NULL),('d',1,2,'other','extraction',NULL);
                INSERT INTO operations VALUES('op','d','restore');
                INSERT INTO journal_entries VALUES('op','restored');
            ''')
            def sql(query, args=(), role=None):
                return [dict(row) for row in db.execute(query, args)]
            ctx = SimpleNamespace(assertion=require, sql=sql)
            result = em.enrolled_canary(ctx, 'embed', 'server')
            self.assertEqual(len(result['reference']), 1)
            self.assertEqual(result['reference'][0]['generation'], 2)
            self.assertEqual(result['reference'][0]['kind'], 'embedding')
            db.execute("UPDATE wake_canaries SET mismatch_operation_id='bad' WHERE generation=2 AND kind='embedding'")
            with self.assertRaisesRegex(AssertionError, 'passing current embedding canary'):
                em.enrolled_canary(ctx, 'embed', 'server')
            db.execute("DELETE FROM wake_canaries WHERE generation=2 AND kind='embedding'")
            with self.assertRaisesRegex(AssertionError, 'passing current embedding canary'):
                em.enrolled_canary(ctx, 'embed', 'server')


if __name__ == '__main__':
    unittest.main()
