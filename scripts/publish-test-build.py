#!/usr/bin/env python3
"""Sign and verify CI artifacts locally; publish only when explicitly requested."""
import argparse
import base64
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile

import apple_signing
from native_release_bundle import desktop_build_info, expected_build_info

ROOT = Path(__file__).resolve().parents[1]
SOURCE = 'aidotmarket/vectoraiz'
DEST = 'aidotmarket/vectoraiz'
RELEASE_ARTIFACT = 'native-release-installers-*'
RELEASE_CHECK = 'Verify and execute release installer'
APP_NAME = 'vectorAIz.app'


def command(*args, **kwargs):
    return subprocess.run(list(map(str, args)), check=True, **kwargs)


def sha256(file):
    with file.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def api(path, *, missing_ok=False, paginate=False):
    flags = ['--paginate', '--slurp'] if paginate else []
    result = subprocess.run(['gh', 'api', path, *flags], capture_output=True, text=True)
    if missing_ok and result.returncode == 1 and result.stderr.rstrip().endswith('(HTTP 404)'):
        return None
    result.check_returncode()
    payload = json.loads(result.stdout)
    return [item for page in payload for item in page] if paginate else payload


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def tag_commit(repo, tag):
    ref = api(f'repos/{repo}/git/ref/tags/{tag}', missing_ok=True)
    if ref is None:
        return None
    target = ref['object']
    while target['type'] == 'tag':
        target = api(f'repos/{repo}/git/tags/{target["sha"]}')['object']
    require(target['type'] == 'commit', f'Tag {tag} does not point to a commit')
    return target['sha']


def require_trusted_native_run(run, commit):
    require(run['event'] == 'push' and run['head_branch'] == 'native', 'Publish only a native push build')
    comparison = api(f'repos/{SOURCE}/compare/{commit}...native')
    require(comparison['status'] in ('ahead', 'identical'), 'Source is not on native')


def check_release_target(repo, tag, commit):
    releases = api(f'repos/{repo}/releases?per_page=100', paginate=True)
    require(not any(release['tag_name'] == tag for release in releases),
            f'Release already exists for {repo}:{tag}')
    existing = tag_commit(repo, tag)
    require(existing is None or existing == commit,
            f'Tag {repo}:{tag} points to {existing}, expected {commit}')
    return existing


def docker_checks():
    releases = api(f'repos/{SOURCE}/releases?per_page=100')
    # GitHub's repository-wide latest pointer now also serves the Mac updater.
    docker = [r for r in releases if not r['draft'] and re.match(r'^v\d+\.', r['tag_name'])]
    return {'first_stable': next((r['tag_name'] for r in docker if not r['prerelease']), None),
            'first_prerelease': next((r['tag_name'] for r in docker if r['prerelease']), None)}


def cloud_secrets(names):
    # Keep helper diagnostics in a private file, never in console output.
    # Neither credentials nor captured stderr belong in exception diagnostics.
    helper = Path('/Users/max/koskadeux-state/s1811/infisical_endpoint_841ebac.py')
    environment = apple_signing.child_environment()
    environment.pop('INFISICAL_PROJECT_ID', None)
    environment.pop('INFISICAL_API_URL', None)
    values = {}
    for name in names:
        with tempfile.NamedTemporaryFile(prefix='vz-cloud-helper-', suffix='.stderr', delete=False) as diagnostics:
            try:
                result = command('env', '-u', 'INFISICAL_PROJECT_ID', '-u', 'INFISICAL_API_URL',
                                 'python3', '-I', helper, 'get', name, 'prod', '/koskadeux',
                                 env=environment, stdout=subprocess.PIPE, stderr=diagnostics)
            except subprocess.CalledProcessError as error:
                raise SystemExit(f'Cloud helper failed (exit {error.returncode}); private stderr: {diagnostics.name}') from None
        Path(diagnostics.name).unlink()
        try:
            values[name] = result.stdout.decode()
        except UnicodeDecodeError:
            raise SystemExit(f'Cloud helper returned invalid UTF-8 for {name}') from None
    return values


def rotated_secrets():
    names = ('VECTORAIZ_TAURI_UPDATER_PRIVATE_KEY', 'VECTORAIZ_TAURI_UPDATER_KEY_PASSWORD')
    values = cloud_secrets(names)
    if not values[names[0]]:
        raise SystemExit('Cloud updater key is empty')
    return [values[name] for name in names]


def apple_credentials():
    values = cloud_secrets(apple_signing.REQUIRED_ENV)
    try:
        return apple_signing.load_credentials(values)
    finally:
        apple_signing.scrub_environment(values)


def app_path(member):
    path = Path(member.name)
    if not path.parts or path.parts[0] != APP_NAME or '..' in path.parts:
        raise tarfile.FilterError('Expected paths inside vectorAIz.app')
    if path == Path(APP_NAME) and not member.isdir():
        raise tarfile.FilterError('Expected a real app directory')
    if any(part.startswith('._') for part in path.parts):
        raise tarfile.FilterError('Unexpected AppleDouble member')
    if member.type not in (tarfile.DIRTYPE, tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.SYMTYPE):
        raise tarfile.FilterError('Unsupported app member, including hard links')
    if member.issym() and (not member.linkname or Path(member.linkname).is_absolute()):
        raise tarfile.FilterError('Expected a relative app symlink')
    return path


def check_app_links(app):
    # Forward references can resolve differently once all the links exist.
    for path in app.rglob('*'):
        if path.is_symlink() and (not path.exists() or not path.resolve(strict=True).is_relative_to(app)):
            raise tarfile.FilterError('Dangling or escaping app symlink')


def check_link_target(app, target, member):
    if not (target.parent / member.linkname).resolve().is_relative_to(app):
        raise tarfile.FilterError('Link escapes vectorAIz.app')


def extract_app(archive, staging):
    staging = staging.resolve()
    app = staging / APP_NAME

    def app_member(member, destination):
        path = Path(member.name)
        # macOS tar can include AppleDouble sidecars for the bundle and its contents.
        if member.isfile() and path == Path('._vectorAIz.app'):
            return None
        if member.isfile() and path.is_relative_to(APP_NAME) and path.name.startswith('._'):
            return None
        path = app_path(member)
        # Never write through a link or let a later entry replace a validated link.
        target = staging / path
        if target.parent.resolve() != target.parent or target.is_symlink():
            raise tarfile.FilterError('Unsafe app member')
        if target.exists() and not (target.is_dir() and member.isdir()):
            raise tarfile.FilterError('Unsafe or duplicate app member')
        filtered = tarfile.data_filter(member, destination)
        if member.issym():
            check_link_target(app, target, member)
            return filtered.replace(linkname=member.linkname)
        # The data filter clears all execute bits when owner execute is absent.
        if member.isfile():
            filtered = filtered.replace(mode=filtered.mode | (member.mode & 0o111))
        return filtered

    with tarfile.open(archive, 'r:gz') as bundle:
        bundle.extractall(staging, filter=app_member)
    require(app.is_dir() and not app.is_symlink(), 'Missing vectorAIz.app directory')
    check_app_links(app)
    return app


def write_updater_archive(app, archive):
    if app.name != APP_NAME or app.is_symlink() or not app.is_dir():
        raise tarfile.FilterError('Expected a real vectorAIz.app directory')
    check_app_links(app)

    def updater_member(member):
        if Path(member.name).name.startswith('._'):
            return None
        if member.islnk():
            # The updater strips the root from member names but not hard-link targets.
            member.type = tarfile.REGTYPE
            member.linkname = ''
            member.size = (app.parent / member.name).stat().st_size
        app_path(member)
        member.mode &= 0o777
        return member

    with tarfile.open(archive, 'w:gz') as bundle:
        bundle.add(app, arcname=APP_NAME, filter=updater_member)


def verify_updater_archive(archive, signer):
    """Unpack the updater payload into an empty app directory, stripping its root."""
    with tempfile.TemporaryDirectory(prefix='vz-updater-') as work:
        app = Path(work).resolve() / APP_NAME
        app.mkdir()
        with tarfile.open(archive, 'r:gz') as bundle:
            members = iter(bundle)
            root = next(members, None)
            if root is None or root.name != APP_NAME or not root.isdir():
                raise tarfile.FilterError('Expected a single vectorAIz.app root directory')
            for member in members:
                relative = app_path(member).relative_to(APP_NAME)
                if not relative.parts:
                    raise tarfile.FilterError('Empty updater path after stripping the bundle name')
                target = app / relative
                if target.parent.resolve() != target.parent:
                    raise tarfile.FilterError('Unsafe updater path through a symlink')
                target.parent.mkdir(parents=True, exist_ok=True)
                if member.isdir():
                    target.mkdir()
                elif member.issym():
                    check_link_target(app, target, member)
                    target.symlink_to(member.linkname)
                else:
                    with bundle.extractfile(member) as source, target.open('xb') as output:
                        shutil.copyfileobj(source, output)
                    target.chmod(member.mode & 0o777)
        check_app_links(app)
        signer.run(['codesign', '--verify', '--deep', '--strict', app], 'Updater app signature verification')
        signer.run(['xcrun', 'stapler', 'validate', app], 'Updater app staple validation')


def sign_macos_release(archive, dmg, output, version):
    # Load the hyphenated packaging script by path without running its CLI.
    spec = importlib.util.spec_from_file_location('native_package', Path(__file__).with_name('native-package.py'))
    package = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(package)
    with tempfile.TemporaryDirectory(prefix='vz-developer-id-', dir=archive.parent) as work:
        staging = Path(work) / 'stage'
        staging.mkdir()
        app = extract_app(archive, staging)
        final_archive = Path(work) / archive.name
        final_dmg = Path(work) / dmg.name
        with apple_signing.DeveloperIdSigner(apple_credentials()) as signer:
            signer.sign_app(app, list(package.macho_files(app)), ROOT / 'app/src-tauri/entitlements.plist')
            signer.run(['codesign', '--verify', '--deep', '--strict', '--verbose=2', app],
                       'App signature verification')
            desktop_build_info(app, version)
            signer.notarize_app(app)
            write_updater_archive(app, final_archive)
            verify_updater_archive(final_archive, signer)
            (staging / 'Applications').symlink_to('/Applications', target_is_directory=True)
            package.create_dmg(staging, final_dmg)
            signer.notarize_dmg(final_dmg)
        shutil.move(final_archive, output / archive.name)
        shutil.move(final_dmg, output / dmg.name)


def public_packet(public):
    lines = base64.b64decode(public, validate=True).decode().splitlines()
    return base64.b64decode(lines[1], validate=True)


def signing_environment(dry_run, embedded, temporary):
    secret = temporary / 'signing.key'
    public_file = temporary / 'signing.pub'
    if dry_run:
        command('node', ROOT / 'app/node_modules/.bin/tauri', 'signer', 'generate',
                '--ci', '--password', '', '--write-keys', secret,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        key = secret.read_text().strip()
        public_file.write_bytes(base64.b64decode(secret.with_suffix('.key.pub').read_text().strip(), validate=True))
        secret.with_suffix('.key.pub').unlink()
        password = ''
    else:
        key, password = rotated_secrets()
        # Recreate the public key from the actual secret, not from a sibling
        # public secret or caller-supplied assertion. TemporaryDirectory is 0700.
        descriptor = os.open(secret, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(descriptor, 'wb') as stream:
            stream.write(base64.b64decode(key, validate=True))
        command('minisign', '-R', '-s', secret, '-p', public_file,
                input=(password + '\n').encode(), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    public = base64.b64encode(public_file.read_bytes()).decode()
    if not dry_run and public_packet(public) != public_packet(embedded):
        raise SystemExit('Release blocked: embedded updater public key does not match Cloud signing key')
    secret.unlink()
    return dict(os.environ, TAURI_SIGNING_PRIVATE_KEY=key,
                TAURI_SIGNING_PRIVATE_KEY_PASSWORD=password), public


def sign_and_verify(file, environment, public, version):
    signature = file.with_name(file.name + '.sig')
    command('node', ROOT / 'app/node_modules/.bin/tauri', 'signer', 'sign',
            '--app-version', version, file, env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    with tempfile.TemporaryDirectory(prefix='vz-verify-') as verification:
        sigfile = Path(verification) / 'artifact.sig'
        pubfile = Path(verification) / 'updater.pub'
        sigfile.write_bytes(base64.b64decode(signature.read_text().strip(), validate=True))
        pubfile.write_bytes(base64.b64decode(public, validate=True))
        command('minisign', '-Vm', file, '-x', sigfile, '-p', pubfile)
    return signature.read_text().strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--dry-run', action='store_true')
    mode.add_argument('--publish', action='store_true')
    parser.add_argument('--apple-signing', choices=apple_signing.MODES, default='adhoc',
                        help='Developer ID signs and notarizes both Mac assets even in dry runs')
    parser.add_argument('--version', required=True)
    parser.add_argument('--commit', required=True)
    parser.add_argument('--run-id', required=True, type=int)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--dest', default=DEST, help=f'GitHub release repository (default: {DEST})')
    args = parser.parse_args()
    apple_signing.scrub_environment()
    if not re.fullmatch(r'0\.0\.[1-9][0-9]*', args.version):
        parser.error('Expected stage 1 version 0.0.N (N > 0)')
    if not re.fullmatch(r'[0-9a-f]{40}', args.commit):
        parser.error('--commit must be a full SHA')
    if not re.fullmatch(r'[\w.-]+/[\w.-]+', args.dest, re.ASCII):
        parser.error('--dest must be OWNER/REPO')
    config = json.loads((ROOT / 'app/src-tauri/tauri.conf.json').read_text())
    public = config['plugins']['updater']['pubkey']
    if args.publish and public.startswith('PLACEHOLDER-'):
        raise SystemExit('Release blocked: updater key rotation freeze; placeholder public key')
    tag = f'native-v{args.version}'
    run_path = f'repos/{SOURCE}/actions/runs/{args.run_id}'
    run = api(run_path)
    require(run['head_sha'] == args.commit, 'CI run does not match requested commit')
    require(run['path'] == '.github/workflows/native-ci.yml', 'Wrong CI workflow')
    require(run['conclusion'] == 'success', 'CI must be complete and green')
    if args.publish or args.apple_signing == 'developer-id':
        require_trusted_native_run(run, args.commit)
    if args.publish:
        check_release_target(args.dest, tag, args.commit)
        if args.dest.lower() != SOURCE:
            target = api(f'repos/{args.dest}/git/commits/{args.commit}', missing_ok=True)
            require(target is not None and target['sha'] == args.commit,
                    f'Destination {args.dest} must contain the validated source commit')
    attempt = run['run_attempt']
    jobs = api(f'{run_path}/attempts/{attempt}/jobs')['jobs']
    require(any(job['name'] == 'build (macos-15)' and job['conclusion'] == 'success'
                and any(step['name'] == RELEASE_CHECK and step['conclusion'] == 'success'
                        for step in job['steps'])
                for job in jobs),
            'Release installer execution step must pass in the Apple Silicon build job')
    checks = docker_checks()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory(prefix='vz-artifacts-') as temporary:
        command('gh', 'run', 'download', args.run_id, '--repo', SOURCE,
                '--pattern', RELEASE_ARTIFACT, '--dir', temporary)
        manifests = list(Path(temporary).rglob('build-*.json'))
        require(len(manifests) == 1, 'Expected one Apple Silicon artifact manifest')
        path, = manifests
        build = json.loads(path.read_text())
        require(build['target'] == 'aarch64-apple-darwin', 'Expected the Apple Silicon build')
        require(build.get('profile') == 'release', 'Expected the release-profile build')
        require(build['version'] == args.version and build['source_sha'] == args.commit
                and build.get('run_id') == args.run_id and build.get('run_attempt') == attempt,
                'Artifact provenance/version mismatch')
        require(build.get('desktop_build') == expected_build_info(args.version),
                'Artifact desktop binary must use the release profile and production features')
        require(build['updater_signed'] is False, 'Expected an unsigned updater archive')
        require(build['updater_public_key'] == public, 'Artifact embedded public key differs from app configuration')
        verified = {}
        for name, digest in build['files'].items():
            require(Path(name).name == name and name not in ('', '.', '..'), 'Unsafe artifact filename')
            file = path.parent / name
            require(file.is_file() and sha256(file) == digest, f'Artifact hash mismatch: {name}')
            verified[name] = file
        archives = [name for name in verified if name.endswith('.app.tar.gz')]
        dmgs = [name for name in verified if name.endswith('.dmg')]
        require(len(archives) == 1, 'Expected one release updater archive')
        require(len(dmgs) == 1, 'Expected one release DMG')
        mac = output / archives[0]
        replaced_ci_hashes = {}
        if args.apple_signing == 'developer-id':
            stem = f'vectorAIz_{args.version}_aarch64'
            require(mac.name == stem + '.app.tar.gz' and dmgs[0] == stem + '.dmg',
                    'Unexpected Mac release filenames')
            replaced_ci_hashes = {name: build['files'][name] for name in (mac.name, dmgs[0])}
            sign_macos_release(verified.pop(mac.name), verified.pop(dmgs[0]), output, args.version)
        for name, file in verified.items():
            require(not (output / name).exists(), f'Duplicate asset: {name}')
            shutil.copy2(file, output / name)
    with tempfile.TemporaryDirectory(prefix='vz-signing-') as signing:
        environment, verification_public = signing_environment(args.dry_run, public, Path(signing))
        signature = sign_and_verify(mac, environment, verification_public, args.version)
    platforms = {'darwin-aarch64': {'signature': signature,
                                    'url': f'https://github.com/{args.dest}/releases/download/{tag}/{mac.name}'}}
    del environment
    manifest = {'version': args.version, 'notes': f'Source: {SOURCE}@{args.commit}',
                'pub_date': datetime.now(timezone.utc).isoformat(), 'platforms': platforms}
    (output / 'latest.json').write_text(json.dumps(manifest, indent=2) + '\n')
    (output / 'publish-evidence.json').write_text(json.dumps({
        'run_url': run['html_url'], 'source_sha': args.commit, 'docker_checks': checks,
        'dry_run': args.dry_run, 'signatures_verified': True, 'macos_signing': args.apple_signing,
        'verification_public_key': verification_public, 'replaced_ci_hashes': replaced_ci_hashes,
        'signature_status': 'verified with throwaway key' if args.dry_run else 'verified with embedded key'}, indent=2) + '\n')
    assets = sorted(p for p in output.iterdir() if p.is_file())
    (output / 'SHA256SUMS').write_text(''.join(
        f'{sha256(p)}  {p.name}\n' for p in assets))
    assets.append(output / 'SHA256SUMS')
    print(f'{"Would upload" if args.dry_run else "Uploading"} full release {args.dest}:{tag}')
    for file in assets:
        print(f'  {file.name}')
    if args.dry_run:
        print(f'Signed dry run ({args.apple_signing}): throwaway updater signature verified; no GitHub writes.')
        return
    if check_release_target(args.dest, tag, args.commit) is None:
        # Ref creation is create-only. A competing writer cannot substitute a
        # different SHA or have its ref overwritten by this publisher.
        command('gh', 'api', f'repos/{args.dest}/git/refs', '-X', 'POST',
                '-f', f'ref=refs/tags/{tag}', '-f', f'sha={args.commit}')
    require(tag_commit(args.dest, tag) == args.commit, f'Tag {tag} must resolve to {args.commit}')
    with tempfile.NamedTemporaryFile(mode='w', suffix='.md', encoding='utf-8') as notes:
        if args.apple_signing == 'developer-id':
            notes.write('Apple notarized this beta. Drag vectorAIz from the DMG into Applications.\n\n')
        else:
            notes.write('This beta is not yet notarized by Apple. Drag vectorAIz from the DMG into Applications. '
                        'If macOS blocks the first launch, use the steps for your version:\n\n'
                        '- macOS 15 (Sequoia) and later: Try to open vectorAIz once, then go to '
                        'System Settings → Privacy & Security → Open Anyway and confirm.\n'
                        '- macOS 13–14: In Finder, Control-click vectorAIz → Open, then confirm.\n\n')
        notes.write(f'Source commit: https://github.com/{SOURCE}/commit/{args.commit}\n\nCI: {run["html_url"]}\n')
        notes.flush()
        command('gh', 'release', 'create', tag, *assets, '--repo', args.dest, '--verify-tag',
                '--title', f'vectorAIz {args.version} beta for Mac (Apple Silicon)', '--notes-file', notes.name, '--latest')
    require(tag_commit(args.dest, tag) == args.commit,
            f'Published tag {tag} does not resolve to {args.commit}')
    require(api(f'repos/{args.dest}/releases/latest')['tag_name'] == tag,
            f'Release created, but {args.dest}/releases/latest does not point to {tag}')


if __name__ == '__main__':
    main()
