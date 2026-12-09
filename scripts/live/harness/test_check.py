"""Regression tests for harness diagnostics; no inference role is required."""
import json
from pathlib import Path
import secrets
import stat
import sys
import tempfile
import unittest

import check


class Diagnostics(unittest.TestCase):
    def test_error_and_both_saved_streams_redact_the_delivered_key(self):
        key = secrets.token_hex(16)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            programme = ("import os,sys; k=os.environ['FIXTURE_KEY']; print(k); "
                         "print('Working...\\n401 refused '+k,file=sys.stderr); sys.exit(1)")
            with self.assertRaises(RuntimeError) as failure:
                check.run([sys.executable, '-c', programme], {'FIXTURE_KEY': key}, path,
                          evidence=path/'prompt', secret=key)
            self.assertIn('401 refused [REDACTED]', str(failure.exception))
            self.assertNotIn(key, str(failure.exception))
            for name, expected in [('stdout', '[REDACTED]\n'),
                                   ('stderr', 'Working...\n401 refused [REDACTED]\n'),
                                   ('exit', '1\n')]:
                artifact = path/f'prompt.{name}'
                self.assertEqual(stat.S_IMODE(artifact.stat().st_mode), 0o600)
                self.assertEqual(artifact.read_text(), expected)

    def test_pi_never_counts_a_prompt_or_partial_response_as_the_answer(self):
        def event(role, **fields):
            return json.dumps({'type': 'message_end', 'message': {'role': role, **fields}})
        text = [{'type': 'text', 'text': 'nonce'}]
        prompt = event('user', content=text)
        with self.assertRaisesRegex(ValueError, 'no completed assistant'):
            check.pi_reply(prompt)
        refused = event('assistant', stopReason='error', errorMessage='400 status code', content=text)
        with self.assertRaisesRegex(ValueError, '400 status code'):
            check.pi_reply(prompt+'\n'+refused)
        response = event('assistant', stopReason='stop', content=[{'type': 'thinking', 'thinking': 'private'}, *text])
        self.assertEqual(check.pi_reply(prompt+'\n'+response), 'nonce')

    def test_opencode_reply_requires_stop_and_surfaces_errors(self):
        start = json.dumps({'type': 'step_start', 'part': {'type': 'step-start'}})
        text = json.dumps({'type': 'text', 'part': {'type': 'text', 'text': 'nonce'}})
        stop = json.dumps({'type': 'step_finish', 'part': {'type': 'step-finish', 'reason': 'stop'}})
        with self.assertRaisesRegex(ValueError, 'no completed assistant step'):
            check.opencode_reply(start + '\n' + text)
        err = json.dumps({'type': 'error', 'error': {'name': 'APIError', 'data': {'message': '401 refused'}}})
        with self.assertRaisesRegex(ValueError, '401 refused'):
            check.opencode_reply(start + '\n' + err)
        self.assertEqual(check.opencode_reply('\n'.join([start, text, stop])), 'nonce')


if __name__ == '__main__':
    unittest.main()
