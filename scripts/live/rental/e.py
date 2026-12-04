#!/usr/bin/env python3
"""Release boot-policy observations. Mount injection is confined to e.sh's namespace."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import stat
import subprocess
import sys
import time

from session import atomic_json, pid_alive, pid_record, record, snapshot

HERE = Path(__file__).resolve().parent
PROFILES = ('primary', 'fresh')
LABELS = ('e1', 'e2', 'e3', 'e4', 'e5-failing', 'e5-recovery')
ROLE_OPTIONS = ['start', 'standalone', '--listen', '127.0.0.1:18653',
                '--management-listen', '127.0.0.1:18654']
COMMANDS = {'hosts': ['list', 'hosts', '--format', 'json'],
            'deployments': ['list', 'deployments', '--format', 'json']}
SHAPE_NOTICE = re.compile(r'memory.{0,30}shape.{0,30}(changed|change)|replac.{0,50}generated resource policy', re.I)


def boot():
    return Path('/proc/sys/kernel/random/boot_id').read_text().strip()


def session_hash(root):
    return hashlib.sha256((Path(root) / 'session-token').read_bytes()).hexdigest()


def process(pid):
    try:
        raw = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        if raw[0] == 'Z':
            return None
        return {'start': raw[19], 'ppid': int(raw[1]), 'uid': Path(f'/proc/{pid}').stat().st_uid,
                'sid': os.getsid(pid), 'argv': Path(f'/proc/{pid}/cmdline').read_bytes().rstrip(b'\0').decode().split('\0')}
    except (FileNotFoundError, ProcessLookupError):
        return None


def role_argv(binary, state):
    return [str(binary), '--state-dir', str(state)] + ROLE_OPTIONS


def stop_recorded(root, binary, document):
    """Only a role created by this campaign, with unchanged birth/uid/argv, may be signalled."""
    pid = document.get('pid')
    if type(pid) is not int or pid <= 1 or pid == os.getpid():
        raise ValueError('invalid pid: refusing to signal')
    root, binary = Path(root).resolve(), Path(binary).absolute()
    states = [root / 'e' / profile / 'state' for profile in PROFILES]
    if (document.get('session_sha256') != session_hash(root)
            or document.get('boot') != boot() or document.get('uid') != os.getuid()
            or document.get('state') not in [str(state) for state in states]
            or document.get('argv') != role_argv(binary, Path(document.get('state', '')))):
        raise ValueError('role ownership record does not match this session')
    expected = document
    def current():
        observed = process(pid)
        if observed is None or observed['start'] != expected['start']:
            return None
        if (observed['uid'] != expected['uid'] or observed['sid'] != pid
                or observed['argv'] != expected['argv']):
            raise ValueError('role pid no longer has its recorded identity')
        return observed
    for sig, seconds in ((signal.SIGTERM, 15), (signal.SIGKILL, 5)):
        if current() is None:
            return
        # A pidfd also closes the reuse race between checking /proc and signalling.
        try:
            descriptor = os.pidfd_open(pid)
        except ProcessLookupError:
            return
        try:
            if current() is None:
                return
            signal.pidfd_send_signal(descriptor, sig)
        except ProcessLookupError:
            return
        finally:
            os.close(descriptor)
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if current() is None:
                return
            time.sleep(.1)
    raise ValueError('owned role did not exit within the bounded cleanup window')


def read_store(state):
    database = Path(state) / 'server/srv.sqlite3'
    if not database.is_file():
        raise ValueError('stopped role database is absent')
    if any(Path(str(database) + suffix).exists() for suffix in ('-wal', '-shm')):
        raise ValueError('stopped state still has WAL/SHM; immutable policy observation would be incomplete')
    connection = sqlite3.connect(database.as_uri() + '?mode=ro&immutable=1', uri=True)
    try:
        policies = [{'key': key, 'revision': revision, 'document': json.loads(document)}
                    for key, revision, document in connection.execute('''
                        SELECT p.host_id,p.revision,p.policy_json FROM host_resource_policies p
                        WHERE p.host_id IN (SELECT policy_key FROM host_resource_namespaces WHERE kind='embedded')
                        ORDER BY p.host_id''')]
        namespaces = [list(row) for row in connection.execute(
            'SELECT host_id,policy_key,kind FROM host_resource_namespaces ORDER BY host_id')]
        deployments = [{'id': ident, 'name': name, 'revision': revision, 'fingerprint': fingerprint}
                       for ident, name, revision, fingerprint in connection.execute('''
                           SELECT d.id,d.name,d.revision,e.fingerprint FROM deployments d
                           LEFT JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision
                           ORDER BY d.id''')]
        return {'read_only': 'mode=ro&immutable=1; connection closed', 'policies': policies,
                'namespaces': namespaces, 'deployments': deployments}
    finally:
        connection.close()


def discrete(stored):
    return len(stored['policies']) == 1 and any(
        domain.get('memory') == 'device'
        for domain in stored['policies'][0]['document']['controls']['domains'].values())


def unified(stored):
    return len(stored['policies']) == 1 and stored['policies'][0]['document']['context']['domain_ids'] == ['unified']


def lookup_tool(path):
    # v0.2.2 gpu_memory.rs:505-563: fixed candidates precede absolute PATH entries.
    candidates = [Path('/usr/bin/nvidia-smi'), Path('/bin/nvidia-smi')]
    candidates += [Path(directory) / 'nvidia-smi' for directory in path.split(os.pathsep) if directory.startswith('/')]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    return None


def file_id(path):
    st = Path(path).stat()
    return [st.st_dev, st.st_ino, stat.S_IMODE(st.st_mode), st.st_size, st.st_mtime_ns]


def mount_fingerprints(scope, target):
    fingerprints = []
    for line in Path('/proc/self/mountinfo').read_text().splitlines():
        mounted = line.split()[4].replace('\\040', ' ')
        if mounted == str(target) or mounted == str(scope) or mounted.startswith(str(scope) + '/'):
            fingerprints.append(hashlib.sha256(line.encode()).hexdigest())
    return sorted(fingerprints)


def namespace_members(namespaces):
    if not namespaces:
        return []
    members = []
    for entry in Path('/proc').iterdir():
        if not entry.name.isdecimal() or int(entry.name) <= 1:
            continue
        try:
            namespace = os.readlink(entry / 'ns/mnt')
        except (FileNotFoundError, ProcessLookupError):
            continue
        except PermissionError:
            # Unreadable process namespaces cannot be declared absent.
            if entry.exists():
                members.append({'pid': int(entry.name), 'namespace': 'unreadable'})
            continue
        if namespace in namespaces:
            members.append({'pid': int(entry.name), 'namespace': namespace})
    return members


class Campaign:
    def __init__(self, root, binary):
        self.root, self.binary = Path(root).resolve(), Path(binary).absolute()
        self.scope = self.root / 'e'
        self.scope.mkdir(mode=0o700, exist_ok=True)
        self.evidence = self.root / 'results'
        self.evidence.mkdir(exist_ok=True)
        (self.scope / 'runs').mkdir(exist_ok=True)
        self.handles = {}
        self.host_namespace = os.readlink('/proc/self/ns/mnt')
        self.tool = lookup_tool(os.environ.get('PATH', '/usr/bin:/bin'))
        self.host_tool = file_id(self.tool) if self.tool else None
        self.host_mounts = mount_fingerprints(self.scope, self.tool)

    def state(self, profile):
        if profile not in PROFILES:
            raise ValueError('unknown private state profile')
        return self.scope / profile / 'state'

    def clean(self, value):
        text = json.dumps(value)
        for private in (str(self.root), os.environ.get('ORIGINAL_HOME', ''), str(Path.home()), socket.gethostname()):
            if private:
                text = text.replace(private, '<private>')
        return json.loads(text)

    def save(self, label, value):
        atomic_json(self.evidence / (label + '.json'), self.clean(value))

    def row(self, row, part, expected, ok, observed):
        text = f'Expected: {expected}; observed: {observed}'
        record(self.root, row, part, 'pass' if ok else 'fail', self.clean(text))
        print(f'{row}/{part}: {"pass" if ok else "fail"}; {self.clean(text)}', flush=True)

    def env(self, profile):
        home = self.scope / profile / 'home'
        home.mkdir(parents=True, exist_ok=True)
        return {'HOME': str(home), 'XDG_CONFIG_HOME': str(home / '.config'),
                'XDG_CACHE_HOME': str(home / '.cache'), 'XDG_DATA_HOME': str(home / '.local/share'),
                'TMPDIR': str(home), 'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
                'LANG': 'C.UTF-8', 'PYTHONDONTWRITEBYTECODE': '1'}

    def command(self, profile, args):
        return subprocess.run([str(self.binary), '--state-dir', str(self.state(profile))] + args,
                              env=self.env(profile), text=True, capture_output=True, timeout=5, check=True)

    def live(self, profile, label):
        value = {name: json.loads(self.command(profile, args).stdout) for name, args in COMMANDS.items()}
        hosts = value['hosts'].get('hosts', []) if isinstance(value['hosts'], dict) else value['hosts']
        value['host_records'] = [json.loads(self.command(profile, ['inspect', 'host', host['host_id'], '--format', 'json']).stdout)
                                 for host in hosts]
        self.save(label + '-live', value)
        return value

    def attempt(self, label, profile, mode, want_ready=True):
        if label not in LABELS or mode not in ('real', 'failing', 'transient'):
            raise ValueError('unknown campaign attempt')
        run = self.scope / 'runs' / label
        run.mkdir(mode=0o700)
        env = self.env(profile)
        groups = sorted(set(os.getgroups()) | {os.getgid()})
        document = {'label': label, 'profile': profile, 'mode': mode, 'uid': os.getuid(),
                    'gid': os.getgid(), 'groups': groups, 'host_namespace': self.host_namespace,
                    'environment': env, 'target': str(self.tool) if self.tool else None,
                    'session_sha256': session_hash(self.root)}
        atomic_json(run / 'launch.json', document)
        if mode != 'real':
            if self.tool is None:
                raise ValueError('nvidia-smi is not runnable at the path the release resolves')
            original = run / 'original-nvidia-smi'
            original.touch(mode=0o600)
            gate = run / 'retry-until'
            stub = run / 'nvidia-smi'
            stub.write_text('#!/usr/bin/python3\nimport os, sys, time\nfrom pathlib import Path\n'
                            f'with open({str(run / "tool-calls.txt")!r}, "a") as log: log.write(str(time.time()) + "\\n")\n'
                            + (f'if time.time() >= float(Path({str(gate)!r}).read_text()):\n'
                               f'    os.execv({str(original)!r}, [{str(original)!r}] + sys.argv[1:])\n' if mode == 'transient' else '')
                            + 'print("No devices were found", flush=True)\nsys.exit(9)\n')
            stub.chmod(0o755)
            argv = ['sudo', '-n', '--', 'unshare', '--mount', '--propagation', 'private',
                    '/bin/bash', str(HERE / 'e.sh'), 'namespace', str(self.root), str(self.binary), str(run),
                    str(self.tool), str(os.getuid()), str(os.getgid()), ','.join(map(str, groups))]
        else:
            argv = [sys.executable, str(HERE / 'e.py'), 'exec-role', str(self.root), str(self.binary), str(run)]
        started = time.monotonic()
        log_path = self.evidence / (label + '-role.log')
        with log_path.open('w') as log:
            handle = subprocess.Popen(argv, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        pid_record(handle.pid, run / 'wrapper.json')
        self.handles[label] = handle
        result = {'label': label, 'profile': profile, 'mode': mode, 'ready': False,
                  'exit': None, 'started': False, 'injection_verified': mode == 'real'}
        deadline = started + 80
        marker = run / 'role.json'
        while time.monotonic() < deadline:
            if not result['started'] and marker.exists():
                role = json.loads(marker.read_text())
                result.update(started=True, injection_verified=role['injection_verified'],
                              role={key: role[key] for key in ('pid', 'start', 'uid', 'gid', 'groups', 'namespace', 'argv')})
                started = role['started_monotonic']
            if handle.poll() is not None:
                result['exit'] = handle.returncode
                break
            # E2 deliberately makes NO CLI call: even a client-side write would
            # invalidate the strict full-state unchanged experiment.
            if want_ready and result['started']:
                try:
                    response = json.loads(self.command(profile, COMMANDS['hosts']).stdout)
                    hosts = response['hosts'] if isinstance(response, dict) else response
                    if any(host['online'] and host.get('session', {}).get('reconciled') for host in hosts):
                        result['ready'] = True
                        break
                except (subprocess.SubprocessError, ValueError, KeyError, TypeError) as error:
                    result['last_readiness_error'] = str(error)
            time.sleep(.2)
        result['elapsed'] = round(time.monotonic() - started, 3)
        self.save(label + '-attempt', result)
        return result

    def stop(self, result):
        marker = self.scope / 'runs' / result['label'] / 'role.json'
        if marker.exists():
            stop_recorded(self.root, self.binary, json.loads(marker.read_text()))
        handle = self.handles.get(result['label'])
        if handle is not None:
            result['stop_exit'] = handle.wait(timeout=8)
        calls = self.scope / 'runs' / result['label'] / 'tool-calls.txt'
        if calls.exists():
            shutil.copyfile(calls, self.evidence / (result['label'] + '-tool-calls.txt'))
        self.save(result['label'] + '-attempt', result)
        return result

    def stored(self, profile, label):
        value = read_store(self.state(profile))
        self.save(label + '-stored-policy', value)
        return value

    def log(self, label):
        return (self.evidence / (label + '-role.log')).read_text(errors='replace')

    def ready_then_stop(self, label, profile, mode):
        result = self.attempt(label, profile, mode)
        try:
            if result['ready']:
                self.live(profile, label)
        finally:
            self.stop(result)
        return result, self.stored(profile, label)

    def run(self):
        baseline = None
        errors = (OSError, ValueError, KeyError, TypeError, sqlite3.Error, subprocess.SubprocessError)
        try:
            result, stored = self.ready_then_stop('e1', 'primary', 'real')
            ok = result['ready'] and result.get('stop_exit') == 0 and discrete(stored) and not stored['deployments']
            self.row('E1', 'real-baseline', 'Ready, device domains, no deployments; stopped read-only policy', ok,
                     {'attempt': result, 'stored': stored})
            if ok:
                baseline = stored
        except errors as error:
            self.row('E1', 'real-baseline', 'Ready with a discrete policy', False, str(error))
        try:
            if baseline is None:
                raise ValueError('E1 did not provide a clean stopped discrete baseline; fault injection is not interpretable')
            before = snapshot(self.state('primary'))
            self.save('e2-state-before', before)
            result = self.attempt('e2', 'primary', 'failing', want_ready=False)
            self.stop(result)
            after = snapshot(self.state('primary'))
            self.save('e2-state-after', after)
            stored = self.stored('primary', 'e2')
            log = self.log('e2')
            same_state = before == after
            ok = (result['started'] and result['injection_verified'] and result['exit'] == 4
                  and 29 <= result['elapsed'] <= 42 and same_state and stored == baseline
                  and 'device_unobserved' in log and 'nvidia-smi' in log and re.search(r'restart|start again', log, re.I))
            self.row('E2', 'failed-existing', 'device_unobserved exit 4 after 30–40s, tool/recovery diagnostic; entire state unchanged', bool(ok),
                     {'attempt': result, 'state_unchanged': same_state, 'policy_and_deployments_unchanged': stored == baseline,
                      'diagnostic': log})
        except errors as error:
            self.row('E2', 'failed-existing', 'bounded retry, exit 4 and unchanged state', False, str(error))
        for row, label, mode, part in (('E3', 'e3', 'transient', 'transient-existing'), ('E4', 'e4', 'real', 'real-recovery')):
            try:
                result, stored = self.ready_then_stop(label, 'primary', mode)
                notice = bool(SHAPE_NOTICE.search(self.log(label)))
                ok = (baseline is not None and result['ready'] and result.get('stop_exit') == 0
                      and stored == baseline and not notice and result['injection_verified']
                      and (mode != 'transient' or result['elapsed'] >= 9.5))
                self.row(row, part, 'Ready, same policy/deployment revisions and fingerprints, no shape-change notice'
                         + (' after tool fails for its first 10s' if mode == 'transient' else ''), ok,
                         {'attempt': result, 'same_stored_policy': stored == baseline, 'shape_notice': notice, 'stored': stored})
            except errors as error:
                self.row(row, part, 'Ready with unchanged device policy', False, str(error))
        fresh = None
        try:
            result, fresh = self.ready_then_stop('e5-failing', 'fresh', 'failing')
            log = self.log('e5-failing')
            ok = (result['ready'] and result.get('stop_exit') == 0 and result['injection_verified'] and unified(fresh)
                  and not fresh['deployments'] and 'warning' in log.lower() and 'unified' in log and 'nvidia-smi' in log)
            self.row('E5', 'fresh-failed', 'fresh state starts Ready with unified policy, exact warning retained, clean stop exit 0', ok,
                     {'attempt': result, 'stored': fresh, 'exact_warning_log': 'e5-failing-role.log', 'log': log})
        except errors as error:
            self.row('E5', 'fresh-failed', 'fresh unified fallback with warning', False, str(error))
        try:
            result, recovered = self.ready_then_stop('e5-recovery', 'fresh', 'real')
            log = self.log('e5-recovery')
            migration = (fresh is not None and unified(fresh) and result['ready'] and result.get('stop_exit') == 0
                         and discrete(recovered) and len(recovered['policies']) == 1
                         and recovered['policies'][0]['revision'] > fresh['policies'][0]['revision']
                         and bool(SHAPE_NOTICE.search(log)))
            refused = (fresh is not None and result['exit'] == 2 and 'host_name_changed' in log
                       and recovered == fresh)
            outcome = 'migration to discrete policy' if migration else 'host_name_changed exit 2' if refused else 'unexpected outcome'
            self.row('E5', 'fresh-recovery', 'record migration OR host_name_changed exit 2, according to saved name/inventory',
                     bool(migration or refused), {'outcome': outcome, 'attempt': result, 'stored': recovered, 'log': log})
        except errors as error:
            self.row('E5', 'fresh-recovery', 'migration or host_name_changed refusal', False, str(error))
        try:
            proof = self.cleanup()
            self.row('E6', 'cleanup', 'created namespaces gone, no roles/created host mounts, both private states removed',
                     proof['safe_to_remove'] and all(proof['states_removed'].values()), proof)
        except errors as error:
            self.row('E6', 'cleanup', 'verified private cleanup', False, str(error))
        return 0  # Observational mismatches are nonfatal; purge still refuses unsafe cleanup.

    def cleanup(self):
        namespaces = set()
        for run in (self.scope / 'runs').iterdir():
            marker = run / 'role.json'
            if marker.exists():
                stop_recorded(self.root, self.binary, json.loads(marker.read_text()))
            namespace = run / 'namespace.json'
            if namespace.exists():
                value = json.loads(namespace.read_text())['namespace']
                if value == self.host_namespace or not re.fullmatch(r'mnt:\[\d+\]', value):
                    raise ValueError('invalid or host namespace in injection record; cleanup refused')
                namespaces.add(value)
        for handle in self.handles.values():
            handle.wait(timeout=8)
        wrappers = [json.loads(path.read_text())['pid'] for path in (self.scope / 'runs').glob('*/wrapper.json')
                    if pid_alive(path)]
        # Root-owned sudo/unshare waiters must also have left. Reading /proc
        # through sudo is necessary when hidepid prevents the session uid seeing them.
        argv = [sys.executable, str(HERE / 'e.py'), 'members', str(self.root), str(self.binary), ','.join(sorted(namespaces))]
        members = namespace_members(namespaces)
        if namespaces:
            deadline = time.monotonic() + 25
            while members and time.monotonic() < deadline:
                output = subprocess.run(['sudo', '-n', '--'] + argv, text=True, capture_output=True, timeout=5, check=True)
                members = json.loads(output.stdout)
                if members:
                    time.sleep(.2)
        roles = []
        for entry in Path('/proc').iterdir():
            if entry.name.isdecimal() and int(entry.name) > 1:
                try:
                    if entry.stat().st_uid != os.getuid():
                        continue
                    observed = process(int(entry.name))
                except FileNotFoundError:
                    continue
                if observed and observed['uid'] == os.getuid() and observed['argv'] and observed['argv'][0] == str(self.binary):
                    if any(str(self.state(profile)) in observed['argv'] for profile in PROFILES):
                        roles.append(int(entry.name))
        unchanged = (mount_fingerprints(self.scope, self.tool) == self.host_mounts
                     and (file_id(self.tool) if self.tool else None) == self.host_tool)
        proof = {'roles_remaining': roles, 'wrappers_remaining': wrappers, 'namespace_members': members,
                 'created_namespaces': sorted(namespaces), 'host_mounts_and_tool_unchanged': unchanged,
                 'safe_to_remove': not roles and not wrappers and not members and unchanged, 'states_removed': {}}
        if proof['safe_to_remove']:
            for profile in PROFILES:
                state = self.state(profile)
                if state.is_symlink():
                    raise ValueError('state became a symlink; deletion refused')
                if state.exists():
                    shutil.rmtree(state)
                proof['states_removed'][profile] = not state.exists()
        self.save('e-cleanup', proof)
        if not proof['safe_to_remove']:
            raise ValueError('role/namespace/mount cleanup not proved; private states retained; see e-cleanup.json')
        return proof


def exec_role(root, binary, run):
    document = json.loads((run / 'launch.json').read_text())
    if (document['session_sha256'] != session_hash(root) or document['profile'] not in PROFILES
            or document['label'] not in LABELS or document['uid'] <= 0
            or os.getuid() != document['uid'] or os.geteuid() != document['uid']
            or os.getgid() != document['gid'] or sorted(set(os.getgroups()) | {os.getgid()}) != document['groups']):
        raise ValueError('role was not dropped to the original session uid/gid/groups')
    namespace = os.readlink('/proc/self/ns/mnt')
    injected = document['mode'] != 'real'
    if injected:
        prepared = json.loads((run / 'namespace.json').read_text())
        actual = lookup_tool(document['environment']['PATH'])
        if (namespace == document['host_namespace'] or prepared['namespace'] != namespace
                or not prepared['private_propagation'] or actual is None
                or file_id(actual) != file_id(run / 'nvidia-smi')):
            raise ValueError('private namespace did not mask the tool the release actually resolves')
    if document['mode'] == 'transient':
        (run / 'retry-until').write_text(str(time.time() + 10))
    pid = os.getpid()
    if os.getsid(0) != pid:
        raise ValueError('role must lead its own session')
    state = Path(root) / 'e' / document['profile'] / 'state'
    argv = role_argv(binary, state)
    identity = process(pid)
    atomic_json(run / 'role.json', {'pid': pid, 'start': identity['start'], 'boot': boot(), 'uid': os.getuid(),
                                  'gid': os.getgid(), 'groups': sorted(set(os.getgroups()) | {os.getgid()}),
                                  'session_sha256': session_hash(root), 'state': str(state), 'argv': argv,
                                  'namespace': namespace, 'injection_verified': True, 'started_monotonic': time.monotonic()})
    os.execve(binary, argv, document['environment'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('run', 'cleanup', 'exec-role', 'namespace-info', 'members'))
    parser.add_argument('root', type=Path)
    parser.add_argument('binary', type=Path)
    parser.add_argument('extra', nargs='?')
    args = parser.parse_args()
    if args.action == 'exec-role':
        exec_role(args.root, args.binary, Path(args.extra))
    elif args.action == 'namespace-info':
        run = Path(args.extra)
        private = all(not any(field.startswith(('shared:', 'master:')) for field in line.split()[6:line.split().index('-')])
                      for line in Path('/proc/self/mountinfo').read_text().splitlines())
        atomic_json(run / 'namespace.json', {'namespace': os.readlink('/proc/self/ns/mnt'), 'private_propagation': private})
    elif args.action == 'members':
        print(json.dumps(namespace_members(set(filter(None, (args.extra or '').split(','))))))
    else:
        campaign = Campaign(args.root, args.binary)
        baseline = campaign.scope / 'host-baseline.json'
        if args.action == 'run':
            release = json.loads((HERE / 'e-release.json').read_text())
            version = subprocess.run([str(args.binary), 'version'], capture_output=True, text=True, timeout=5, check=True).stdout
            if f"capyctl {release['version']}" not in version or release['commit'] not in version:
                raise ValueError('stage E binary does not match the independently pinned release')
            with args.binary.open('rb') as stream:
                binary_digest = hashlib.file_digest(stream, 'sha256').hexdigest()
            campaign.save('e-binary-version', {'output': version, 'sha256': binary_digest})
            atomic_json(baseline, {'namespace': campaign.host_namespace, 'tool': str(campaign.tool) if campaign.tool else None,
                                   'tool_identity': campaign.host_tool, 'mounts': campaign.host_mounts})
            return campaign.run()
        if baseline.exists():
            original = json.loads(baseline.read_text())
            if original['namespace'] != campaign.host_namespace:
                raise ValueError('cleanup is not in the original host mount namespace')
            campaign.tool = Path(original['tool']) if original['tool'] else None
            campaign.host_tool, campaign.host_mounts = original['tool_identity'], original['mounts']
        campaign.cleanup()
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
