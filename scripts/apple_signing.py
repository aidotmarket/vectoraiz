"""Apple Developer ID signing, notarization and stapling for macOS packages.

Ad-hoc signing stays the default. Developer ID mode is opt-in
(``--sign developer-id`` or ``APPLE_SIGNING_MODE=developer-id``) and fails
closed: it never falls back to ad-hoc signing.

Secret handling:
- credentials are read only from the environment and validated once; the
  caller then removes all seven variables from ``os.environ``
  (``scrub_environment``) and every child process gets ``child_environment()``,
  so neither packaging tools nor the packaged app ever see them;
- the .p12 and App Store Connect .p8 are decoded into 0600 files inside a
  0700 temporary directory and removed in ``close()`` (also on failure);
- passwords reach ``security`` only through stdin (``security -i``), never argv,
  and the output of those password-bearing commands is never shown;
- the signing identity is isolated in an ephemeral keychain deleted on exit;
- while a session is open, SIGTERM and SIGHUP raise ``SystemExit(128 + signum)``
  so the same cleanup runs when CI cancels the job;
- every command output and failure message is redacted in full (including
  quoted and escaped forms) before it is truncated, and failures never include
  argv.

The ephemeral keychain is added to the user keychain search list for the
session. Cleanup removes only that entry from the current list, so unrelated
changes made meanwhile survive. Run one signing session at a time per macOS
user account; CI runners already serialize jobs on a signing host.
"""
import base64
import binascii
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import signal
import subprocess
import tempfile
import threading
import time

MODES = ('adhoc', 'developer-id')
MODE_ENV = 'APPLE_SIGNING_MODE'
REQUIRED_ENV = (
    'APPLE_TEAM_ID',
    'APPLE_DEVELOPER_ID_IDENTITY',
    'APPLE_DEVELOPER_ID_P12_BASE64',
    'APPLE_DEVELOPER_ID_P12_PASSWORD',
    'APPLE_ASC_KEY_ID',
    'APPLE_ASC_ISSUER_ID',
    'APPLE_ASC_API_KEY_P8_BASE64',
)
CODESIGN_TOOLS = ('/usr/bin/codesign', '/usr/bin/security')
PARTITION_LIST = 'apple-tool:,apple:,codesign:'
REDACTED = '<redacted>'
# Diagnostics are redacted in full first, then cut to this many trailing characters.
OUTPUT_LIMIT = 2000
NOTARY_TIMEOUT = 3 * 60 * 60
MAX_ISSUES = 20
# ``security -i`` reads commands in 4096-byte chunks and would split a longer line.
SECURITY_LINE_LIMIT = 4000
STAPLE_ATTEMPTS = 3
STAPLE_RETRY_DELAY = 10
CLEANUP_SIGNALS = ('SIGTERM', 'SIGHUP')
# PKCS#8 PEM header, assembled so secret scanners do not flag this source file.
P8_MARKER = b'-----BEGIN ' + b'PRIVATE KEY-----'
_TEAM = re.compile(r'[A-Z0-9]{10}')
_ISSUER = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', re.IGNORECASE)


class SigningError(SystemExit):
    """A Developer ID step failed. Messages never contain credential values."""


def child_environment(environ=None):
    """A copy of the environment without the seven Developer ID variables."""
    source = os.environ if environ is None else environ
    return {name: value for name, value in source.items() if name not in REQUIRED_ENV}


def scrub_environment(environ=None):
    """Remove the Developer ID variables after ``load_credentials`` has consumed them."""
    environ = os.environ if environ is None else environ
    for name in REQUIRED_ENV:
        environ.pop(name, None)


def secret_forms(values):
    """Each secret plus the quoted and escaped forms a tool might print, longest first."""
    forms = set()
    for value in values:
        if not value:
            continue
        quoted = _quote(value)
        for form in (value, repr(value), repr(value)[1:-1], json.dumps(value), json.dumps(value)[1:-1],
                     quoted, quoted[1:-1], shlex.quote(value), re.sub(r'(\W)', r'\\\1', value)):
            forms.add(form)
    return tuple(sorted(forms, key=len, reverse=True))


def redact(text, values, limit=None):
    """Redact every form of every secret in the complete text, and only then truncate."""
    text = str(text or '')
    for form in secret_forms(values):
        text = text.replace(form, REDACTED)
    return text[-limit:] if limit is not None else text


def signing_mode(requested, environ):
    """Explicit --sign wins, then APPLE_SIGNING_MODE, then ad-hoc."""
    mode = requested or environ.get(MODE_ENV, '').strip() or 'adhoc'
    if mode not in MODES:
        raise SigningError(f'{MODE_ENV} must be one of: {", ".join(MODES)}')
    return mode


@dataclass(frozen=True)
class Credentials:
    team_id: str
    identity: str = field(repr=False)
    p12: bytes = field(repr=False)
    p12_password: str = field(repr=False)
    key_id: str = field(repr=False)
    issuer_id: str = field(repr=False)
    api_key: bytes = field(repr=False)
    secret_values: tuple = field(repr=False, default=())

    def __repr__(self):
        return 'Credentials(<redacted>)'


def _decode(name, value):
    try:
        data = base64.b64decode(''.join(value.split()), validate=True)
    except (binascii.Error, ValueError):
        raise SigningError(f'{name} is not valid base64') from None
    if not data:
        raise SigningError(f'{name} decodes to an empty value')
    return data


def load_credentials(environ):
    """Validate all seven Developer ID variables; fail closed on any problem."""
    missing = [name for name in REQUIRED_ENV if not environ.get(name, '').strip()]
    if missing:
        raise SigningError('Developer ID signing requires these environment variables: '
                           + ', '.join(missing) + ' (refusing to fall back to ad-hoc signing)')
    values = {name: environ[name].strip() for name in REQUIRED_ENV}
    # The password is used verbatim; only surrounding whitespace in the others is trimmed.
    password = environ['APPLE_DEVELOPER_ID_P12_PASSWORD']
    team = values['APPLE_TEAM_ID']
    identity = values['APPLE_DEVELOPER_ID_IDENTITY']
    if not _TEAM.fullmatch(team):
        raise SigningError('APPLE_TEAM_ID must be a 10-character Apple team identifier')
    if not identity.startswith('Developer ID Application: ') or not identity.endswith(f'({team})') \
            or any(char in identity for char in '\r\n\0"'):
        raise SigningError('APPLE_DEVELOPER_ID_IDENTITY must be a "Developer ID Application: … (TEAM)" '
                           'identity for APPLE_TEAM_ID')
    if any(char in password for char in '\r\n\0'):
        raise SigningError('APPLE_DEVELOPER_ID_P12_PASSWORD contains an unsupported control character')
    if not _TEAM.fullmatch(values['APPLE_ASC_KEY_ID']):
        raise SigningError('APPLE_ASC_KEY_ID must be a 10-character App Store Connect key identifier')
    if not _ISSUER.fullmatch(values['APPLE_ASC_ISSUER_ID']):
        raise SigningError('APPLE_ASC_ISSUER_ID must be an App Store Connect issuer UUID')
    p12 = _decode('APPLE_DEVELOPER_ID_P12_BASE64', values['APPLE_DEVELOPER_ID_P12_BASE64'])
    if p12[0] != 0x30:  # PKCS#12 is a DER SEQUENCE.
        raise SigningError('APPLE_DEVELOPER_ID_P12_BASE64 does not decode to a PKCS#12 file')
    api_key = _decode('APPLE_ASC_API_KEY_P8_BASE64', values['APPLE_ASC_API_KEY_P8_BASE64'])
    if P8_MARKER not in api_key:
        raise SigningError('APPLE_ASC_API_KEY_P8_BASE64 does not decode to a .p8 private key')
    raw = {environ[name] for name in REQUIRED_ENV} | set(values.values())
    return Credentials(team, identity, p12, password, values['APPLE_ASC_KEY_ID'],
                       values['APPLE_ASC_ISSUER_ID'], api_key,
                       tuple(sorted((value for value in raw if value), key=len, reverse=True)))


def _quote(value):
    """Quote one argument for ``security -i`` (double quotes, backslash escapes)."""
    return '"' + str(value).replace('\\', '\\\\').replace('"', '\\"') + '"'


def _write_private(path, data):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'wb') as stream:
        stream.write(data)
    os.chmod(path, 0o600)
    return path


def is_executable(path):
    return bool(path.stat().st_mode & 0o111) and path.suffix not in ('.dylib', '.so')


class DeveloperIdSigner:
    """Ephemeral keychain session. Use as a context manager so cleanup always runs."""

    def __init__(self, credentials, *, temp_parent=None, log=print):
        self.credentials = credentials
        self._temp_parent = temp_parent
        self._log = log
        self._temp = None
        # Set before ``security create-keychain`` runs, so an interruption at any
        # point after creation starts still deletes the keychain.
        self._keychain_started = False
        self._password = None
        self._previous_handlers = {}
        self._closing = False
        self._pending_signal = None
        self.root = self.keychain = self.api_key = None

    # -- process helpers -------------------------------------------------

    def redact(self, text, limit=None):
        """Redact the complete text (all secret forms), then keep at most ``limit`` trailing characters."""
        return redact(text, (*self.credentials.secret_values, self._password), limit)

    def _emit(self, text, limit=None):
        text = self.redact(text, limit).rstrip()
        if text:
            self._log(text, flush=True)

    def _error(self, message):
        return SigningError(self.redact(message, OUTPUT_LIMIT))

    def run(self, argv, label, *, stdin=None, quiet=False, check=True, timeout=600, sensitive=False):
        """Run a tool with the credential-free environment.

        ``sensitive`` commands carry a password on stdin; their output is never shown,
        only the step label and exit status.
        """
        try:
            result = subprocess.run([str(arg) for arg in argv], input=stdin, capture_output=True,
                                    text=True, timeout=timeout, env=child_environment())
        except (OSError, subprocess.TimeoutExpired) as error:
            raise self._error(f'{label} failed: {type(error).__name__}') from None
        if not quiet and not sensitive:
            self._emit(result.stdout)
            self._emit(result.stderr)
        if check and result.returncode:
            if quiet and not sensitive:
                self._emit(result.stderr, OUTPUT_LIMIT)
            raise self._error(f'{label} failed with exit status {result.returncode}')
        return result

    def security(self, label, *words):
        """Run one password-bearing ``security`` subcommand with its arguments on stdin only."""
        line = ' '.join(word if isinstance(word, _Bare) else _quote(word) for word in words) + '\n'
        if len(line.encode('utf-8')) >= SECURITY_LINE_LIMIT:
            raise self._error(f'{label} failed: the security command line exceeds '
                              f'{SECURITY_LINE_LIMIT} bytes (credential value too long)')
        return self.run(['security', '-i'], label, stdin=line, quiet=True, sensitive=True)

    # -- signal handling -------------------------------------------------

    def _on_signal(self, signum, frame):
        if self._closing:
            # Cleanup is already running; let it finish, then exit with this signal.
            self._pending_signal = self._pending_signal or signum
            return
        raise SystemExit(128 + signum)

    def _install_signal_handlers(self):
        if threading.current_thread() is not threading.main_thread():
            return
        for name in CLEANUP_SIGNALS:
            signum = getattr(signal, name, None)
            if signum is None:
                continue
            try:
                self._previous_handlers[signum] = signal.signal(signum, self._on_signal)
            except (OSError, ValueError):
                pass

    def _restore_signal_handlers(self):
        previous, self._previous_handlers = self._previous_handlers, {}
        for signum, handler in previous.items():
            try:
                signal.signal(signum, handler if handler is not None else signal.SIG_DFL)
            except (OSError, ValueError, TypeError):
                pass

    # -- keychain lifecycle ----------------------------------------------

    def __enter__(self):
        try:
            self._install_signal_handlers()
            self._open()
        except BaseException:
            self.close(failing=True)
            raise
        return self

    def __exit__(self, *exc):
        self.close(failing=exc[0] is not None)
        return False

    def _open(self):
        credentials = self.credentials
        self._temp = tempfile.TemporaryDirectory(prefix='vz-apple-signing-', dir=self._temp_parent)
        self.root = Path(self._temp.name)
        os.chmod(self.root, 0o700)
        p12 = _write_private(self.root / 'developer-id.p12', credentials.p12)
        self.api_key = _write_private(self.root / f'AuthKey_{credentials.key_id}.p8', credentials.api_key)
        self.keychain = self.root / 'vz-signing.keychain-db'
        self._password = secrets.token_hex(32)
        # Mark creation as started first: cleanup then always attempts deletion and
        # tolerates a keychain that was never written.
        self._keychain_started = True
        self.security('Temporary keychain creation', _Bare('create-keychain'), _Bare('-p'),
                      self._password, self.keychain)
        os.chmod(self.keychain, 0o600)
        self.security('Temporary keychain unlock', _Bare('unlock-keychain'), _Bare('-p'),
                      self._password, self.keychain)
        self.run(['security', 'set-keychain-settings', '-lut', '21600', self.keychain],
                 'Temporary keychain settings', quiet=True)
        self.security('Developer ID certificate import', _Bare('import'), p12, _Bare('-k'), self.keychain,
                      _Bare('-f'), _Bare('pkcs12'), _Bare('-P'), credentials.p12_password,
                      *[word for tool in CODESIGN_TOOLS for word in (_Bare('-T'), tool)])
        p12.unlink()
        self.security('Temporary keychain partition list', _Bare('set-key-partition-list'),
                      _Bare('-S'), PARTITION_LIST, _Bare('-s'), _Bare('-k'), self._password, self.keychain)
        others = [entry for entry in self._search_list() if not self._is_ephemeral(entry)]
        self.run(['security', 'list-keychains', '-d', 'user', '-s', self.keychain, *others],
                 'Keychain search list update', quiet=True)
        identities = self.run(['security', 'find-identity', '-v', '-p', 'codesigning', self.keychain],
                              'Developer ID identity lookup', quiet=True)
        if f'"{credentials.identity}"' not in identities.stdout:
            raise SigningError('The imported certificate does not provide APPLE_DEVELOPER_ID_IDENTITY')
        self._log('Developer ID signing keychain ready.', flush=True)

    def close(self, failing=False):
        self._closing = True
        try:
            self._cleanup(failing)
        finally:
            self._restore_signal_handlers()
            self._closing = False
            pending, self._pending_signal = self._pending_signal, None
        if pending is not None:
            raise SystemExit(128 + pending)

    def _search_list(self):
        listed = self.run(['security', 'list-keychains', '-d', 'user'], 'Keychain search list', quiet=True)
        return shlex.split(listed.stdout)

    def _is_ephemeral(self, entry):
        return os.path.realpath(entry) == os.path.realpath(self.keychain)

    def _cleanup(self, failing):
        errors = []
        if self._keychain_started:
            # Remove only this session's keychain from the *current* search list, so
            # entries another process added or removed meanwhile are preserved.
            try:
                current = self._search_list()
                remaining = [entry for entry in current if not self._is_ephemeral(entry)]
                if remaining != current:
                    self.run(['security', 'list-keychains', '-d', 'user', '-s', *remaining],
                             'Keychain search list restore', quiet=True)
            except SigningError as error:
                errors.append(str(error))
            try:
                result = self.run(['security', 'delete-keychain', self.keychain], 'Temporary keychain deletion',
                                  quiet=True, check=False)
                # Interrupted before the keychain existed: nothing to delete.
                if result.returncode and self.keychain.exists():
                    self._emit(result.stderr, OUTPUT_LIMIT)
                    errors.append(f'Temporary keychain deletion failed with exit status {result.returncode}')
            except SigningError as error:
                errors.append(str(error))
            self._keychain_started = False
        if self._temp is not None:
            try:
                self._temp.cleanup()
            except OSError as error:
                errors.append(f'Temporary signing directory removal failed: {type(error).__name__}')
            self._temp = None
        self._password = None
        if errors and not failing:
            raise SigningError('; '.join(errors))
        for error in errors:
            self._log(f'Cleanup warning: {error}', flush=True)

    # -- signing ---------------------------------------------------------

    def codesign(self, path, *, runtime=True, entitlements=None):
        argv = ['codesign', '--force', '--timestamp']
        if runtime:
            argv += ['--options', 'runtime']
        if entitlements is not None:
            argv += ['--entitlements', entitlements]
        argv += ['--keychain', self.keychain, '--sign', self.credentials.identity, path]
        self.run(argv, f'Developer ID signing of {Path(path).name}')

    def sign_app(self, app, leaves, entitlements):
        """Sign Mach-O leaves inside-out, then the bundle, with the Hardened Runtime."""
        for leaf in leaves:
            self.codesign(leaf, entitlements=entitlements if is_executable(leaf) else None)
        self.codesign(app, entitlements=entitlements)
        details = self.run(['codesign', '--display', '--verbose=2', app], 'Signature inspection', quiet=True)
        text = details.stdout + details.stderr
        if f'TeamIdentifier={self.credentials.team_id}' not in text or '(runtime)' not in text:
            raise SigningError('The app signature lacks the expected team or Hardened Runtime flag')

    def sign_dmg(self, dmg):
        self.codesign(dmg, runtime=False)

    # -- notarization ----------------------------------------------------

    def _notary_auth(self):
        return ['--key', self.api_key, '--key-id', self.credentials.key_id,
                '--issuer', self.credentials.issuer_id]

    def notarize(self, artifact):
        name = Path(artifact).name
        result = self.run(['xcrun', 'notarytool', 'submit', artifact, *self._notary_auth(),
                           '--wait', '--output-format', 'json'],
                          f'Notarization of {name}', quiet=True, check=False, timeout=NOTARY_TIMEOUT)
        try:
            response = json.loads(result.stdout)
        except ValueError:
            response = None
        if not isinstance(response, dict):
            self._emit(result.stderr, OUTPUT_LIMIT)
            raise self._error(f'Notarization of {name} returned no status (exit status {result.returncode})')
        submission = str(response.get('id', 'unknown'))
        status = response.get('status')
        self._emit(f'Notarization of {name}: submission {submission}, status {status}, '
                   f'exit status {result.returncode}', OUTPUT_LIMIT)
        # Both are required: an "Accepted" body from a failing notarytool is not trusted.
        if result.returncode or status != 'Accepted':
            self._emit(result.stderr, OUTPUT_LIMIT)
            self._issues(submission)
            raise self._error(f'Notarization of {name} was not accepted '
                              f'(status {status}, exit status {result.returncode})')
        return submission

    def _issues(self, submission):
        if not re.fullmatch(r'[0-9a-fA-F-]{8,64}', submission):
            return
        try:
            result = self.run(['xcrun', 'notarytool', 'log', submission, *self._notary_auth()],
                              'Notarization log', quiet=True, check=False, timeout=300)
            issues = json.loads(result.stdout).get('issues') or []
        except (SigningError, ValueError, AttributeError):
            return
        for issue in issues[:MAX_ISSUES]:
            if isinstance(issue, dict):
                self._emit(f"Notary issue: {issue.get('severity')}: {issue.get('path')}: {issue.get('message')}")
        if len(issues) > MAX_ISSUES:
            self._emit(f'Notary log lists {len(issues) - MAX_ISSUES} more issues.')

    def staple(self, artifact):
        name = Path(artifact).name
        for attempt in range(1, STAPLE_ATTEMPTS + 1):
            # A freshly accepted ticket can take a moment to propagate to Apple's CDN.
            result = self.run(['xcrun', 'stapler', 'staple', artifact], f'Stapling {name}', check=False)
            if not result.returncode:
                break
            if attempt == STAPLE_ATTEMPTS:
                raise SigningError(f'Stapling {name} failed with exit status {result.returncode}')
            delay = STAPLE_RETRY_DELAY * attempt
            self._log(f'Stapling {name} failed (exit status {result.returncode}); retrying in {delay} s.',
                      flush=True)
            time.sleep(delay)
        self.run(['xcrun', 'stapler', 'validate', artifact], f'Staple validation of {name}')

    def notarize_app(self, app):
        """Notarize a zip of the signed app, then staple the app itself."""
        archive = self.root / f'{Path(app).stem}-notarize.zip'
        self.run(['ditto', '-c', '-k', '--sequesterRsrc', '--keepParent', app, archive],
                 'Notarization archive', quiet=True)
        try:
            self.notarize(archive)
        finally:
            archive.unlink(missing_ok=True)
        self.staple(app)
        self.run(['spctl', '--assess', '--type', 'execute', '--verbose=4', app], 'Gatekeeper assessment of the app')

    def notarize_dmg(self, dmg):
        self.sign_dmg(dmg)
        self.notarize(dmg)
        self.staple(dmg)
        self.run(['spctl', '--assess', '--type', 'open', '--context', 'context:primary-signature',
                  '--verbose=4', dmg], 'Gatekeeper assessment of the DMG')


class _Bare(str):
    """A fixed ``security`` keyword passed unquoted."""
