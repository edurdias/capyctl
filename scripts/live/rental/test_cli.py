"""Offline rental argv checks; never download, launch roles, import engines or install.

Override binaries with RENTAL_CLI_BIN_0_1_12, RENTAL_CLI_BIN_0_2_0,
RENTAL_CLI_BIN_0_2_1, RENTAL_CLI_BIN_0_2_2 and RENTAL_CLI_BIN_FEATURE. Otherwise use locally cached
release assets in ~/.cache/capyctl-agent-tmp/rental-session/results/assets
(or RENTAL_CLI_ASSETS), and the feature binary in
~/.cache/capyctl-agent-tmp/rental-prep/bin-<source-prefix>/capyctl. The feature binary needs its
sibling source-commit manifest. Missing binaries/assets skip that version.
Archives are checksum-verified before extracting only their executable into a
private temporary directory; no installer script is executed. All subprocesses
get isolated HOME/XDG/TMPDIR, explicit config/state, closed stdin and a timeout.
Set RENTAL_CLI_RESULTS to retain JSON argv/results and build/hash fingerprints,
never workstation paths. Acceptance means parser acceptance, NOT operational
success (for example, inspect config can return not_implemented at runtime).
The pinned feature also validates the supplied specification using inert local
--preview and explicit fixture interpreter facts; it never probes that path.
"""
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import subprocess
import tarfile
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
CATALOG = json.loads((HERE / 'command_catalog.json').read_text())
CACHE = Path.home() / '.cache' / 'capyctl-agent-tmp'
FEATURE_COMMIT = (HERE / 'feature-source-commit').read_text().strip()
CANARY = '--rental-cli-negative-canary'
TIMEOUT = 5
REPORT = {}

spec = importlib.util.spec_from_file_location('rental_cli_session', HERE / 'session.py')
session = importlib.util.module_from_spec(spec)
spec.loader.exec_module(session)


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def extract_binary(directory, version, destination):
    """Read known regular members only; never trust archive extraction paths."""
    session.verify_assets(directory, version)
    prefix = f'capyctl-{version}-linux-x86_64'
    with tarfile.open(directory / f'{prefix}.tar.gz', 'r:gz') as archive:
        def regular(name):
            matches = [member for member in archive.getmembers() if member.name == name]
            if len(matches) != 1 or not matches[0].isfile():
                raise ValueError('release archive needs one regular ' + name)
            path = PurePosixPath(matches[0].name)
            if path.is_absolute() or '..' in path.parts:
                raise ValueError('unsafe release member')
            return matches[0]
        binary = regular(prefix + '/bin/capyctl')
        build = regular(prefix + '/BUILDINFO')
        with archive.extractfile(binary) as source, destination.open('xb') as target:
            while block := source.read(1024 * 1024):
                target.write(block)
        destination.chmod(0o700)
        with archive.extractfile(build) as source:
            buildinfo = source.read().decode()
    return buildinfo


def shell_tokens(text):
    lexer = shlex.shlex(text, posix=True, punctuation_chars=';&|()<>')
    lexer.whitespace_split = True
    return list(lexer)


def shell_lines(text):
    """Keep shell only, including continued argv, excluding embedded Python."""
    delimiter = None
    pending = ''
    for line in text.splitlines():
        if delimiter is not None:
            if line.strip() == delimiter:
                delimiter = None
            continue
        match = re.search(r'<<-?\s*[\'\"]?(\w+)[\'\"]?', line)
        if match:
            delimiter = match[1]
        if line.endswith('\\'):
            pending += line[:-1] + ' '
        else:
            yield pending + line
            pending = ''
    if pending:
        yield pending


def source_invocations(text):
    """Extract cli/direct-binary argv, including commands inside EXIT traps."""
    def invocations(tokens):
        for index, token in enumerate(tokens):
            if ' ' in token and re.search(r'\bcli\s', token):
                yield from invocations(shell_tokens(token))
            direct_binary = token.startswith('$') and token.endswith('/bin/capyctl')
            if token not in ('cli', '$BIN') and not direct_binary:
                continue
            if token != 'cli':
                command_start = index == 0 or tokens[index - 1] in (
                    ';', '&&', '||', '&', 'then', 'do', '{', '(', 'if', '!')
                captured = index >= 2 and tokens[index - 2] in ('capture', 'cd_capture')
                if not command_start and not captured:
                    continue
            if index + 1 == len(tokens) or tokens[index + 1] == '(':
                continue
            args = []
            for word in tokens[index + 1:]:
                if word in (';', '&&', '||', '&', ')', '}', '>', '>>', '<', '<<'):
                    break
                args.append(word)
            if '$@' not in args:
                yield args
    for line in shell_lines(text):
        yield from invocations(shell_tokens(line))


def array_variants(text):
    variants = {}
    for name, operator, contents in re.findall(r'\b(\w+)(\+?=)\(([^)]*)\)', text, re.S):
        words = shell_tokens(contents)
        if operator == '=':
            variants[name] = [words]
        else:
            old = variants.get(name, [[]])
            variants[name] = old + [prior + words for prior in old]
    return variants


def expanded_invocations(text):
    arrays = array_variants(text)
    for args in source_invocations(text):
        variants = [[]]
        for word in args:
            match = re.fullmatch(r'\$\{(\w+)\[@\]\}', word)
            if match:
                if match[1] not in arrays:
                    raise ValueError('unresolved CLI argument array: ' + match[1])
                variants = [prior + values for prior in variants for values in arrays[match[1]]]
            else:
                for prior in variants:
                    prior.append(word)
        yield from variants


def normalized(args):
    # Helpers inject these globals; direct role/version calls may provide them.
    args = list(args)
    while args[:1] in (['--config'], ['--state-dir']):
        args = args[2:]
    commands = {tuple(row['command']) for row in CATALOG['commands']}
    for command in sorted(commands, key=len, reverse=True):
        if tuple(args[:len(command)]) == command:
            suffix = args[len(command):]
            return command + tuple(word if word.startswith('--') or word in
                                   ('json', 'text', 'standalone', 'enabled', 'disabled')
                                   else '<value>' for word in suffix)
    raise ValueError('uncatalogued command: ' + shlex.join(args))


def uncovered(text):
    known = {normalized(row['argv']) for row in CATALOG['commands']}
    return [args for args in expanded_invocations(text) if normalized(args) not in known]


def isolated_environment(root):
    env = {'PATH': '/usr/bin:/bin', 'LANG': 'C', 'LC_ALL': 'C'}
    for key, relative in {
        'HOME': 'home', 'XDG_CONFIG_HOME': 'home/config', 'XDG_DATA_HOME': 'home/data',
        'XDG_STATE_HOME': 'home/state', 'XDG_CACHE_HOME': 'home/cache',
        'XDG_RUNTIME_DIR': 'home/run', 'TMPDIR': 'tmp',
    }.items():
        path = root / relative
        path.mkdir(parents=True, exist_ok=True, mode=0o700)
        path.chmod(0o700)
        env[key] = str(path)
    return env


def fixtures(root):
    (root / 'config').mkdir()
    (root / 'config/standalone.yaml').write_text(
        'schema_version: 1\nkind: standalone\nname: parser-check\n')
    (root / 'state').mkdir()
    (root / 'models/qwen').mkdir(parents=True)
    (root / 'models/qwen/config.json').write_text('{"model_type":"qwen3"}\n')
    (root / 'envs/sglang/bin').mkdir(parents=True)
    deployment = {
        'name': 'rental-model', 'engine': 'rental-sglang',
        'model': str(root / 'models/qwen'), 'residency': 'restart_only',
        'lifecycle': {'activation': 'explicit'},
        'engine_config': {'context_length': 4096, 'max_concurrent_requests': 1},
    }
    (root / 'deployment.json').write_text(json.dumps(deployment))
    description = json.loads((HERE / 'install-description.json').read_text())
    (root / 'install-description.json').write_text(json.dumps(description))
    description['install']['mode'] = 'strict'
    (root / 'strict-no-lock.json').write_text(json.dumps(description))
    description['install']['mode'] = 'standard'
    description['build']['env']['OMP_NUM_THREADS'] = '1'
    (root / 'changed-description.json').write_text(json.dumps(description))


def reserved_policy():
    """Read the complete common reservation policy from the tested release."""
    try:
        source = subprocess.run(
            ['git', 'show', 'v0.2.1:crates/capyctl-config/src/engine_env.rs'],
            cwd=HERE, check=True, capture_output=True, text=True, timeout=5).stdout
    except (subprocess.CalledProcessError, FileNotFoundError):
        raise unittest.SkipTest('the v0.2.1 tag is not in this checkout')

    def constant(name):
        match = re.search(r'\bconst ' + name + r'\s*:[^=]+=\s*&?\[(.*?)\];', source, re.S)
        if not match:
            raise ValueError('missing pinned reservation constant: ' + name)
        return re.sub(r'//[^\n]*', '', match[1])

    def words(name):
        return set(re.findall(r'"([A-Z][A-Z0-9_]*)"', constant(name)))

    def firsts(name):
        return set(re.findall(r'\(\s*"([A-Z][A-Z0-9_]*)"\s*,', constant(name)))

    names = words('OWNED_NAMES') | firsts('DUMP_RESERVED_NAMES') | firsts('TRACING_RESERVED_NAMES')
    prefixes = words('OWNED_PREFIXES') | firsts('DUMP_RESERVED_PREFIXES') | firsts('TRACING_RESERVED_PREFIXES')
    lmcache = re.search(r'const LMCACHE_RESERVED_PREFIX[^=]+=\s*\(\s*"([^"]+)"', source)
    if not lmcache:
        raise ValueError('missing pinned LMCache reservation')
    prefixes.add(lmcache[1])
    safe = words('SAFE_NAMES')
    return lambda name: name.upper() not in safe and (
        name.upper() in names or any(name.upper().startswith(prefix) for prefix in prefixes))


def reserved_add_env(args, owned):
    if args[:2] != ['engine', 'add']:
        return []
    values = [args[i + 1] for i, arg in enumerate(args) if arg == '--env']
    values += [arg.split('=', 1)[1] for arg in args if arg.startswith('--env=')]
    return [value.split('=', 1)[0] for value in values if owned(value.split('=', 1)[0])]


class CatalogCoverage(unittest.TestCase):
    def test_all_runner_invocations_are_catalogued(self):
        for source in sorted(HERE.glob('*.sh')):
            with self.subTest(source=source.name):
                self.assertEqual(uncovered(source.read_text()), [])

    def test_e_python_role_and_client_vectors_are_catalogued(self):
        spec = importlib.util.spec_from_file_location('rental_e_commands', HERE / 'e.py')
        campaign = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(campaign)
        vectors = [campaign.ROLE_OPTIONS, *campaign.COMMANDS.values(),
                   ['inspect', 'host', 'standalone', '--format', 'json']]
        for args in vectors:
            self.assertTrue(any(normalized(args) == normalized(row['argv'])
                                for row in CATALOG['commands'] if '0.2.2' in row['versions']), args)

    def test_engine_add_vectors_never_set_reserved_environment(self):
        owned = reserved_policy()
        for row in CATALOG['commands'] + CATALOG['negative_commands']:
            with self.subTest(command=row['id']):
                self.assertEqual(reserved_add_env(row['argv'], owned), [])
        # Check names as well as parser shapes: normalization masks values.
        for source in sorted(HERE.glob('*.sh')):
            for args in expanded_invocations(source.read_text()):
                with self.subTest(source=source.name, args=args):
                    self.assertEqual(reserved_add_env(args, owned), [])

    def test_semantic_audit_catches_names_families_and_case_not_just_cuda(self):
        owned = reserved_policy()
        for name in ('CUDA_HOME', 'PATH', 'LD_LIBRARY_PATH', 'HF_HUB_OFFLINE',
                     'TRANSFORMERS_OFFLINE', 'nccl_debug', 'DUMPER_ENABLE',
                     'LMCACHE_CONFIG_FILE', 'OTEL_EXPORTER_OTLP_ENDPOINT', 'traceparent'):
            for flag in (['--env', name + '=1'], ['--env=' + name + '=1']):
                with self.subTest(name=name, flag=flag):
                    self.assertEqual(reserved_add_env(['engine', 'add', '/home/me/env'] + flag, owned), [name])
        self.assertEqual(reserved_add_env(
            ['engine', 'add', '/home/me/env', '--env', 'PYTHONUNBUFFERED=1'], owned), [])

    def test_helper_global_flags_match_catalog(self):
        text = (HERE / 'remote.sh').read_text()
        wrapper = re.search(r'^cli\(\)\s*\{([^\n]+)\}', text, re.M)
        self.assertIsNotNone(wrapper)
        tokens = shell_tokens(wrapper[1])
        self.assertEqual(tokens[:2], ['$BIN', '--config'])
        self.assertEqual(tokens[3], '--state-dir')
        self.assertEqual(tokens[5], '$@')
        self.assertEqual(CATALOG['global_argv']['config_state'][::2], ['--config', '--state-dir'])
        self.assertEqual(CATALOG['global_argv']['state_config'][::2], ['--state-dir', '--config'])

    def test_coverage_rejects_typo_and_unsupported_cleanup_wait(self):
        self.assertTrue(uncovered('cli status deployment "$name" --formta json'))
        self.assertTrue(uncovered('cli drain standalone --wait'))
        self.assertEqual(uncovered('cli drain standalone'), [])

    def test_coverage_includes_traps_arrays_and_direct_binary(self):
        text = '''local -a env_args=()
        env_args+=(--format json)
        cli engine add "$path" --name "$name" "${env_args[@]}"
        trap 'if cli status deployment "$name" --format json; then cli stop deployment "$name"; fi' EXIT
        "$BIN" --state-dir "$ROOT/state" --config "$ROOT/config/standalone.yaml" start standalone --listen 127.0.0.1:18643 --management-listen 127.0.0.1:18644
        '''
        self.assertEqual(len(list(expanded_invocations(text))), 5)
        self.assertEqual(uncovered(text), [])

    def test_scanner_ignores_assignments_and_repository_arguments(self):
        text = '''export OLD_BIN=$ROOT/installs/0.1.12/bin/capyctl NEW_BIN=$ROOT/bin/capyctl
        gh release download v0.2.1 --repo example/capyctl --dir "$dir"
        [ -x "$ROOT/installs/$version/bin/capyctl" ] && continue
        sha256sum "$ROOT/installs/$version/bin/capyctl" >"$EVIDENCE/binary.sha256"
        cd_capture d-binary sha256sum "$BIN"
        "$ROOT/installs/$version/bin/capyctl" version
        '''
        self.assertEqual(list(expanded_invocations(text)), [['version']])

    def test_every_json_shape_has_both_aliases(self):
        vectors = {(version, normalized(row['argv'])) for row in CATALOG['commands']
                   for version in row['versions']}
        for row in CATALOG['commands']:
            if row['argv'][-2:] == ['--format', 'json']:
                for version in row['versions']:
                    self.assertIn((version, normalized(row['argv'][:-2] + ['--json'])),
                                  vectors, row['id'])

    def test_catalog_ids_and_versions_are_unambiguous(self):
        rows = CATALOG['commands'] + CATALOG['negative_commands']
        self.assertEqual(len({row['id'] for row in rows}), len(rows))
        for row in rows:
            self.assertTrue(set(row['versions']) <= CATALOG['versions'].keys())
            self.assertNotIn('--help', row['argv'])
        self.assertFalse(any('--wait' in row['argv'] for row in CATALOG['commands']
                             if row['command'] == ['drain', 'standalone']))


class ArchiveSafety(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='rental-cli-archive-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def archive(self, symlink=False):
        prefix = 'capyctl-0.2.1-linux-x86_64'
        archive = self.root / (prefix + '.tar.gz')
        with tarfile.open(archive, 'w:gz') as stream:
            for name, content in [(prefix + '/bin/capyctl', b'not executed'),
                                  (prefix + '/BUILDINFO', b'version: 0.2.1\n'),
                                  ('../../outside', b'must not be extracted')]:
                member = tarfile.TarInfo(name)
                member.size = len(content)
                if symlink and name.endswith('/bin/capyctl'):
                    member.type = tarfile.SYMTYPE
                    member.linkname = '/bin/sh'
                stream.addfile(member, io.BytesIO(content))
        installer = self.root / 'install.sh'
        installer.write_text('must not be executed')
        (self.root / 'SHA256SUMS').write_text(''.join(
            sha256(path) + '  ' + path.name + '\n' for path in (archive, installer)))
        return archive

    def test_only_verified_executable_is_extracted(self):
        self.archive()
        before = set(self.root.iterdir())
        destination = self.root / 'capyctl'
        self.assertEqual(extract_binary(self.root, '0.2.1', destination), 'version: 0.2.1\n')
        self.assertEqual(set(self.root.iterdir()) - before, {destination})
        self.assertEqual(destination.read_bytes(), b'not executed')
        self.assertEqual(destination.stat().st_mode & 0o777, 0o700)

    def test_modified_archive_is_refused(self):
        archive = self.archive()
        with archive.open('ab') as stream:
            stream.write(b'changed')
        with self.assertRaisesRegex(ValueError, 'checksum'):
            extract_binary(self.root, '0.2.1', self.root / 'capyctl')

    def test_executable_symlink_is_refused(self):
        self.archive(symlink=True)
        with self.assertRaisesRegex(ValueError, 'regular'):
            extract_binary(self.root, '0.2.1', self.root / 'capyctl')


class RealParsers(unittest.TestCase):
    def check_version(self, version):
        metadata = CATALOG['versions'][version]
        with tempfile.TemporaryDirectory(prefix='rental-cli-parser-') as temporary:
            root = Path(temporary)
            root.chmod(0o700)
            explicit = os.environ.get(metadata['env'])
            buildinfo = None
            if explicit:
                binary = Path(explicit).expanduser().resolve()
                self.assertTrue(binary.is_file(), metadata['env'] + ' is not a binary file')
            elif version == 'feature':
                binary = CACHE / f'rental-prep/bin-{FEATURE_COMMIT[:8]}/capyctl'
                if not binary.is_file():
                    self.skipTest('no locally supplied feature binary')
            else:
                assets = Path(os.environ.get('RENTAL_CLI_ASSETS',
                              str(CACHE / 'rental-session/results/assets'))) / version
                archive = assets / f'capyctl-{version}-linux-x86_64.tar.gz'
                if not archive.is_file():
                    self.skipTest('no cached binary archive for ' + version)
                binary = root / 'capyctl'
                buildinfo = extract_binary(assets, version, binary)
            source_commit = None
            if version == 'feature':
                manifest = binary.with_name('source-commit')
                self.assertTrue(manifest.is_file(), 'feature binary needs sibling source-commit')
                source_commit = manifest.read_text().strip()
                self.assertEqual(source_commit, FEATURE_COMMIT)
            env = isolated_environment(root)
            fixtures(root)
            placeholder = CATALOG['path_placeholder']

            def expand(args):
                return [arg.replace(placeholder, str(root)) for arg in args]

            def invoke(row, extra=()):
                globals_ = CATALOG['global_argv'][row.get('global_order', 'config_state')]
                argv = [str(binary)] + expand(globals_ + row['argv']) + list(extra)
                try:
                    process = subprocess.run(argv, env=env, cwd=root, stdin=subprocess.DEVNULL,
                                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                             text=True, timeout=TIMEOUT)
                except subprocess.TimeoutExpired:
                    self.fail(row['id'] + ' exceeded bounded parser timeout')
                output = process.stdout.replace(str(root), '/home/me/parser-check')
                output = output.replace(str(binary), '/home/me/capyctl')
                output = output.replace(str(Path.home()), '/home/me')
                return process.returncode, output

            report = {'binary_sha256': sha256(binary), 'source_commit': source_commit,
                      'buildinfo': buildinfo, 'commands': []}
            REPORT[version] = report
            try:
                code, output = invoke({'id': 'fingerprint', 'argv': ['version']})
                report['version'] = output.strip()
                self.assertEqual(code, 0, output)
                expected = metadata['version'] if version == 'feature' else version
                self.assertIn('capyctl ' + expected, output)
                for row in CATALOG['commands']:
                    if version not in row['versions']:
                        continue
                    with self.subTest(version=version, command=row['id']):
                        if row.get('probe') == 'version':
                            code, output = invoke(row)
                            self.assertEqual(code, 0, output)
                            self.assertIn(expected, output)
                            report['commands'].append({'id': row['id'], 'argv': row['argv'],
                                                       'exit': code, 'mode': 'version-only'})
                            continue
                        if row.get('probe') == 'command-refusal':
                            # --help can bypass validation. Exercise the exact
                            # inert refusal vector, including structured output.
                            code, output = invoke(row)
                            self.assertEqual(code, row['expected_exit'], output)
                            self.assertIn(row['error'], output)
                            report['commands'].append({'id': row['id'], 'argv': row['argv'],
                                                       'exit': code, 'mode': 'actual-command-refusal'})
                            continue
                        # Canary BEFORE --help: help must not hide unknown argv.
                        bad_code, bad_output = invoke(row, [CANARY, '--help'])
                        self.assertEqual(bad_code, 2, 'Cannot safely validate with help: ' + bad_output)
                        self.assertIn(CANARY, bad_output)
                        self.assertIn('unexpected argument', bad_output)
                        code, output = invoke(row, ['--help'])
                        report['commands'].append({'id': row['id'], 'argv': row['argv'],
                                                   'exit': code, 'canary_exit': bad_code,
                                                   'mode': 'help-parser-only'})
                        self.assertEqual(code, 0, output)
                        self.assertIn('Usage:', output)
                for row in CATALOG['negative_commands']:
                    if version not in row['versions']:
                        continue
                    with self.subTest(version=version, negative=row['id']):
                        code, output = invoke(row, ['--help'])
                        report['commands'].append({'id': row['id'], 'argv': row['argv'],
                                                   'exit': code, 'mode': 'expected-parser-rejection'})
                        self.assertEqual(code, 2, output)
                        self.assertIn(row['error'], output)
                if version == 'feature':
                    # The pinned --preview/no-host/no-confirm branch only loads
                    # the description and compiles a plan. HostFacts are lexical
                    # fixtures, not qualification of an actual Python runtime.
                    description = json.loads((root / 'install-description.json').read_text())
                    env['CAPYCTL_INSTALL_PYTHON_VERSION'] = description['python']['version']
                    env['CAPYCTL_INSTALL_PYTHON_EXECUTABLE'] = str(root / 'envs/sglang/bin/python3')
                    for row in CATALOG['inert_spec_previews']:
                        with self.subTest(inert_spec=row['id']):
                            self.assertEqual(row['argv'][:3], ['engine', 'install', '--file'])
                            self.assertEqual(row['argv'][4:], ['--preview', '--format', 'json'])
                            code, output = invoke(row)
                            report['commands'].append({
                                'id': row['id'], 'argv': row['argv'], 'exit': code,
                                'spec_sha256': sha256(Path(expand([row['argv'][3]])[0])),
                                'mode': 'inert-local-spec-preview',
                            })
                            self.assertEqual(code, row['expected_exit'], output)
                            result = json.loads(output)
                            if row['expected_exit'] == 0:
                                self.assertEqual(result['spec']['python']['version'], '3.12.12')
                            else:
                                self.assertIn(row['error'], result['message'])
                    self.assertEqual(list((root / 'state').iterdir()), [])
                    self.assertFalse((Path(env['XDG_DATA_HOME']) / 'capyctl/engine-installs').exists())
            finally:
                if os.environ.get('RENTAL_CLI_RESULTS'):
                    Path(os.environ['RENTAL_CLI_RESULTS']).write_text(json.dumps(REPORT, indent=2) + '\n')

    def test_old_0_1_12(self):
        self.check_version('0.1.12')

    def test_fallback_0_2_0(self):
        self.check_version('0.2.0')

    def test_release_0_2_1(self):
        self.check_version('0.2.1')

    def test_release_0_2_2(self):
        self.check_version('0.2.2')

    def test_feature(self):
        self.check_version('feature')


if __name__ == '__main__':
    unittest.main()
