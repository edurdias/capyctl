import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from test_worker import function_text

spec = importlib.util.spec_from_file_location('rental_d', Path(__file__).with_name('d.py'))
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)


class UninstallConsent(unittest.TestCase):
    def test_compact_large_inventory_is_retained_without_a_path_list(self):
        preview = dict(digest='sha256:' + 'a' * 64, inventory_sha256='b' * 64,
                       entry_count=101628, total_bytes=12 * 1024**3,
                       top_level_directories=['venv'], top_level_directory_count=1)
        result = d.summary(preview)
        self.assertEqual(result['entry_count'], 101628)
        self.assertEqual(result['inventory_sha256'], 'b' * 64)
        self.assertNotIn('files', result)

    def test_preview_without_inventory_binding_is_refused(self):
        with self.assertRaisesRegex(ValueError, 'inventory_sha256'):
            d.summary(dict(digest='a' * 64, entry_count=1, total_bytes=0))


class ExportBarrier(unittest.TestCase):
    def test_result_is_copied_before_the_worker_continues(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'results').mkdir()
            (root / 'session.json').write_text(json.dumps({'release': '0.2.1', 'identity': {}}))
            script = function_text('record') + r'''
set -e
session() { /usr/bin/python3 "$HERE/session.py" "$1" "$SESSION_ROOT" "${@:2}"; }
(
  until test -s "$EVIDENCE/ledger.jsonl"; do sleep .02; done
  sleep .3
  test ! -e "$SESSION_ROOT/continued"
  cp "$EVIDENCE/ledger.jsonl" "$SESSION_ROOT/copied.jsonl"
  printf '1\n' >"$SESSION_ROOT/exported-rows"
) &
copy_pid=$!
record D copied pass 'captured before continuation'
touch "$SESSION_ROOT/continued"
wait "$copy_pid"
'''
            env = dict(os.environ, HERE=str(Path(__file__).resolve().parent), SESSION_ROOT=directory,
                       EVIDENCE=str(root / 'results'), REQUIRE_ROW_EXPORT_ACK='1')
            result = subprocess.run(['bash', '-c', script], env=env, capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, 0, result.stderr)
            row = json.loads((root / 'copied.jsonl').read_text())
            self.assertEqual((row['id'], row['part'], row['reason']), ('D', 'copied', 'captured before continuation'))


if __name__ == '__main__':
    unittest.main()
