#!/usr/bin/env python3
"""Qualify one installed harness on an already-running, keyed local role.

Point --request-log at the role's JSON-lines output (router_selection events).
Supply a visible model route. The check reads the pinned engine profile and
measured installation from the standalone role and its engine list. Installs nothing.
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


def first_diagnostic(stderr, stdout):
    for text in (stderr, stdout):
        for line in text.splitlines():
            if line.strip() and line.strip() != 'Working...':
                return ''.join(c for c in line.strip() if c.isprintable())[:500]
    return 'no diagnostic output'


def run(argv, env, cwd, timeout=30, evidence=None, secret=''):
    with subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE if evidence else subprocess.DEVNULL) as child:
        try:
            output, errors = child.communicate(timeout=timeout)
        except BaseException as error:
            # Only this unreaped Popen child, never its process group.
            if isinstance(child.pid, int) and child.pid > 1 and child.poll() is None:
                child.kill()
                child.wait(timeout=5)
            if not isinstance(error, subprocess.TimeoutExpired):
                raise
            output, errors = error.stdout or b'', error.stderr or b''
            failure = f'{Path(argv[0]).name} timed out after {timeout}s'
        else:
            failure = f'{Path(argv[0]).name} exited {child.returncode}' if child.returncode else ''
        if evidence is not None:
            # Redact the exact credential *before* writing or summarizing either
            # stream. The private evidence directory survives credential cleanup.
            if secret:
                output = output.replace(secret.encode(), b'[REDACTED]')
                errors = errors.replace(secret.encode(), b'[REDACTED]')
            for name, data in [('stdout',output), ('stderr',errors), ('exit',f'{child.returncode}\n'.encode())]:
                with os.fdopen(os.open(f'{evidence}.{name}', os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb') as f:
                    f.write(data)
            text = output.decode(errors='replace')
            if failure:
                diagnostic = first_diagnostic(errors.decode(errors='replace'), text)
                raise RuntimeError(f'{failure}: {diagnostic} (evidence: {evidence.parent})')
            return text
        require(not failure, failure)
        return output.decode()


def pi_reply(output):
    # The released agent documents message_end as the authoritative message:
    # https://unpkg.com/@earendil-works/pi-coding-agent@0.84.4/docs/json.md
    final = None
    for line in output.splitlines():
        event = json.loads(line)
        if event.get('type') == 'message_end' and event['message'].get('role') == 'assistant':
            final = event['message']
    if final is None or final.get('stopReason') != 'stop':
        reason = (final or {}).get('errorMessage') or 'no completed assistant message'
        raise ValueError(first_diagnostic(reason, ''))
    return ''.join(part['text'] for part in final['content'] if part['type'] == 'text').strip()


def opencode_reply(output):
    # OpenCode `--format json` streams newline-delimited events (`step_start`,
    # `text`, `step_finish`, `error`). Require a `stop` finish event.
    texts = []
    finished = None
    for line in output.splitlines():
        if not line.strip():
            continue
        event = json.loads(line)
        kind = event.get('type')
        if kind == 'error':
            err = event.get('error') or {}
            msg = err.get('data', {}).get('message') or err.get('name') or 'OpenCode error event'
            raise ValueError(first_diagnostic(str(msg), ''))
        if kind == 'text':
            part = event.get('part') or {}
            if isinstance(part.get('text'), str):
                texts.append(part['text'])
        elif kind == 'step_finish':
            finished = (event.get('part') or {}).get('reason')
    if finished != 'stop':
        raise ValueError(f'no completed assistant step (finish reason: {finished!r})')
    return ''.join(texts).strip()


def prompt(harness, binary, model, nonce, env, work, evidence, secret):
    if harness == 'opencode':
        output = run([binary, 'run', '--pure', '--format', 'json', '-m', 'keystone/' + model,
                      'Reply with exactly this token and nothing else: ' + nonce],
                     env, work, timeout=180, evidence=evidence/'prompt', secret=secret)
        try:
            answer = opencode_reply(output)
        except (ValueError, KeyError, TypeError) as error:
            raise RuntimeError(f'OpenCode: {error} (evidence: {evidence})') from None
    else:
        # In text mode Pi 0.84.4 can exit zero with empty stdout/stderr on HTTP
        # errors. Its documented JSON message_end contains the authoritative reply.
        selector = (['--mode', 'json', '--provider', 'keystone', '--model', model]
                    if harness == 'pi' else ['--model', 'keystone/'+model])
        output = run([binary, '-p', *selector, '--offline', '--no-session', '--no-tools',
                      '--no-context-files', '--thinking', 'off', '--system-prompt',
                      'Answer the user in plain text.', 'Reply with exactly this token and nothing else: '+nonce],
                     env, work, timeout=180, evidence=evidence/'prompt', secret=secret)
        try:
            answer = pi_reply(output) if harness == 'pi' else output.strip()
        except (ValueError, KeyError, TypeError) as error:
            raise RuntimeError(f'Pi: {error} (evidence: {evidence})') from None
    if answer != nonce:
        diagnostic = first_diagnostic((evidence/'prompt.stderr').read_text(errors='replace'), answer)
        raise RuntimeError(f'The harness did not return the challenge answer: {diagnostic} (evidence: {evidence})')


def fixture_provider(harness, endpoint):
    if harness == 'opencode':
        return json.dumps({
            '$schema': 'https://opencode.ai/config.json',
            'theme': 'dark',
            'provider': {
                'other': {
                    'npm': '@ai-sdk/openai-compatible',
                    'name': 'Other',
                    'options': {'baseURL': endpoint, 'apiKey': 'unused-test-credential'},
                    'models': {'unrelated-fixture-model': {'name': 'Unrelated fixture model'}},
                }
            },
        }).encode() + b'\n'
    return json.dumps({'providers': {'other': {
        'baseUrl': endpoint, 'apiKey': 'unused-test-credential', 'api': 'openai-completions',
        'models': [{'id': 'unrelated-fixture-model', 'name': 'Unrelated fixture model'}],
    }}}).encode() + b'\n'


def engine_evidence(deployment, status, effective, inventory):
    require(status.get('id') == deployment == effective.get('deployment_id')
            and status.get('revision') and str(effective.get('revision')) == status['revision'],
            'Could not match the deployment and its frozen revision.')
    profile = effective.get('effective', {}).get('profile', {})
    kind = profile.get('engine')
    require(kind in ('vllm', 'sglang', 'tensorfold', 'llamacpp'), 'A known real engine is required.')
    installation = status.get('installation') or {}
    executable = profile.get('executable')
    digest = installation.get('digest')
    require(executable and executable == installation.get('executable')
            and installation.get('state') == 'measured' and digest,
            'The deployment needs a matching measured installation on this standalone role.')
    rows = [row for row in inventory.get('engines', []) if row.get('engine') == kind
            and row.get('executable') == executable and row.get('published') == 'published'
            and (row.get('fingerprint') or {}).get('digest') == digest]
    versions = {row.get('version') for row in rows}
    require(inventory.get('agent') == 'reachable' and len(versions) == 1,
            'The running role must publish one matching engine version.')
    version = versions.pop()
    require(isinstance(version, str) and version.strip() and version != 'unknown'
            and all('fake' not in str(value).lower() for value in
                    (version, executable, installation.get('profile'), profile.get('build_fingerprint'))),
            'A stand-in or unknown engine version cannot qualify a harness.')
    return {'engine': kind, 'engine_version': version, 'installation_digest': digest}


def check(args):
    require(os.geteuid() != 0, 'Run as the unprivileged harness user.')
    os.umask(0o022)
    capy = str(args.keystone.resolve(strict=True))
    binary = str(args.binary.resolve(strict=True))
    endpoint = args.endpoint.rstrip('/')
    # Keep a descriptor for precisely this log, starting at the current end.
    log = args.request_log.open('rb')
    log.seek(0, 2)
    original_home = Path.home()
    evidence = Path(tempfile.mkdtemp(prefix=f'keystone-{args.harness}-evidence-',
                                     dir=args.evidence_dir or args.request_log.absolute().parent))
    print(f'Private harness evidence: {evidence}', file=sys.stderr)
    work = Path(tempfile.mkdtemp(prefix='.keystone-harness-check-', dir=original_home))
    env = {k:v for k,v in os.environ.items() if k in ('PATH', 'LANG', 'LC_ALL', 'TERM', 'KEYSTONE_MANAGEMENT_ADDR', 'SSL_CERT_FILE', 'SSL_CERT_DIR')}
    env.update(HOME=str(work), XDG_CONFIG_HOME=str(work/'config'), XDG_DATA_HOME=str(work/'data'),
               XDG_STATE_HOME=str(work/'state'), XDG_CACHE_HOME=str(work/'cache'),
               PI_CODING_AGENT_DIR=str(work/'agent'), OPENCODE_CONFIG_DIR=str(work/'agent'), NO_COLOR='1')
    role = [capy, '--state-dir', str(args.state_dir.resolve(strict=True))]
    if args.config:
        role.extend(['--config', str(args.config.resolve(strict=True))])
    cmd = [*role, args.harness, '--harness-dir', str(work/'agent')]
    single_file = args.harness == 'opencode'
    models = work/'agent'/('opencode.json' if single_file else 'models.json' if args.harness == 'pi' else 'models.yml')
    settings = models if single_file else models.with_name('settings.json' if args.harness == 'pi' else 'config.yml')
    original = fixture_provider(args.harness, endpoint)
    defaults = original if single_file else b'{"theme":"dark"}\n'
    models.parent.mkdir(mode=0o700)
    models.write_bytes(original)
    models.chmod(0o600)
    if not single_file:
        settings.write_bytes(defaults)
        settings.chmod(0o600)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    nonce = 'capy' + secrets.token_hex(12)
    saved = None
    may_have_key = False
    try:
        version = run([binary, '--version'], env, work, evidence=evidence/'version').strip()
        require(version and len(version.splitlines()) == 1, 'Cannot identify the installed harness version.')
        listing = (['--offline', '--list-models', 'unrelated-fixture-model'] if args.harness == 'pi'
                   else ['models', 'other', '--pure'] if args.harness == 'opencode'
                   else ['models', 'other', '--json'])
        require('unrelated-fixture-model' in run([binary, *listing], env, work, evidence=evidence/'models'), 'The harness did not load the unrelated provider.')
        plan = json.loads(run([*cmd, '--dry-run', '--json'], env, work))
        require(plan['endpoint'] == endpoint and plan['key_action'] == 'create', 'Selected role does not match this keyed inference endpoint.')
        may_have_key = True
        receipt = json.loads(run([*cmd, '--yes', '--json'], env, work))
        model = next((m for m in receipt['models'] if m['id'] == args.model), {})
        deployment = model.get('deployment_id')
        require(deployment, 'The role must resolve this visible chat route to exactly one deployment.')
        require(model.get('state') == 'ready', 'Select a Ready deployment; this check does not qualify model wake or cold start.')
        def role_view(*command):
            return json.loads(run([*role, *command, '--json'], env, work))
        engine = engine_evidence(deployment, role_view('status', 'deployment', deployment),
                                 role_view('inspect', 'deployment', deployment, '--effective-config'),
                                 role_view('engine', 'list'))
        secret = Path(receipt['key_file']).read_text().strip()
        probe = urllib.request.Request(endpoint+'/models', headers={'Authorization':'Bearer '+secret})
        with opener.open(probe, timeout=15) as response:
            require(response.status == 200, 'The delivered key did not work before removal.')
        # JSON is valid YAML. Add just a correlation header in this isolated
        # fixture, then restore the exact registered bytes before testing undo.
        saved = models.read_bytes()
        config = json.loads(saved)
        if args.harness == 'opencode':
            config['provider']['keystone']['options']['headers'] = {'X-Request-Id':nonce}
        else:
            config['providers']['keystone']['headers'] = {'X-Request-Id':nonce}
        models.write_text(json.dumps(config))
        prompt(args.harness, binary, args.model, nonce, env, work, evidence, secret)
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
                require(event.get('deployment') == deployment and event.get('chosen') is not None, 'Keystone did not select the registered route’s deployment.')
                matched = event.get('keystone_request_id')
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
    print(json.dumps({'harness':args.harness,'harness_version':version, **engine,
                      'model':args.model,'deployment_id':deployment,'keystone_request_id':matched,
                      'revoked_key_refused':True,'unrelated_settings_restored':True}))


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('harness', choices=['pi','omp','opencode'])
    for name in ('binary','keystone','state-dir','request-log'):
        p.add_argument('--'+name, required=True, type=Path)
    p.add_argument('--config', type=Path)
    p.add_argument('--evidence-dir', type=Path, help='Parent for a fresh 0700 directory of redacted harness stdout, stderr and exit statuses (default: beside the request log).')
    for name in ('endpoint','model'):
        p.add_argument('--'+name, required=True)
    try:
        check(p.parse_args())
    except (OSError, ValueError, RuntimeError, KeyError) as exc:
        sys.exit(str(exc))
