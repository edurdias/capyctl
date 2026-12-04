#!/usr/bin/env python3
"""Allowlisted inference and environment evidence; no engine-key access."""
import hashlib
import importlib.metadata
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import urllib.request


def fingerprint():
    packages = []
    for dist in sorted(importlib.metadata.distributions(), key=lambda d: d.metadata['Name'].lower()):
        records = {}
        for name in ('METADATA', 'RECORD', 'direct_url.json'):
            value = dist.read_text(name)
            if value is not None:
                records[name] = hashlib.sha256(value.encode()).hexdigest()
        packages.append(dict(name=dist.metadata['Name'], version=dist.version, records=records))
    executable = Path(sys.executable).resolve()
    print(json.dumps(dict(python=platform.python_version(), architecture=platform.machine(),
                          python_sha256=hashlib.sha256(executable.read_bytes()).hexdigest(),
                          packages=packages), indent=2, sort_keys=True))


def chat(state, model, out):
    state = Path(state)
    candidates = [state / 'identity/credentials', state / 'server-credentials.json']
    path = next((p for p in candidates if p.is_file()), None)
    if path is None:
        raise ValueError('standalone credentials were not created')
    text = path.read_text()
    if text.lstrip().startswith('{'):
        key = json.loads(text)['api_key']
    else:
        key = next(value.strip() for name, sep, value in (line.partition(':') for line in text.splitlines())
                   if sep and name.strip() == 'api_key')
    body = json.dumps(dict(model=model, temperature=0, max_tokens=64,
                           messages=[dict(role='user', content='What is 17+25? Answer briefly. /no_think')])).encode()
    request = urllib.request.Request('http://127.0.0.1:18643/v1/chat/completions', data=body,
                                     headers={'Authorization': 'Bearer ' + key, 'Content-Type': 'application/json'})
    with urllib.request.urlopen(request, timeout=120) as response:
        value = json.load(response)
    Path(out).write_text(json.dumps(value, indent=2, sort_keys=True) + '\n')
    content = value['choices'][0]['message'].get('content') or ''
    if not content.strip():
        raise ValueError('chat returned no answer')


def check_glibc(value):
    match = re.fullmatch(r'glibc (\d+)\.(\d+)', value or '')
    if not match or tuple(map(int, match.groups())) < (2, 39):
        raise SystemExit('glibc 2.39 or newer is required by these CapyCTL binaries; choose Ubuntu 24.04; no system change attempted')
    return value


def check_driver(header):
    match = re.search(r'Driver Version:\s*(\d+(?:\.\d+)+)', header)
    if not match or int(match.group(1).split('.')[0]) < 580:
        raise SystemExit('NVIDIA driver 580 or newer is required for the selected CUDA 13 wheels; no driver change allowed')
    return match.group(1)


def toolkit_plan(root, nvcc=None):
    nvcc = nvcc or shutil.which('nvcc')
    if not nvcc and Path('/usr/local/cuda/bin/nvcc').is_file():
        nvcc = '/usr/local/cuda/bin/nvcc'
    if nvcc:
        version = subprocess.check_output([nvcc, '--version'], text=True)
        match = re.search(r'release (\d+)\.(\d+)', version)
        # Newer nvcc can emit PTX beyond the CUDA 13.0 driver baseline.
        if match and tuple(map(int, match.groups())) == (13, 0):
            return dict(source='system', cuda_home=str(Path(nvcc).resolve().parent.parent))
    return dict(source='private', cuda_home=str(Path(root) / 'cuda'))


def check_storage(root, home):
    root = Path(root).resolve()
    home = Path(home).resolve()
    for path in (root, home):
        if path == Path('/scratch') or Path('/scratch') in path.parents:
            raise SystemExit('Session and home must not use /scratch')
        parent = path
        while not parent.exists():
            parent = parent.parent
        if parent.stat().st_dev != Path('/').stat().st_dev:
            raise SystemExit('Session and home must reside on the root filesystem')
    if shutil.disk_usage('/').free < 120 * 1024**3:
        raise SystemExit('Root filesystem requires at least 120 GiB free')
    uuid = subprocess.check_output(['findmnt', '-n', '-o', 'UUID', '--target', '/'], text=True).strip()
    if not uuid:
        raise SystemExit('Root filesystem UUID is required')
    return dict(free_gib=shutil.disk_usage('/').free // 1024**3, uuid=uuid)


def preflight(root=None):
    home = os.environ.get('ORIGINAL_HOME', str(Path.home()))
    root = root or os.environ.get('SESSION_ROOT', str(Path(home) / 'cr-planned'))
    required = ('bash', 'python3', 'curl', 'tar', 'gzip', 'xz', 'sha256sum',
                'findmnt', 'nvidia-smi', 'timeout', 'setsid', 'rsync', 'git',
                'gcc', 'g++', 'make', 'cmake', 'strace', 'unshare', 'ip', 'jq', 'sudo',
                'setpriv', 'sh', 'id', 'nsenter', 'mount', '/usr/bin/python3', '/usr/bin/flock')
    tools = {name: bool(shutil.which(name)) for name in required + ('bwrap', 'uv', 'newuidmap')}
    missing = [name for name in required if not tools[name]]
    if missing:
        raise SystemExit('Missing tools: ' + ', '.join(missing))
    if platform.machine() != 'x86_64':
        raise SystemExit('x86_64 required')
    glibc = check_glibc(os.confstr('CS_GNU_LIBC_VERSION'))
    header = subprocess.check_output(['nvidia-smi'], text=True)
    driver = check_driver(header)
    # Portable build interpreters can omit Linux pidfd bindings even on a new
    # kernel. Supervision uses the image's system interpreter, not that venv.
    kernel_python = subprocess.run(
        ['/usr/bin/python3', '-c', 'import os, signal; signal.pidfd_send_signal; fd = os.pidfd_open(os.getpid()); os.close(fd)'],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10, check=False)
    if kernel_python.returncode != 0:
        raise SystemExit('/usr/bin/python3 must support Linux pidfds for worker supervision; no system change attempted')
    match = re.search(r'CUDA (?:UMD )?Version:\s*(\d+)\.(\d+)', header)
    if not match or tuple(map(int, match.groups())) < (13, 0):
        raise SystemExit('Image driver must support CUDA 13.0; no driver change allowed')
    gpus = subprocess.check_output(['nvidia-smi', '--query-gpu=memory.total,memory.used,utilization.gpu',
                                    '--format=csv,noheader,nounits'], text=True).strip().splitlines()
    if len(gpus) != 1:
        raise SystemExit('Exactly one idle GPU required')
    total, used, utilization = map(int, gpus[0].split(','))
    processes = subprocess.check_output(['nvidia-smi', '--query-compute-apps=pid',
                                         '--format=csv,noheader,nounits'], text=True).strip()
    if total < 24 * 1024 or used > 256 or utilization != 0 or processes:
        raise SystemExit('One idle GPU with at least 24 GiB required')
    storage = check_storage(root, home)
    def succeeds(command):
        return subprocess.run(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              timeout=15, check=False).returncode == 0
    userns = succeeds(['unshare', '-Urn', 'true'])
    sudo = succeeds(['sudo', '-n', 'true'])
    fallback = False
    if not userns and sudo:
        fallback = succeeds(['sudo', '-n', 'unshare', '--net', '--',
                             'setpriv', '--reuid', str(os.getuid()), '--regid', str(os.getgid()),
                             '--clear-groups', '--', 'sh', '-c',
                             'test "$(id -u)" != 0 && ip link show lo >/dev/null'])
    if not userns and not fallback:
        raise SystemExit('Neither user network namespace nor sudo namespace/user-drop is usable')
    policy = None
    for config in [Path('/etc/cloud/cloud.cfg'), *sorted(Path('/etc/cloud/cloud.cfg.d').glob('*.cfg'))]:
        if config.is_file():
            matches = re.findall(r'^\s*preserve_hostname:\s*(true|false)\s*(?:#.*)?$', config.read_text(), re.M)
            if matches:
                policy = matches[-1] == 'true'
    compilers = {name: subprocess.check_output([name, '--version'], text=True).splitlines()[0]
                 for name in ('gcc', 'g++', 'cmake')}
    plan = toolkit_plan(root)
    plan['cuda_home'] = plan['cuda_home'].replace(home, '/home/me')
    print(json.dumps(dict(glibc=glibc, driver_version=driver, tools=tools, storage=storage, toolkit=plan, compilers=compilers,
                          supervision_python='/usr/bin/python3',
                          system_ensurepip=importlib.util.find_spec('ensurepip') is not None,
                          preserve_hostname=policy, hostname_sha256=hashlib.sha256(platform.node().encode()).hexdigest(),
                          userns=userns, sudo_netns_drop=fallback,
                          optional_d_blockers=[name for name, ok in [('bwrap missing', tools['bwrap']),
                                                                        ('userns restricted', userns)] if not ok]),
                     sort_keys=True))


def assemble_toolkit(root):
    """Merge NVIDIA wheel payloads without copying or modifying their files."""
    root = Path(root)
    for dist in importlib.metadata.distributions():
        if not dist.metadata['Name'].lower().startswith('nvidia-'):
            continue
        for entry in dist.files or ():
            parts = entry.parts
            # NVIDIA CUDA 13 wheels share nvidia/cu13; retain nvvm's layout.
            if len(parts) < 4 or parts[0] != 'nvidia':
                continue
            relative = Path(*parts[2:])
            if relative.parts[0] not in ('bin', 'include', 'lib', 'lib64', 'nvvm'):
                continue
            source = Path(dist.locate_file(entry)).resolve()
            if not source.is_file():
                continue
            target = root / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.is_symlink():
                if target.resolve() == source:
                    continue
                raise ValueError('Conflicting toolkit payload: ' + str(relative))
            target.symlink_to(source)
    # CUDA 13 relocates CCCL below include/cccl; JIT consumers still include
    # <cub/...>, <thrust/...> and <cuda/...> directly from CUDA_HOME/include.
    for directory in (root / 'include/cccl').iterdir():
        alias = root / 'include' / directory.name
        if not alias.exists():
            alias.symlink_to(Path('cccl') / directory.name)
    if not (root / 'lib64').exists():
        (root / 'lib64').symlink_to('lib', target_is_directory=True)
    for library in (root / 'lib').glob('*.so.*'):
        alias = library.with_name(library.name.split('.so.')[0] + '.so')
        if not alias.exists():
            alias.symlink_to(library.name)
    for required in ('bin/nvcc', 'include/cuda.h', 'include/cuda_runtime.h',
                     'include/curand_kernel.h', 'include/cub/cub.cuh',
                     'lib/libcudart.so', 'lib/libcublas.so', 'nvvm/libdevice'):
        if not (root / required).exists():
            raise ValueError('Incomplete private toolkit: ' + required)


def toolkit_fingerprint(root):
    root = Path(root)
    files = {}
    for directory, _, names in os.walk(root, followlinks=True):
        for name in sorted(names):
            path = Path(directory) / name
            if path.is_file():
                with path.open('rb') as stream:
                    files[str(path.relative_to(root))] = hashlib.file_digest(stream, 'sha256').hexdigest()
    print(json.dumps(files, sort_keys=True, indent=2))


if __name__ == '__main__':
    if sys.argv[1] == 'fingerprint':
        fingerprint()
    elif sys.argv[1] == 'chat':
        chat(*sys.argv[2:])
    elif sys.argv[1] == 'preflight':
        preflight(sys.argv[2] if len(sys.argv) > 2 else None)
    elif sys.argv[1] == 'assemble-toolkit':
        assemble_toolkit(sys.argv[2])
    elif sys.argv[1] == 'toolkit-fingerprint':
        toolkit_fingerprint(sys.argv[2])
    else:
        raise SystemExit('unknown probe')
