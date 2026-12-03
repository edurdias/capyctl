#!/usr/bin/env python3
"""Allowlisted inference and environment evidence; no engine-key access."""
import hashlib
import importlib.metadata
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


def preflight():
    glibc = check_glibc(os.confstr('CS_GNU_LIBC_VERSION'))
    header = subprocess.check_output(['nvidia-smi'], text=True)
    match = re.search(r'CUDA (?:UMD )?Version:\s*(\d+)\.(\d+)', header)
    if not match or tuple(map(int, match.groups())) < (13, 0):
        raise SystemExit('Image driver must support CUDA 13.0; no driver change allowed')
    nvcc = shutil.which('nvcc')
    if nvcc is None and Path('/usr/local/cuda/bin/nvcc').is_file():
        nvcc = '/usr/local/cuda/bin/nvcc'
    if nvcc is None:
        raise SystemExit('Image must already contain the CUDA toolkit/compiler; no system installation allowed')
    version = subprocess.check_output([nvcc, '--version'], text=True)
    match = re.search(r'release (\d+)\.(\d+)', version)
    if not match or tuple(map(int, match.groups())) < (13, 0):
        raise SystemExit('Image CUDA toolkit must be 13.0 or newer')
    print(json.dumps({'glibc': glibc, 'required_glibc': '2.39', 'driver_cuda_minimum': '13.0', 'toolkit_version': version.strip()}))


if __name__ == '__main__':
    if sys.argv[1] == 'fingerprint':
        fingerprint()
    elif sys.argv[1] == 'chat':
        chat(*sys.argv[2:])
    elif sys.argv[1] == 'preflight':
        preflight()
    else:
        raise SystemExit('unknown probe')
