#!/usr/bin/env python3
"""Offline tests for Developer ID signing in native-package.py (no Apple tools run)."""
import base64
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import plistlib
import secrets
import shlex
import signal
import stat
import string
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import apple_signing  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
MACHO = bytes.fromhex('cffaedfe')
LOGIN_KEYCHAIN = '/Users/fixture/Library/Keychains/login.keychain-db'
STAGES = ('submit', 'staple', 'validate', 'spctl')
# Runs one signing session in a child process and blocks mid-session until signalled.
SIGNAL_CHILD = r"""
import json, sys, time
from pathlib import Path
from unittest.mock import patch
sys.path.insert(0, sys.argv[1])
import apple_signing, test_apple_signing
environment = json.loads(Path(sys.argv[2]).read_text())
calls = Path(sys.argv[3])
fake = test_apple_signing.FakeApple(environment, [])
def run(argv, input=None, **kwargs):
    with calls.open('a') as stream:
        stream.write(json.dumps([str(arg) for arg in argv]) + '\n')
    if argv[0] == 'codesign':
        print('ready', flush=True)
        time.sleep(60)
    return fake(argv, input=input, **kwargs)
with patch.object(apple_signing.subprocess, 'run', side_effect=run):
    credentials = apple_signing.load_credentials(environment)
    with apple_signing.DeveloperIdSigner(credentials, temp_parent=sys.argv[4], log=lambda *a, **k: None) as signer:
        signer.codesign(signer.root / 'fixture')
print('not interrupted', flush=True)
sys.exit(3)
"""


def synthetic_environment():
    """Random, runtime-built credentials: nothing secret-shaped lives in this file."""
    alphabet = string.ascii_uppercase + string.digits
    team = ''.join(secrets.choice(alphabet) for _ in range(10))
    p8 = apple_signing.P8_MARKER + b'\n' + base64.b64encode(secrets.token_bytes(48)) + b'\n'
    return {
        'APPLE_TEAM_ID': team,
        'APPLE_DEVELOPER_ID_IDENTITY': f'Developer ID Application: Synthetic {secrets.token_hex(4)} ({team})',
        'APPLE_DEVELOPER_ID_P12_BASE64': base64.b64encode(b'\x30' + secrets.token_bytes(64)).decode(),
        # Spaces, quotes and backslashes exercise the security -i quoting.
        'APPLE_DEVELOPER_ID_P12_PASSWORD': f'{secrets.token_hex(6)} "q\'\\{secrets.token_hex(6)}',
        'APPLE_ASC_KEY_ID': ''.join(secrets.choice(alphabet) for _ in range(10)),
        'APPLE_ASC_ISSUER_ID': str(uuid.uuid4()),
        'APPLE_ASC_API_KEY_P8_BASE64': base64.b64encode(p8).decode(),
    }


class FakeApple:
    """Stands in for subprocess.run inside apple_signing and records every call."""

    def __init__(self, environment, events, statuses=('Accepted', 'Accepted'), fail=None,
                 submit_codes=(), before_create=None, after_create=None, search_list=(LOGIN_KEYCHAIN,)):
        self.environment = environment
        self.events = events
        self.statuses = list(statuses)
        self.submit_codes = list(submit_codes)
        self.fail = fail
        self.before_create = before_create
        self.after_create = after_create
        self.search_list = list(search_list)
        self.calls = []
        # (argv, environment the child would see) for every process started.
        self.environments = []
        self.keychain_password = None
        self.permissions = {}

    def __call__(self, argv, input=None, **kwargs):
        argv = [str(arg) for arg in argv]
        self.calls.append((list(argv), input))
        self.environments.append((argv, dict(kwargs['env'] if kwargs.get('env') is not None else os.environ)))
        words = shlex.split(input) if input else []
        key = ' '.join(argv[:3]) if argv[0] == 'xcrun' else argv[0]
        target = argv[3] if argv[0] == 'xcrun' else argv[-1]
        self.events.append((key, words[0] if words else (argv[1] if len(argv) > 1 else ''), target))
        stdout = stderr = ''
        returncode = 0
        if self.fail and self.fail(argv, words):
            return subprocess.CompletedProcess(argv, 1, '', 'failed for ' + self.environment['APPLE_ASC_KEY_ID'])
        if argv[-1] == '--build-info':
            stdout = json.dumps({'version': '0.0.1', 'debug_assertions': False, 'features': ['custom-protocol']})
        elif words[:1] == ['create-keychain']:
            self.keychain_password = words[2]
            if self.before_create:
                self.before_create()
            Path(words[-1]).write_bytes(b'keychain')
            # Like security(1), creating a keychain also adds it to the search list.
            self.search_list.append(words[-1])
            if self.after_create:
                self.after_create()
        elif words[:1] == ['import']:
            p12 = Path(words[1])
            self.permissions = {'root': stat.S_IMODE(p12.parent.stat().st_mode),
                                'p12': stat.S_IMODE(p12.stat().st_mode),
                                'p8': stat.S_IMODE(next(p12.parent.glob('*.p8')).stat().st_mode),
                                'keychain': stat.S_IMODE(Path(words[3]).stat().st_mode)}
        elif argv[:2] == ['security', 'list-keychains'] and '-s' not in argv:
            stdout = ''.join(f'    "{entry}"\n' for entry in self.search_list)
        elif argv[:2] == ['security', 'list-keychains']:
            self.search_list = argv[argv.index('-s') + 1:]
        elif argv[:2] == ['security', 'find-identity']:
            stdout = f'  1) {secrets.token_hex(20).upper()} "{self.environment["APPLE_DEVELOPER_ID_IDENTITY"]}"\n'
        elif argv[:2] == ['security', 'delete-keychain']:
            self.search_list = [entry for entry in self.search_list if entry != argv[-1]]
            if Path(argv[-1]).exists():
                Path(argv[-1]).unlink()
            else:
                returncode, stderr = 50, 'security: SecKeychainDelete: The specified keychain could not be found.'
        elif argv[:2] == ['codesign', '--display']:
            stderr = f'Authority={self.environment["APPLE_DEVELOPER_ID_IDENTITY"]}\n' \
                     f'TeamIdentifier={self.environment["APPLE_TEAM_ID"]}\nflags=0x10000(runtime)\n'
        elif argv[0] == 'codesign':
            stderr = f'{argv[-1]}: signed with {self.environment["APPLE_DEVELOPER_ID_IDENTITY"]}\n'
        elif argv[0] == 'ditto':
            Path(argv[-1]).write_bytes(b'zip')
        elif argv[:3] == ['xcrun', 'notarytool', 'submit']:
            status = self.statuses.pop(0)
            returncode = self.submit_codes.pop(0) if self.submit_codes else 0
            stdout = status if status.startswith('<') else json.dumps(
                {'id': str(uuid.uuid4()), 'status': status, 'message': 'fixture'})
        elif argv[:3] == ['xcrun', 'notarytool', 'log']:
            stdout = json.dumps({'issues': [{'severity': 'error', 'path': 'vectorAIz.app/Contents/MacOS/x',
                                             'message': 'unsigned ' + self.environment['APPLE_ASC_KEY_ID']}]})
        return subprocess.CompletedProcess(argv, returncode, stdout, stderr)

    def argv_text(self):
        return '\n'.join(' '.join(map(str, argv)) for argv, _ in self.calls)


def secret_values(environment, fake=None):
    values = list(environment.values())
    for name in ('APPLE_DEVELOPER_ID_P12_BASE64', 'APPLE_ASC_API_KEY_P8_BASE64'):
        try:
            values.append(base64.b64decode(environment.get(name, ''), validate=True).decode('latin-1'))
        except ValueError:
            pass
    if fake and fake.keychain_password:
        values.append(fake.keychain_password)
    return values


def package_module():
    spec = importlib.util.spec_from_file_location('package', ROOT / 'scripts/native-package.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def make_app(root, profile='debug'):
    app = root / f'target/{profile}/bundle/macos/vectorAIz.app'
    files = {'Contents/MacOS/vectoraiz': 0o755, 'Contents/MacOS/vectoraiz-cli': 0o755,
             'Contents/MacOS/vz-parser-worker': 0o755, 'Contents/MacOS/vectoraiz-mcp': 0o755,
             'Contents/MacOS/vz-vision-ocr': 0o755,
             'Contents/Resources/assets/pdfium/lib/libpdfium.dylib': 0o644}
    for name, mode in files.items():
        path = app / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(MACHO + b'fixture')
        path.chmod(mode)
    (app / 'Contents/Info.plist').write_text('not mach-o')
    (root / 'THIRD_PARTY_NOTICES').write_text('notices')
    (root / 'Cargo.toml').write_text('[workspace.package]\nversion="0.0.1"\n')
    config = root / 'app/src-tauri/tauri.conf.json'
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text('{"plugins":{"updater":{"pubkey":"public-fixture"}}}')
    (config.parent / 'entitlements.plist').write_bytes((ROOT / 'app/src-tauri/entitlements.plist').read_bytes())
    return app


def apple_free_environment(extra=None):
    environment = {name: value for name, value in os.environ.items()
                   if not name.startswith('APPLE_')}
    environment['SOURCE_SHA'] = 'a' * 40
    environment.update(extra or {})
    return environment


class Harness(unittest.TestCase):
    def collect(self, root, flags=(), environment=None, fake=None, events=None, real_build_info=False,
                package_environments=None):
        package = package_module()
        events = [] if events is None else events
        package_environments = [] if package_environments is None else package_environments

        def run_package(*args, **kwargs):
            events.append(('package', *map(str, args[:2])))
            # Record the inherited environment: it must already be scrubbed, even
            # before ``run`` filters it again.
            package_environments.append((list(map(str, args)), dict(kwargs.get('env', os.environ))))
            if args[0] == 'tar':
                Path(args[2]).write_bytes(b'update archive')
            return subprocess.CompletedProcess(args, 0, '', '')

        def dmg(staging, output):
            events.append(('package', 'hdiutil', 'create'))
            package_environments.append((['hdiutil', 'create'], dict(os.environ)))
            output.write_bytes(b'dmg')

        build_info = contextlib.nullcontext() if real_build_info else \
            patch.object(package, 'desktop_build_info', return_value={'version': '0.0.1'})
        with patch.object(package, 'ROOT', root), \
                patch.object(package.platform, 'system', return_value='Darwin'), \
                patch.object(package.platform, 'machine', return_value='arm64'), \
                patch.dict(os.environ, environment or apple_free_environment(), clear=True), \
                patch.object(package, 'run', side_effect=run_package) as run, \
                patch.object(package, 'create_dmg', side_effect=dmg), build_info, \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake) as apple_run, \
                patch.object(sys, 'argv', ['native-package.py', 'collect', *flags]):
            package.main()
        return run, apple_run


class SigningModeTests(unittest.TestCase):
    def test_default_env_and_cli_precedence(self):
        self.assertEqual(apple_signing.signing_mode(None, {}), 'adhoc')
        self.assertEqual(apple_signing.signing_mode(None, {'APPLE_SIGNING_MODE': 'adhoc'}), 'adhoc')
        self.assertEqual(apple_signing.signing_mode(None, {'APPLE_SIGNING_MODE': 'developer-id'}), 'developer-id')
        self.assertEqual(apple_signing.signing_mode('adhoc', {'APPLE_SIGNING_MODE': 'developer-id'}), 'adhoc')
        # Credentials alone never switch the mode.
        self.assertEqual(apple_signing.signing_mode(None, synthetic_environment()), 'adhoc')
        with self.assertRaisesRegex(SystemExit, 'APPLE_SIGNING_MODE must be one of'):
            apple_signing.signing_mode(None, {'APPLE_SIGNING_MODE': 'developer'})

    def test_entitlements_are_minimal_and_never_debuggable(self):
        entitlements = plistlib.loads((ROOT / 'app/src-tauri/entitlements.plist').read_bytes())
        self.assertEqual(entitlements, {})
        self.assertNotIn('com.apple.security.get-task-allow', entitlements)


class AdhocTests(Harness):
    def test_adhoc_default_preserves_existing_signing_even_with_credentials_present(self):
        for environment in (apple_free_environment(), apple_free_environment(synthetic_environment()),
                            apple_free_environment({'APPLE_SIGNING_MODE': 'adhoc'})):
            with self.subTest(mode=environment.get('APPLE_SIGNING_MODE')), \
                    tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(io.StringIO()):
                root = Path(temporary)
                app = make_app(root)
                run, apple_run = self.collect(root, environment=environment)
                apple_run.assert_not_called()
                codesign = [call.args for call in run.call_args_list if call.args[0] == 'codesign']
                leaves = sorted((path for path in app.rglob('*') if path.is_file()
                                 and path.read_bytes()[:4] == MACHO),
                                key=lambda p: (-len(p.parts), str(p)))
                self.assertEqual(codesign, [*[('codesign', '--force', '--sign', '-', leaf) for leaf in leaves],
                                            ('codesign', '--force', '--sign', '-', app),
                                            ('codesign', '--verify', '--deep', '--strict', '--verbose=2', app)])
                manifest = json.loads((root / 'target/stage1/build-aarch64-apple-darwin.json').read_text())
                self.assertEqual(manifest['macos_signing'], 'adhoc')

    def test_sign_flag_is_collect_only(self):
        package = package_module()
        with patch.object(sys, 'argv', ['native-package.py', 'prepare', '--sign', 'developer-id']), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            package.main()


class FailClosedTests(Harness):
    def assert_refused(self, environment, pattern):
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(output), \
                contextlib.redirect_stderr(output):
            root = Path(temporary)
            make_app(root)
            stale = root / 'target/stage1/stale.dmg'
            stale.parent.mkdir(parents=True)
            stale.write_bytes(b'old')
            with self.assertRaisesRegex(SystemExit, pattern) as raised:
                self.collect(root, ['--sign', 'developer-id'], apple_free_environment(environment),
                             fake=FakeApple(environment, []))
            self.assertTrue(stale.exists(), 'outputs must not be touched before credentials validate')
        text = str(raised.exception) + output.getvalue()
        for value in secret_values({key: value for key, value in environment.items() if value.strip()}):
            if len(value) >= 8:
                self.assertNotIn(value, text)
        return raised

    def test_each_missing_or_empty_variable_fails_without_adhoc_fallback(self):
        for name in apple_signing.REQUIRED_ENV:
            for broken in (None, '', '   '):
                with self.subTest(name=name, value=broken):
                    environment = synthetic_environment()
                    if broken is None:
                        del environment[name]
                    else:
                        environment[name] = broken
                    self.assert_refused(environment, f'{name}.*refusing to fall back')

    def test_env_selected_mode_also_fails_closed(self):
        environment = synthetic_environment()
        del environment['APPLE_ASC_KEY_ID']
        environment['APPLE_SIGNING_MODE'] = 'developer-id'
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(output):
            root = Path(temporary)
            make_app(root)
            with self.assertRaisesRegex(SystemExit, 'APPLE_ASC_KEY_ID'):
                self.collect(root, environment=apple_free_environment(environment))

    def test_malformed_values_fail_closed(self):
        cases = {
            'APPLE_DEVELOPER_ID_P12_BASE64': ('%%not-base64%%', 'APPLE_DEVELOPER_ID_P12_BASE64 is not valid base64'),
            'APPLE_ASC_API_KEY_P8_BASE64': ('YWJj*', 'APPLE_ASC_API_KEY_P8_BASE64 is not valid base64'),
            'APPLE_TEAM_ID': ('short', 'APPLE_TEAM_ID must be'),
            'APPLE_ASC_ISSUER_ID': ('not-a-uuid', 'APPLE_ASC_ISSUER_ID must be'),
            'APPLE_ASC_KEY_ID': ('lower-case', 'APPLE_ASC_KEY_ID must be'),
            'APPLE_DEVELOPER_ID_IDENTITY': ('Apple Development: Someone', 'APPLE_DEVELOPER_ID_IDENTITY must be'),
            'APPLE_DEVELOPER_ID_P12_PASSWORD': (f'{secrets.token_hex(4)}\n{secrets.token_hex(4)}',
                                                'unsupported control character'),
        }
        for name, (value, pattern) in cases.items():
            with self.subTest(name=name):
                environment = synthetic_environment()
                environment[name] = value
                self.assert_refused(environment, pattern)
        with self.subTest('p12 that is not DER'):
            environment = synthetic_environment()
            environment['APPLE_DEVELOPER_ID_P12_BASE64'] = base64.b64encode(b'\x01' + secrets.token_bytes(8)).decode()
            self.assert_refused(environment, 'does not decode to a PKCS#12')
        with self.subTest('p8 without a private key'):
            environment = synthetic_environment()
            environment['APPLE_ASC_API_KEY_P8_BASE64'] = base64.b64encode(secrets.token_bytes(32)).decode()
            self.assert_refused(environment, 'does not decode to a .p8')


class KeychainLifecycleTests(unittest.TestCase):
    def session(self, fake, environment, temporary):
        credentials = apple_signing.load_credentials(environment)
        return apple_signing.DeveloperIdSigner(credentials, temp_parent=temporary)

    def assert_cleaned(self, signer_root, fake, original_entries):
        self.assertFalse(signer_root.exists(), 'temporary keychain directory must be removed')
        deleted = [argv for argv, _ in fake.calls if argv[:2] == ['security', 'delete-keychain']]
        self.assertEqual(len(deleted), 1)
        restored = [argv for argv, _ in fake.calls if argv[:2] == ['security', 'list-keychains'] and '-s' in argv]
        self.assertEqual(restored[-1], ['security', 'list-keychains', '-d', 'user', '-s', *original_entries])

    def test_private_files_and_keychain_are_0600_in_0700_dir_and_removed(self):
        environment = synthetic_environment()
        fake = FakeApple(environment, [])
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(output), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            with self.session(fake, environment, temporary) as signer:
                root = signer.root
                self.assertTrue(signer.keychain.exists())
                self.assertFalse((root / 'developer-id.p12').exists(), '.p12 is removed right after import')
                self.assertEqual(stat.S_IMODE(signer.api_key.stat().st_mode), 0o600)
            self.assertEqual(fake.permissions, {'root': 0o700, 'p12': 0o600, 'p8': 0o600, 'keychain': 0o600})
            self.assert_cleaned(root, fake, ['/Users/fixture/Library/Keychains/login.keychain-db'])
            self.assertEqual(os.listdir(temporary), [])
        # Passwords only travel on stdin; credentials never appear in argv or output.
        argv_text = fake.argv_text()
        for value in (environment['APPLE_DEVELOPER_ID_P12_PASSWORD'], fake.keychain_password,
                      environment['APPLE_DEVELOPER_ID_P12_BASE64'], environment['APPLE_ASC_API_KEY_P8_BASE64']):
            self.assertNotIn(value, argv_text)
        stdin = [words for _, words in fake.calls if words]
        self.assertTrue(any(environment['APPLE_DEVELOPER_ID_P12_PASSWORD'] in shlex.split(text)
                            for text in stdin), 'p12 password must round-trip through security -i quoting')
        import_line = shlex.split(next(text for text in stdin if text.startswith('import')))
        for tool in apple_signing.CODESIGN_TOOLS:
            self.assertIn(['-T', tool], [import_line[i:i + 2] for i in range(len(import_line))])
        partition = shlex.split(next(text for text in stdin if text.startswith('set-key-partition-list')))
        self.assertEqual(partition[1:4], ['-S', 'apple-tool:,apple:,codesign:', '-s'])
        for value in secret_values(environment, fake):
            self.assertNotIn(value, output.getvalue())

    def test_cleanup_runs_on_mid_run_exception(self):
        environment = synthetic_environment()
        fake = FakeApple(environment, [])
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(io.StringIO()), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, 'boom'):
                with self.session(fake, environment, temporary) as signer:
                    root = signer.root
                    raise RuntimeError('boom')
            self.assert_cleaned(root, fake, ['/Users/fixture/Library/Keychains/login.keychain-db'])
            self.assertEqual(os.listdir(temporary), [])

    def test_cleanup_runs_when_setup_fails(self):
        environment = synthetic_environment()
        fake = FakeApple(environment, [], fail=lambda argv, words: words[:1] == ['set-key-partition-list'])
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(output), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            with self.assertRaisesRegex(SystemExit, 'partition list failed with exit status 1') as raised:
                with self.session(fake, environment, temporary):
                    self.fail('session must not open')
            self.assertEqual(os.listdir(temporary), [])
        self.assertEqual(sum(argv[:2] == ['security', 'delete-keychain'] for argv, _ in fake.calls), 1)
        text = str(raised.exception) + output.getvalue()
        for value in secret_values(environment, fake):
            self.assertNotIn(value, text)

    def test_signal_handlers_are_installed_only_during_the_session(self):
        environment = synthetic_environment()
        fake = FakeApple(environment, [])
        before = {name: signal.getsignal(getattr(signal, name)) for name in apple_signing.CLEANUP_SIGNALS}
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(io.StringIO()), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, 'boom'):
                with self.session(fake, environment, temporary) as signer:
                    for name in apple_signing.CLEANUP_SIGNALS:
                        self.assertEqual(signal.getsignal(getattr(signal, name)), signer._on_signal)
                    raise RuntimeError('boom')
        after = {name: signal.getsignal(getattr(signal, name)) for name in apple_signing.CLEANUP_SIGNALS}
        self.assertEqual(after, before)

    def test_sigterm_and_sighup_mid_session_clean_up_and_exit_128_plus_signum(self):
        for signum, code in ((signal.SIGTERM, 143), (signal.SIGHUP, 129)):
            with self.subTest(signal=signal.Signals(signum).name), tempfile.TemporaryDirectory() as temporary:
                temporary = Path(temporary)
                parent = temporary / 'parent'
                parent.mkdir()
                environment_file = temporary / 'environment.json'
                environment_file.write_text(json.dumps(synthetic_environment()))
                calls_file = temporary / 'calls.jsonl'
                child = subprocess.Popen(
                    [sys.executable, '-c', SIGNAL_CHILD, str(Path(__file__).resolve().parent),
                     str(environment_file), str(calls_file), str(parent)],
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                try:
                    self.assertEqual(child.stdout.readline(), 'ready\n')
                    self.assertTrue(list(parent.glob('vz-apple-signing-*')), 'session must be open')
                    child.send_signal(signum)
                    stdout, stderr = child.communicate(timeout=30)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate()
                self.assertEqual(child.returncode, code, stderr)
                self.assertNotIn('not interrupted', stdout)
                self.assertEqual(list(parent.glob('vz-apple-signing-*')), [])
                self.assertEqual(os.listdir(parent), [])
                calls = [json.loads(line) for line in calls_file.read_text().splitlines()]
                blocked = next(index for index, argv in enumerate(calls) if argv[0] == 'codesign')
                after = calls[blocked + 1:]
                self.assertIn(['security', 'list-keychains', '-d', 'user', '-s',
                               '/Users/fixture/Library/Keychains/login.keychain-db'], after)
                self.assertEqual(sum(argv[:2] == ['security', 'delete-keychain'] for argv in after), 1)

    def test_overlong_security_line_is_refused_before_security_runs(self):
        environment = synthetic_environment()
        password = secrets.token_hex(2500)
        environment['APPLE_DEVELOPER_ID_P12_PASSWORD'] = password
        fake = FakeApple(environment, [])
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(output), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake) as run:
            signer = self.session(fake, environment, temporary)
            with self.assertRaises(SystemExit) as direct:
                signer.security('Developer ID certificate import', apple_signing._Bare('import'),
                                '/tmp/fixture.p12', apple_signing._Bare('-P'), password)
            run.assert_not_called()
            with self.assertRaises(SystemExit) as session:
                with self.session(fake, environment, temporary):
                    self.fail('session must not open')
            self.assertEqual(os.listdir(temporary), [])
        self.assertFalse([words for _, words in fake.calls if words and words.startswith('import')],
                         'security must never receive the overlong import line')
        self.assertEqual(sum(argv[:2] == ['security', 'delete-keychain'] for argv, _ in fake.calls), 1)
        for error in (direct.exception, session.exception):
            self.assertEqual(str(error), 'Developer ID certificate import failed: the security command line '
                                         'exceeds 4000 bytes (credential value too long)')
        text = str(direct.exception) + str(session.exception) + output.getvalue()
        for start in range(0, len(password) - 8):
            self.assertNotIn(password[start:start + 8], text)

    def test_staple_retries_briefly_then_fails_closed(self):
        environment = synthetic_environment()
        for failures, succeeds in ((1, True), (3, False)):
            with self.subTest(failures=failures):
                remaining = [failures]

                def fail(argv, words):
                    if argv[:3] == ['xcrun', 'stapler', 'staple'] and remaining[0]:
                        remaining[0] -= 1
                        return True
                    return False
                fake = FakeApple(environment, [], fail=fail)
                with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(io.StringIO()), \
                        patch.object(apple_signing.subprocess, 'run', side_effect=fake), \
                        patch.object(apple_signing.time, 'sleep') as sleep:
                    with self.session(fake, environment, temporary) as signer:
                        if succeeds:
                            signer.staple(Path(temporary) / 'vectorAIz.app')
                        else:
                            with self.assertRaisesRegex(SystemExit, 'Stapling vectorAIz.app failed'):
                                signer.staple(Path(temporary) / 'vectorAIz.app')
                staples = [argv for argv, _ in fake.calls if argv[:3] == ['xcrun', 'stapler', 'staple']]
                self.assertEqual(len(staples), 2 if succeeds else 3)
                self.assertEqual(sleep.call_count, len(staples) - 1)
                validated = any(argv[:3] == ['xcrun', 'stapler', 'validate'] for argv, _ in fake.calls)
                self.assertEqual(validated, succeeds)


class DeveloperIdCollectTests(Harness):
    def run_collect(self, statuses=('Accepted', 'Accepted'), profile='debug', submit_codes=()):
        environment = synthetic_environment()
        events = []
        fake = FakeApple(environment, events, statuses, submit_codes=submit_codes)
        output = io.StringIO()
        flags = ['--sign', 'developer-id', *(['--profile', profile] if profile == 'release' else [])]
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        app = make_app(root, profile)
        error = None
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output), \
                patch.object(tempfile, 'tempdir', temporary.name):
            try:
                self.collect(root, flags, apple_free_environment(environment), fake, events)
            except SystemExit as raised:
                error = raised
        text = output.getvalue() + (str(error) if error else '')
        for value in secret_values(environment, fake):
            self.assertNotIn(value, text)
        self.assertEqual(sorted(p.name for p in root.iterdir() if p.name.startswith('vz-apple-signing-')), [])
        self.assertEqual(sum(argv[:2] == ['security', 'delete-keychain'] for argv, _ in fake.calls), 1)
        return root, app, fake, events, error, text

    def test_signs_inside_out_with_hardened_runtime_then_notarizes_staples_and_assesses(self):
        root, app, fake, events, error, text = self.run_collect()
        self.assertIsNone(error)
        identity = fake.environment['APPLE_DEVELOPER_ID_IDENTITY']
        signs = [argv for argv, _ in fake.calls if argv[0] == 'codesign' and '--sign' in argv]
        targets = [Path(argv[-1]) for argv in signs]
        dmg = root / 'target/stage1/vectorAIz_0.0.1_aarch64.dmg'
        self.assertEqual(targets[-2:], [app, dmg])
        leaves = targets[:-2]
        self.assertEqual(set(leaves), {path for path in app.rglob('*') if path.is_file()
                                       and path.read_bytes()[:4] == MACHO})
        self.assertEqual(leaves[0], app / 'Contents/Resources/assets/pdfium/lib/libpdfium.dylib')
        entitlements = str(root / 'app/src-tauri/entitlements.plist')
        for argv in signs:
            self.assertEqual(argv[:3], ['codesign', '--force', '--timestamp'])
            self.assertEqual(argv[argv.index('--sign') + 1], identity)
            self.assertEqual(Path(argv[argv.index('--keychain') + 1]).name, 'vz-signing.keychain-db')
            target = Path(argv[-1])
            if target == dmg:
                self.assertNotIn('--options', argv)
                self.assertNotIn('--entitlements', argv)
                continue
            self.assertEqual(argv[argv.index('--options') + 1], 'runtime')
            if target.suffix == '.dylib':
                self.assertNotIn('--entitlements', argv)
            else:
                self.assertEqual(argv[argv.index('--entitlements') + 1], entitlements)
        self.assertNotIn('-', [argv[argv.index('--sign') + 1] for argv in signs])
        for name in ('vz-parser-worker', 'vectoraiz-mcp', 'vectoraiz-cli', 'vz-vision-ocr', 'vectoraiz'):
            self.assertIn(app / 'Contents/MacOS' / name, leaves)

        flow = [(event[0], Path(event[2]).name if event[0] != 'package' else event[1]) for event in events
                if event[0] in ('ditto', 'xcrun notarytool submit', 'xcrun stapler staple',
                                'xcrun stapler validate', 'spctl')
                or (event[0] == 'package' and event[1] in ('tar', 'hdiutil'))
                or (event[0] == 'codesign' and event[1] == '--force'
                    and Path(event[2]).suffix in ('.app', '.dmg'))]
        self.assertEqual(flow, [
            ('codesign', 'vectorAIz.app'),
            ('ditto', 'vectorAIz-notarize.zip'),
            ('xcrun notarytool submit', 'vectorAIz-notarize.zip'),
            ('xcrun stapler staple', 'vectorAIz.app'),
            ('xcrun stapler validate', 'vectorAIz.app'),
            ('spctl', 'vectorAIz.app'),
            ('package', 'tar'),
            ('package', 'hdiutil'),
            ('codesign', 'vectorAIz_0.0.1_aarch64.dmg'),
            ('xcrun notarytool submit', 'vectorAIz_0.0.1_aarch64.dmg'),
            ('xcrun stapler staple', 'vectorAIz_0.0.1_aarch64.dmg'),
            ('xcrun stapler validate', 'vectorAIz_0.0.1_aarch64.dmg'),
            ('spctl', 'vectorAIz_0.0.1_aarch64.dmg'),
        ])
        submit = next(argv for argv, _ in fake.calls if argv[:3] == ['xcrun', 'notarytool', 'submit'])
        self.assertEqual(submit[4:], ['--key', submit[5], '--key-id', fake.environment['APPLE_ASC_KEY_ID'],
                                      '--issuer', fake.environment['APPLE_ASC_ISSUER_ID'],
                                      '--wait', '--output-format', 'json'])
        self.assertTrue(submit[5].endswith('.p8'))
        spctl = [argv for argv, _ in fake.calls if argv[0] == 'spctl']
        self.assertEqual(spctl[0][1:5], ['--assess', '--type', 'execute', '--verbose=4'])
        self.assertEqual(spctl[1][1:6], ['--assess', '--type', 'open', '--context', 'context:primary-signature'])
        manifest = json.loads((root / 'target/stage1/build-aarch64-apple-darwin.json').read_text())
        self.assertEqual(manifest['macos_signing'], 'developer-id')
        self.assertIn('status Accepted', text)
        self.assertIn('<redacted>', text)

    def test_release_profile_signs_too(self):
        root, _, _, _, error, _ = self.run_collect(profile='release')
        self.assertIsNone(error)
        manifest = json.loads((root / 'target/stage1-release/build-aarch64-apple-darwin.json').read_text())
        self.assertEqual(manifest['macos_signing'], 'developer-id')

    def test_notarization_rejects_anything_but_accepted(self):
        for status in ('Invalid', 'Rejected', 'In Progress', 'accepted', '<not json>'):
            with self.subTest(status=status):
                root, _, fake, events, error, text = self.run_collect(statuses=(status,))
                self.assertIsInstance(error, SystemExit)
                self.assertRegex(str(error), 'not accepted|returned no status')
                kinds = [event[0] for event in events]
                self.assertNotIn('xcrun stapler staple', kinds)
                self.assertNotIn('tar', [event[1] for event in events if event[0] == 'package'])
                self.assertFalse((root / 'target/stage1/build-aarch64-apple-darwin.json').exists())
                if not status.startswith('<'):
                    self.assertIn('Notary issue: error', text)

    def test_nonzero_notarytool_exit_fails_closed_even_when_accepted(self):
        root, _, fake, events, error, text = self.run_collect(statuses=('Accepted',), submit_codes=(1,))
        self.assertIsInstance(error, SystemExit)
        self.assertEqual(str(error), 'Notarization of vectorAIz-notarize.zip was not accepted '
                                     '(status Accepted, exit status 1)')
        kinds = [event[0] for event in events]
        self.assertNotIn('xcrun stapler staple', kinds)
        self.assertIn('xcrun notarytool log', kinds, 'issues are still collected on failure')
        self.assertIn('Notary issue: error', text)
        self.assertFalse((root / 'target/stage1/build-aarch64-apple-darwin.json').exists())

    def test_dmg_notarization_failure_still_cleans_up(self):
        _, _, fake, events, error, _ = self.run_collect(statuses=('Accepted', 'Invalid'))
        self.assertRegex(str(error), 'vectorAIz_0.0.1_aarch64.dmg was not accepted')
        self.assertEqual([event[2].rsplit('/', 1)[-1] for event in events if event[0] == 'xcrun stapler staple'],
                         ['vectorAIz.app'])


def assert_no_signing_variables(test, environments):
    test.assertTrue(environments)
    for argv, environment in environments:
        leaked = sorted(set(environment) & set(apple_signing.REQUIRED_ENV))
        test.assertEqual(leaked, [], f'{argv[:3]} inherits {leaked}')


class EnvironmentIsolationTests(Harness):
    def test_every_child_process_including_build_info_gets_no_signing_variables(self):
        for flags in (['--sign', 'developer-id'], []):
            with self.subTest(flags=flags), tempfile.TemporaryDirectory() as temporary, \
                    contextlib.redirect_stdout(io.StringIO()), patch.object(tempfile, 'tempdir', temporary):
                root = Path(temporary)
                app = make_app(root, 'release')
                environment = synthetic_environment()
                fake = FakeApple(environment, [])
                package_environments = []
                self.collect(root, [*flags, '--profile', 'release'],
                             apple_free_environment({**environment, 'VZ_ORDINARY_BUILD_VARIABLE': 'kept'}),
                             fake, real_build_info=True, package_environments=package_environments)
                # The real desktop_build_info ran the packaged app through the mocked subprocess.
                build_info = [(argv, env) for argv, env in fake.environments if argv[-1] == '--build-info']
                self.assertEqual([argv for argv, _ in build_info],
                                 [[str(app.resolve() / 'Contents/MacOS/vectoraiz'), '--build-info']])
                manifest = json.loads((root / 'target/stage1-release/build-aarch64-apple-darwin.json').read_text())
                self.assertEqual(manifest['desktop_build']['version'], '0.0.1')
                everything = fake.environments + package_environments
                assert_no_signing_variables(self, everything)
                for _, child in everything:
                    self.assertEqual(child.get('VZ_ORDINARY_BUILD_VARIABLE'), 'kept')
                    self.assertEqual(child.get('SOURCE_SHA'), 'a' * 40)
                tools = {argv[0] if argv[0] != 'xcrun' else ' '.join(argv[:2]) for argv, _ in everything}
                tools.discard(str(app.resolve() / 'Contents/MacOS/vectoraiz'))
                expected = {'tar', 'hdiutil'} | ({'security', 'codesign', 'ditto', 'xcrun notarytool',
                                                  'xcrun stapler', 'spctl'} if flags else {'codesign'})
                self.assertEqual(tools, expected)
                if flags:
                    # Signing tools receive only their specific non-secret arguments or temp-file paths.
                    submit = next(argv for argv, _ in fake.calls if argv[:3] == ['xcrun', 'notarytool', 'submit'])
                    self.assertTrue(submit[submit.index('--key') + 1].endswith('.p8'))
                for name in ('APPLE_DEVELOPER_ID_P12_PASSWORD', 'APPLE_DEVELOPER_ID_P12_BASE64',
                             'APPLE_ASC_API_KEY_P8_BASE64'):
                    self.assertNotIn(environment[name], fake.argv_text())
                if fake.keychain_password:
                    self.assertNotIn(fake.keychain_password, fake.argv_text())

    def test_package_run_and_signer_pass_a_sanitized_environment(self):
        package = package_module()
        environment = synthetic_environment()
        with patch.dict(os.environ, {**environment, 'VZ_ORDINARY_BUILD_VARIABLE': 'kept'}), \
                patch.object(package.subprocess, 'run') as run:
            package.run('tar', '-czf', 'out.tar.gz', 'in')
            child = run.call_args.kwargs['env']
            self.assertEqual(child['VZ_ORDINARY_BUILD_VARIABLE'], 'kept')
            self.assertFalse(set(child) & set(apple_signing.REQUIRED_ENV))
            signer = apple_signing.DeveloperIdSigner(apple_signing.load_credentials(environment), log=lambda *a, **k: None)
            run.return_value = subprocess.CompletedProcess([], 0, '', '')
            signer.run(['spctl', '--assess', 'x'], 'probe')
            self.assertFalse(set(run.call_args.kwargs['env']) & set(apple_signing.REQUIRED_ENV))
            scrubbed = dict(os.environ)
            apple_signing.scrub_environment(scrubbed)
            self.assertEqual(scrubbed, apple_signing.child_environment())
            self.assertEqual(scrubbed['VZ_ORDINARY_BUILD_VARIABLE'], 'kept')


def boundary_password():
    """A synthetic 64-character password with a space, quotes and a backslash."""
    base = secrets.token_hex(30)
    password = base[:20] + ' "' + base[20:40] + "\\'" + base[40:]
    assert len(password) == 64
    return password


def password_forms(password):
    quoted = apple_signing._quote(password)
    return {'plain': password, 'quoted': quoted, 'quoted-inner': quoted[1:-1], 'repr': repr(password),
            'json': json.dumps(password), 'shell': shlex.quote(password),
            'escaped': ''.join('\\' + char if not (char.isalnum() or char == '_') else char for char in password)}


class RedactionTests(unittest.TestCase):
    FRAGMENT = 8

    def assert_no_fragments(self, password, text):
        for name, form in password_forms(password).items():
            for start in range(len(form) - self.FRAGMENT + 1):
                fragment = form[start:start + self.FRAGMENT]
                self.assertNotIn(fragment, text, f'{name} fragment {start} leaked')

    def signer(self, password_kind):
        environment = synthetic_environment()
        password = boundary_password()
        if password_kind == 'p12':
            environment['APPLE_DEVELOPER_ID_P12_PASSWORD'] = password
        logs = []
        signer = apple_signing.DeveloperIdSigner(apple_signing.load_credentials(environment),
                                                 log=lambda text, **_: logs.append(text))
        if password_kind == 'keychain':
            signer._password = password
        return signer, password, logs

    def test_password_across_the_truncation_boundary_never_leaks(self):
        limit = apple_signing.OUTPUT_LIMIT
        for kind in ('p12', 'keychain'):
            for name in ('plain', 'quoted', 'escaped', 'repr', 'json', 'shell'):
                with self.subTest(password=kind, form=name):
                    signer, password, logs = self.signer(kind)
                    form = password_forms(password)[name]
                    # Half of the form sits inside the trailing window, half outside it.
                    stderr = 'x' * 500 + form + 'y' * (limit - len(form) // 2)
                    self.assertIn(form[len(form) // 2:], stderr[-limit:])
                    self.assertNotIn(form, stderr[-limit:], 'the old truncate-first order would leak a fragment')
                    result = subprocess.CompletedProcess([], 1, stderr, stderr)
                    with patch.object(apple_signing.subprocess, 'run', return_value=result):
                        with self.assertRaises(SystemExit) as raised:
                            signer.run(['codesign', '--display', 'fixture'], 'Signature inspection', quiet=True)
                        signer.run(['codesign', '--display', 'fixture'], 'Signature inspection', check=False)
                    text = '\n'.join(logs) + str(raised.exception)
                    self.assertIn(apple_signing.REDACTED, '\n'.join(logs))
                    self.assertLessEqual(len(logs[0]), limit)
                    self.assert_no_fragments(password, text)

    def test_exception_messages_redact_before_truncating(self):
        limit = apple_signing.OUTPUT_LIMIT
        for kind in ('p12', 'keychain'):
            for name in ('plain', 'quoted', 'escaped'):
                with self.subTest(password=kind, form=name), tempfile.TemporaryDirectory() as temporary:
                    signer, password, logs = self.signer(kind)
                    signer.root = Path(temporary)
                    signer.api_key = Path(temporary) / 'AuthKey.p8'
                    form = password_forms(password)[name]
                    status = 'z' * 600 + form + 'w' * (limit - len(form) // 2 - len(', exit status 0)'))
                    result = subprocess.CompletedProcess([], 0, json.dumps({'id': 'not-a-uuid', 'status': status}), '')
                    with patch.object(apple_signing.subprocess, 'run', return_value=result):
                        with self.assertRaises(SystemExit) as raised:
                            signer.notarize(Path(temporary) / 'vectorAIz.dmg')
                    message = str(raised.exception)
                    self.assertLessEqual(len(message), limit)
                    self.assertIn(apple_signing.REDACTED, message, 'the secret sat inside the kept window')
                    self.assert_no_fragments(password, message + '\n'.join(logs))

    def test_password_bearing_security_commands_never_show_output(self):
        for kind in ('p12', 'keychain'):
            with self.subTest(password=kind):
                signer, password, logs = self.signer(kind)
                stderr = 'DIAGNOSTIC ' + password[:40] + ' ' + password + ' ' + password[30:]
                result = subprocess.CompletedProcess([], 1, stderr, stderr)
                with patch.object(apple_signing.subprocess, 'run', return_value=result) as run:
                    with self.assertRaises(SystemExit) as raised:
                        signer.security('Developer ID certificate import', apple_signing._Bare('import'),
                                        '/tmp/fixture.p12', apple_signing._Bare('-P'), password)
                self.assertEqual(run.call_args.args[0], ['security', '-i'])
                self.assertEqual(str(raised.exception), 'Developer ID certificate import failed with exit status 1')
                self.assertEqual(logs, [], 'no raw security -i output, not even redacted partial lines')


class KeychainRaceTests(unittest.TestCase):
    def run_interrupted(self, hook):
        environment = synthetic_environment()
        logs = []
        holder = {}
        fake = FakeApple(environment, [], **{hook: lambda: signal.raise_signal(signal.SIGTERM)})
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            signer = apple_signing.DeveloperIdSigner(apple_signing.load_credentials(environment),
                                                     temp_parent=temporary, log=lambda text, **_: logs.append(text))
            with self.assertRaises(SystemExit) as raised:
                with signer:
                    self.fail('session must not open')
            holder['left'] = os.listdir(temporary)
            keychain = signer.keychain
        return fake, logs, raised.exception, keychain, holder['left']

    def test_sigterm_right_after_keychain_creation_still_deletes_it(self):
        fake, logs, error, keychain, left = self.run_interrupted('after_create')
        self.assertEqual(error.code, 128 + signal.SIGTERM)
        deletes = [argv for argv, _ in fake.calls if argv[:2] == ['security', 'delete-keychain']]
        self.assertEqual(deletes, [['security', 'delete-keychain', str(keychain)]])
        self.assertFalse(keychain.exists())
        self.assertNotIn(str(keychain), fake.search_list)
        self.assertEqual(fake.search_list, [LOGIN_KEYCHAIN])
        self.assertEqual(left, [])
        self.assertFalse([text for text in logs if 'Cleanup warning' in text])

    def test_sigterm_before_the_keychain_exists_is_cleaned_up_quietly(self):
        fake, logs, error, keychain, left = self.run_interrupted('before_create')
        self.assertEqual(error.code, 128 + signal.SIGTERM)
        self.assertEqual(sum(argv[:2] == ['security', 'delete-keychain'] for argv, _ in fake.calls), 1)
        self.assertFalse(keychain.exists())
        self.assertEqual(fake.search_list, [LOGIN_KEYCHAIN])
        self.assertEqual(left, [])
        self.assertFalse([text for text in logs if 'Cleanup warning' in text], 'a missing keychain is not an error')

    def test_cleanup_preserves_concurrent_search_list_changes(self):
        environment = synthetic_environment()
        shared = '/Users/fixture/Library/Keychains/shared.keychain-db'
        added = '/Users/fixture/Library/Keychains/added-meanwhile.keychain-db'
        fake = FakeApple(environment, [], search_list=(LOGIN_KEYCHAIN, shared))
        with tempfile.TemporaryDirectory() as temporary, contextlib.redirect_stdout(io.StringIO()), \
                patch.object(apple_signing.subprocess, 'run', side_effect=fake):
            with apple_signing.DeveloperIdSigner(apple_signing.load_credentials(environment),
                                                 temp_parent=temporary) as signer:
                self.assertEqual(fake.search_list, [str(signer.keychain), LOGIN_KEYCHAIN, shared])
                # Another process changes the list during the long notarization window.
                fake.search_list.append(added)
                fake.search_list.remove(shared)
        self.assertEqual(fake.search_list, [LOGIN_KEYCHAIN, added])
        restore = [argv for argv, _ in fake.calls if argv[:2] == ['security', 'list-keychains'] and '-s' in argv]
        self.assertEqual(restore[-1], ['security', 'list-keychains', '-d', 'user', '-s', LOGIN_KEYCHAIN, added])


if __name__ == '__main__':
    unittest.main()
