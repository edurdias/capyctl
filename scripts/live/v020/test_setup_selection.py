"""CPU setup dependency tests; not native qualification."""
import unittest
from setup_selection import dependencies
from lmcache_builds import selected_builds


class SetupSelectionTests(unittest.TestCase):

    def test_stale_qualification_patches_are_not_built_or_installed(self):
        for unified in (False, True):
            for row in ('LC12', 'LC18'):
                with self.subTest(row=row, unified=unified):
                    self.assertEqual(dependencies(row, unified=unified), set())
                    self.assertEqual(selected_builds(row, unified), [])

    # T21/T41/T45: stable main arms do not replace historical regression pins.
    def test_engine_selection_does_not_install_unrelated_dependencies(self):
        self.assertEqual(dependencies('P3-vllm033'), {'VLLM_033', 'MODEL_CHAT'})
        self.assertEqual(dependencies('P3-vllm034'), {'VLLM_034', 'MODEL_CHAT'})
        self.assertEqual(dependencies('P3-vllm035'), {'VLLM_035', 'MODEL_CHAT'})
        self.assertEqual(dependencies('P3-sglang100'), {'SGLANG_100', 'MODEL_CHAT'})
        self.assertEqual(dependencies('P3-decisions-sglang100'), {'SGLANG_100', 'MODEL_CLEF'})
        self.assertEqual(dependencies('P3-llamacpp110'), {'LLAMACPP', 'MODEL_CHAT_GGUF'})
        self.assertEqual(dependencies('P3-tensorfold137'), {'TENSORFOLD_137', 'MODEL_TENSORFOLD'})
        self.assertNotIn('LMCACHE', dependencies('EM6'))
        self.assertIn('EM6_VLLM', dependencies('EM6'))
        self.assertIn('VLLM_034', dependencies('EM1'))
        self.assertIn('VLLM_034_TRACING', dependencies('OT3'))

    def test_preservation_rows_never_install_incompatible_tuple(self):
        for row in ('LC13', 'LC14', 'LC15', 'LC16'):
            for unified in (False, True):
                with self.subTest(row=row, unified=unified):
                    needed = dependencies(row + ('U' if unified else ''), unified=unified)
                    self.assertEqual(needed, {'VLLM_033', 'LMCACHE', 'SGLANG_0523',
                                              'LMCACHE_SGLANG', 'MODEL_CHAT'})
                    self.assertNotIn('KEYSTONE_LC18', needed)
                    self.assertNotIn('LMCACHE_VLLM_034', needed)
                    self.assertNotIn('VLLM_034', needed)

    def test_full_discrete_catalog_does_not_install_incompatible_cache(self):
        needed = dependencies()
        self.assertNotIn('KEYSTONE_LC12', needed)
        self.assertIn('VLLM_034', needed)
        self.assertNotIn('LMCACHE_VLLM_034', needed)

    def test_exact_tensorfold_rows_keep_their_environments(self):
        for row in ('TF1', 'TF11'):
            needed = dependencies(row, unified=True)
            self.assertTrue({'TENSORFOLD_100', 'TENSORFOLD_066'} <= needed)
        self.assertIn('TENSORFOLD_115', dependencies('TF11', unified=True))
        self.assertEqual(dependencies('TF4', unified=True) & {
            'TENSORFOLD_100', 'TENSORFOLD_115', 'TENSORFOLD_137'}, {'TENSORFOLD_100'})
        for row in ('TF2','TF3'):
            self.assertTrue({'TENSORFOLD_100','TENSORFOLD_137'} <= dependencies(row))

    # T45 / ADR0034: even supplied old-override copies fail before a write.
    def test_incompatible_cache_provisioning_refuses_before_install_or_freeze(self):
        import subprocess
        from pathlib import Path
        setup=Path(__file__).with_name('setup.sh')
        script=r'''
set -euo pipefail
source "$1"
declare -A V020_OVERRIDES=([LMCACHE_VLLM_034]=1)
LMCACHE_VLLM_034=fixture
VLLM_034=fixture
v020_freeze() { exit 99; }
v020_venv() { exit 99; }
v020_install_lmcache LMCACHE_VLLM_034 VLLM_034 vllm
'''
        result=subprocess.run(['bash','-c',script,'fixture',str(setup)],
                              capture_output=True,text=True)
        self.assertEqual(result.returncode,1)
        self.assertIn('November 12 override superseded',result.stderr)

    def test_other_cache_rows_do_not_install_preserving_vllm(self):
        for row in ('LC17', 'LC18'):
            self.assertNotIn('LMCACHE_VLLM_034', dependencies(row))

    def test_skipped_selection_never_bootstraps_tools(self):
        import subprocess
        import tempfile
        from pathlib import Path
        setup = Path(__file__).with_name('setup.sh')
        script = '''
source "$1"
export HOME=$2 V020=$2/session BIN=$2/session/bin EVIDENCE=$2/session/evidence
ONLY=$3
mkdir -p "$V020"
uname() { printf 'x86_64\\n'; }
v020_setup_tools() { exit 99; }
setup
'''
        for selection in ('LC12', 'LC18'):
            with self.subTest(selection=selection), tempfile.TemporaryDirectory() as root:
                result = subprocess.run(['bash', '-c', script, 'setup', str(setup), root, selection],
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertFalse((Path(root) / 'session/tools').exists())
