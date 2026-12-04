import contextlib
import io
import json
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import probe


class ToolkitTests(unittest.TestCase):
    def test_absent_nvcc_plans_private(self):
        with patch.object(probe.shutil, 'which', return_value=None), patch.object(Path, 'is_file', return_value=False):
            self.assertEqual(probe.toolkit_plan('/private')['cuda_home'], '/private/cuda')

    def test_system_cuda13_kept(self):
        with patch.object(probe.subprocess, 'check_output', return_value='release 13.0, V13.0.88'):
            self.assertEqual(probe.toolkit_plan('/private', '/usr/bin/nvcc')['source'], 'system')

    def test_old_cuda_uses_private(self):
        with patch.object(probe.subprocess, 'check_output', return_value='release 12.8'):
            self.assertEqual(probe.toolkit_plan('/private', '/usr/bin/nvcc')['source'], 'private')

    def test_newer_cuda_does_not_emit_ptx_beyond_the_cuda13_driver(self):
        with patch.object(probe.subprocess, 'check_output', return_value='release 13.5, V13.5.37'):
            self.assertEqual(probe.toolkit_plan('/private', '/usr/bin/nvcc')['source'], 'private')

    def test_scratch_refused(self):
        with self.assertRaisesRegex(SystemExit, '/scratch'):
            probe.check_storage('/scratch/private', '/tmp')

    def test_low_free_space_refused(self):
        with patch.object(probe.shutil, 'disk_usage', return_value=SimpleNamespace(free=119 * 1024**3)):
            with self.assertRaisesRegex(SystemExit, '120 GiB'):
                probe.check_storage('/not-created-session', '/')

    def test_image_without_ensurepip_uv_or_userns_accepted(self):
        def output(command, **kwargs):
            if command[-1] == '--version':
                return command[0] + ' 13.3.0'
            if command == ['nvidia-smi']:
                return 'Driver Version: 580.178.04 CUDA Version: 13.0'
            if '--query-gpu=memory.total,memory.used,utilization.gpu' in command:
                return '81559, 0, 0\n'
            if '--query-compute-apps=pid' in command:
                return ''
            raise AssertionError(command)
        def run(command, **kwargs):
            return SimpleNamespace(returncode=1 if command[0] == 'unshare' else 0)
        with patch.object(probe.shutil, 'which', side_effect=lambda name: None if name in ('nvcc', 'uv', 'bwrap', 'newuidmap') else '/usr/bin/' + name), \
             patch.object(probe.os, 'confstr', return_value='glibc 2.39'), \
             patch.object(probe.platform, 'machine', return_value='x86_64'), \
             patch.object(probe.subprocess, 'check_output', side_effect=output), \
             patch.object(probe.subprocess, 'run', side_effect=run), \
             patch.object(probe, 'check_storage', return_value={'free_gib': 447, 'uuid': 'test'}), \
             patch.object(probe.importlib.util, 'find_spec', return_value=None), \
             patch.object(Path, 'is_file', return_value=False), contextlib.redirect_stdout(io.StringIO()) as stream:
            probe.preflight('/tmp/private')
        facts = json.loads(stream.getvalue())
        self.assertEqual(facts['toolkit']['source'], 'private')
        self.assertFalse(facts['system_ensurepip'])
        self.assertTrue(facts['sudo_netns_drop'])
        self.assertIn('bwrap missing', facts['optional_d_blockers'])

    def test_wheel_tree_exposes_cccl_and_library_aliases(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            payloads = ['bin/nvcc', 'include/cuda.h', 'include/cuda_runtime.h',
                        'include/curand_kernel.h', 'include/cccl/cub/cub.cuh',
                        'lib/libcudart.so.13', 'lib/libcublas.so.13',
                        'nvvm/libdevice/libdevice.10.bc']
            entries = []
            for name in payloads:
                entry = Path('nvidia/cu13') / name
                path = base / 'wheel' / entry
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('payload')
                entries.append(entry)
            dist = SimpleNamespace(metadata={'Name': 'nvidia-cuda-test'}, files=entries,
                                   locate_file=lambda entry: base / 'wheel' / entry)
            with patch.object(probe.importlib.metadata, 'distributions', return_value=[dist]):
                probe.assemble_toolkit(base / 'cuda')
                probe.assemble_toolkit(base / 'cuda')
            self.assertTrue((base / 'cuda/include/cub/cub.cuh').is_file())
            self.assertTrue((base / 'cuda/lib64/libcudart.so').is_file())


if __name__ == '__main__':
    unittest.main()
