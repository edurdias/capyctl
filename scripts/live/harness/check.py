#!/usr/bin/env python3
"""Qualify one installed harness on an already-running, keyed local role.

Point --request-log at the role's JSON-lines output (router_selection events).
Supply the model route and installed engine version from the running role
(the deployment ID is checked against the role's own snapshot). Installs nothing.
"""
import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(argv, env, cwd):
    # A harness may include provider diagnostics in stderr. Never reproduce its
    # raw output, credentials, environment, or prompt history in the receipt.
    proc = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    require(proc.returncode == 0, f'{Path(argv[0]).name} exited {proc.returncode}')
    return proc.stdout.decode()


def check(args):
    require(os.geteuid() != 0, 'Run as the unprivileged harness user.')
    require('fake' not in args.engine_version.lower(), 'A real engine and version are required.')
    capy = str(args.capyctl.resolve(strict=True))
    binary = str(args.binary.resolve(strict=True))
    endpoint = args.endpoint.rstrip('/')
    # Keep a descriptor for precisely this log, starting at the current end.
    log = args.request_log.open('rb')
    log.seek(0, 2)
    original_home = Path.home()
    work = Path(tempfile.mkdtemp(prefix='.capyctl-harness-check-', dir=original_home))
    env = {k:v for k,v in os.environ.items() if k in ('PATH', 'LANG', 'LC_ALL', 'TERM', 'CAPYCTL_MANAGEMENT_ADDR', 'SSL_CERT_FILE', 'SSL_CERT_DIR')}
    env.update(HOME=str(work), XDG_CONFIG_HOME=str(work/'config'), XDG_STATE_HOME=str(work/'state'),
               XDG_CACHE_HOME=str(work/'cache'), PI_CODING_AGENT_DIR=str(work/'agent'), NO_COLOR='1')
    role = [capy, '--state-dir', str(args.state_dir.resolve(strict=True))]
    if args.config:
        role.extend(['--config', str(args.config.resolve(strict=True))])
    cmd = [*role, args.harness, '--harness-dir', str(work/'agent')]
    models = work/'agent'/('models.json' if args.harness == 'pi' else 'models.yml')
    settings = models.with_name('settings.json' if args.harness == 'pi' else 'config.yml')
    original = b'{"providers":{"other":{"api":"openai-completions","models":[]}}}\n'
    defaults = b'{"theme":"dark"}\n'
    models.parent.mkdir(mode=0o700)
    models.write_bytes(original)
    settings.write_bytes(defaults)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    nonce = 'capy' + secrets.token_hex(12)
    saved = None
    may_have_key = False
    try:
        version = run([binary, '--version'], env, work).strip()
        require(version and len(version.splitlines()) == 1, 'Cannot identify the installed harness version.')
        plan = json.loads(run([*cmd, '--dry-run', '--json'], env, work))
        require(plan['endpoint'] == endpoint and plan['key_action'] == 'create', 'Selected role does not match this keyed inference endpoint.')
        may_have_key = True
        receipt = json.loads(run([*cmd, '--yes', '--json'], env, work))
        model = next((m for m in receipt['models'] if m['id'] == args.model), {})
        deployment = model.get('deployment_id')
        require(deployment, 'The role must resolve this visible chat route to exactly one deployment.')
        require(model.get('state') == 'ready', 'Select a Ready deployment; this check does not qualify model wake or cold start.')
        secret = Path(receipt['key_file']).read_text().strip()
        probe = urllib.request.Request(endpoint+'/models', headers={'Authorization':'Bearer '+secret})
        with opener.open(probe, timeout=15) as response:
            require(response.status == 200, 'The delivered key did not work before removal.')
        # JSON is valid YAML. Add just a correlation header in this isolated
        # fixture, then restore the exact registered bytes before testing undo.
        saved = models.read_bytes()
        config = json.loads(saved)
        config['providers']['capyctl']['headers'] = {'X-Request-Id':nonce}
        models.write_text(json.dumps(config))
        selector = ['--provider', 'capyctl', '--model', args.model] if args.harness == 'pi' else ['--model', 'capyctl/'+args.model]
        answer = run([binary, '-p', *selector, 'Reply with exactly this token and nothing else: '+nonce], env, work)
        require(answer.strip() == nonce, 'The harness did not return the challenge answer.')
        matched = None
        deadline = time.monotonic()+10
        while time.monotonic() < deadline and matched is None:
            start = log.tell()
            line = log.readline(1024*1024)
            if not line.endswith(b'\n'):
                require(len(line) < 1024*1024, 'A request-log line exceeds 1 MiB.')
                log.seek(start)
                time.sleep(.1)
                continue
            try:
                event = json.loads(line)
            except (UnicodeError, ValueError):
                continue
            if isinstance(event, dict) and event.get('event') == 'router_selection' and event.get('caller_request_id') == nonce:
                require(event.get('deployment') == deployment and event.get('chosen') is not None, 'CapyCTL did not select the registered route’s deployment.')
                matched = event.get('capyctl_request_id')
        require(isinstance(matched,str) and matched, 'No matching request in the role log. Enable JSON router-selection logging.')
    finally:
        log.close()
        if saved is not None:
            models.write_bytes(saved)
        if may_have_key:
            try:
                removed = json.loads(run([*cmd, '--remove', '--yes', '--json'], env, work))
                require(removed.get('revocation') == 'revoked', 'Key revocation was not confirmed.')
            except Exception:
                print(f'Private recovery state retained in {work}. Use this HOME and XDG_CONFIG_HOME={work}/config for recovery.', file=sys.stderr)
                raise
        try:
            require(models.read_bytes()==original and settings.read_bytes()==defaults, 'Removal did not preserve the unrelated provider and settings.')
        finally:
            shutil.rmtree(work)
    try:
        with opener.open(probe, timeout=15):
            raise RuntimeError('The removed key still works.')
    except urllib.error.HTTPError as err:
        require(err.code == 401, 'The original role did not reject the old key with 401.')
    print(json.dumps({'harness':args.harness,'harness_version':version,'engine_version':args.engine_version,
                      'model':args.model,'deployment_id':deployment,'capyctl_request_id':matched,
                      'revoked_key_refused':True,'unrelated_settings_restored':True}))


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('harness', choices=['pi','omp'])
    for name in ('binary','capyctl','state-dir','request-log'):
        p.add_argument('--'+name, required=True, type=Path)
    p.add_argument('--config', type=Path)
    for name in ('endpoint','model','engine-version'):
        p.add_argument('--'+name, required=True)
    try:
        check(p.parse_args())
    except (OSError, ValueError, RuntimeError, KeyError) as exc:
        sys.exit(str(exc))
