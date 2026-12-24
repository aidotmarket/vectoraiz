#!/usr/bin/env python3
"""Prepare unsigned updater artifacts. No updater key is used on hosted CI.

macOS code signing is ad-hoc by default. `collect --sign developer-id` (or
APPLE_SIGNING_MODE=developer-id) signs with Developer ID and the Hardened
Runtime, notarizes and staples; see scripts/apple_signing.py.
"""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import time
from urllib.request import urlopen

import apple_signing
from native_release_bundle import desktop_build_info, verify_installed_resources, verify_self_test

ROOT = Path(__file__).resolve().parents[1]
ENTITLEMENTS = 'app/src-tauri/entitlements.plist'


def run(*argv, **kwargs):
    # Packaging tools never receive the Developer ID signing variables.
    kwargs.setdefault('env', apple_signing.child_environment())
    return subprocess.run(list(map(str, argv)), check=True, **kwargs)


ESTATE_SOURCE = ROOT / 'scripts/estate-presidio'
PYTHON_TAG = '20261026'
PYTHON_ARCHIVE = 'cpython-3.12.16+20261026-aarch64-apple-darwin-install_only_stripped.tar.gz'
PYTHON_SHA256 = '353d5f1b4fd2715e7053f12f068435d5bbad16b91e057006b5d01e0925709a7e'
# The stripped runtime omits redistribution notices. Extract only notices
# from the matching upstream full build.
PYTHON_NOTICE_ARCHIVE = 'cpython-3.12.16+20261026-aarch64-apple-darwin-pgo+lto-full.tar.zst'
PYTHON_NOTICE_SHA256 = '016758f4881e5f71d63eddfbcdd53f25c5a9152435a863e4dc0770758eae32c3'
PRESIDIO_NOTICE_URL = 'https://raw.githubusercontent.com/microsoft/presidio/2.2.366/LICENSE'
PRESIDIO_NOTICE_SHA256 = 'f3e86ee59a49bcfb0d9a9547484d55224ea7b2d04f95b1947b4d18d17f6de535'
MODEL_FAMILIES = {'en': 'en_core_web', 'de': 'de_core_news', 'fr': 'fr_core_news', 'nl': 'nl_core_news'}
MACH_O_MAGIC = {bytes.fromhex(magic) for magic in
                ('feedface', 'cefaedfe', 'feedfacf', 'cffaedfe', 'cafebabe', 'bebafeca', 'cafebabf', 'bfbafeca')}


def model_profile(value):
    rows = ([(lang, value) for lang in MODEL_FAMILIES] if value in ('sm', 'md')
            else [row.split('=') for row in value.split(',')])
    if (len(rows) != len(MODEL_FAMILIES) or any(len(row) != 2 for row in rows)
            or set(dict(rows)) != set(MODEL_FAMILIES) or set(dict(rows).values()) - {'sm', 'md'}):
        raise SystemExit('Specify sm, md, or the selected size for each language (en=sm,de=md,fr=sm,nl=sm).')
    return dict(rows)


def estate_requirements(models):
    wanted = {f'{MODEL_FAMILIES[lang]}_{size}' for lang, size in models.items()}
    for line in (ESTATE_SOURCE / 'requirements.lock').read_text(encoding='utf-8').splitlines():
        if line.startswith('#') or not line:
            continue
        name, _, _ = line.partition(' @ ')
        if '/explosion/spacy-models/' in line:
            if name not in wanted:
                continue
            wanted.remove(name)
        yield line
    if wanted:
        raise SystemExit('Selected estate models are missing from the wheel lock.')


def fetch_estate_archive(path, digest):
    url = f'https://github.com/astral-sh/python-build-standalone/releases/download/{PYTHON_TAG}/{path.name}'
    with urlopen(url, timeout=90) as download, path.open('wb') as stream:
        shutil.copyfileobj(download, stream)
    if sha256(path) != digest:
        raise SystemExit(f'Pinned estate Python input failed SHA-256 verification: {path.name}')


def prepare_python_notices(staged, temp):
    archive = temp / PYTHON_NOTICE_ARCHIVE
    fetch_estate_archive(archive, PYTHON_NOTICE_SHA256)
    listed = run('/usr/bin/tar', '-tf', archive, capture_output=True, text=True).stdout.splitlines()
    folder = staged / 'python-notices'
    folder.mkdir()
    entries = [path for path in listed if path.startswith('python/licenses/LICENSE.')]
    if not entries or any(Path(path).parent.as_posix() != 'python/licenses' for path in entries):
        raise SystemExit('Python component licences are missing or invalid.')
    for entry in ['python/PYTHON.json', *entries]:
        data = run('/usr/bin/tar', '-xOf', archive, entry, capture_output=True).stdout
        if not data:
            raise SystemExit(f'Python licence input is empty: {entry}')
        (folder / Path(entry).name).write_bytes(data)


def prepare_estate_runtime(output, models):
    if (platform.system(), platform.machine()) != ('Darwin', 'arm64'):
        raise SystemExit('The estate runtime is pinned to Apple Silicon macOS.')
    if output.exists():
        raise SystemExit('Use a new directory for the estate runtime.')
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='vz-estate-build-', dir=output.parent) as temp:
        temp = Path(temp)
        archive = temp / PYTHON_ARCHIVE
        fetch_estate_archive(archive, PYTHON_SHA256)
        staged = temp / 'resource'
        staged.mkdir()
        with tarfile.open(archive, 'r:gz') as package:
            package.extractall(staged, filter='data')
        lock = temp / 'selected.lock'
        lock.write_text('\n'.join(estate_requirements(models)) + '\n', encoding='utf-8')
        python = staged / 'python/bin/python3.12'
        run(python, '-I', '-B', '-m', 'pip', '--isolated', 'install', '--disable-pip-version-check',
            '--no-cache-dir', '--no-index', '--require-hashes', '--only-binary=:all:', '--no-compile',
            '-r', lock)
        run(python, '-I', '-B', '-m', 'pip', '--isolated', 'check')
        for script in ('scan.py', 'recognizers.yml'):
            shutil.copy2(ESTATE_SOURCE / script, staged / script)
        (staged / 'models.json').write_text(json.dumps(models, sort_keys=True) + '\n', encoding='utf-8')
        # CLI entry point scripts embed the temporary install path. The scanner
        # only requires the pinned interpreter and package resources.
        for path in python.parent.iterdir():
            if path != python:
                path.unlink()
        for cache in list((staged / 'python').rglob('__pycache__')):
            shutil.rmtree(cache)
        prepare_python_notices(staged, temp)
        # Presidio 2.2.366's wheel omits the MIT licence text.
        with urlopen(PRESIDIO_NOTICE_URL, timeout=30) as source:
            license_text = source.read(64 * 1024)
        if hashlib.sha256(license_text).hexdigest() != PRESIDIO_NOTICE_SHA256:
            raise SystemExit('Pinned Presidio licence failed SHA-256 verification.')
        (staged / 'python-notices/Presidio-LICENSE').write_bytes(license_text)
        staged.rename(output)


def macho_files(path):
    for file in sorted(path.rglob('*'), key=lambda p: (-len(p.parts), str(p))):
        if file.is_file() and not file.is_symlink():
            with file.open('rb') as stream:
                if stream.read(4) in MACH_O_MAGIC:
                    yield file


def validate_notices(path):
    text = path.read_text(encoding='utf-8-sig')
    headers = ['THIRD_PARTY_NOTICES — Rust dependencies', 'llama.cpp ',
               'PDFium chromium/8111:', 'Provisional model licences and source notices:',
               'Release model licences and source notices:',
               'UI npm dependencies']
    positions = [text.find(header) for header in headers]
    if any(position < 0 for position in positions) or positions != sorted(positions):
        raise SystemExit('Incomplete third-party notices: missing or unordered dependency section')
    # PDFium may have several subheaders; each generator must supply actual content.
    for index, header in enumerate(headers):
        start = positions[index] + len(header)
        end = positions[index + 1] if index + 1 < len(headers) else len(text)
        if not text[start:end].strip():
            raise SystemExit(f'Incomplete third-party notices: empty {header} section')


def create_dmg(staging, output):
    for attempt in range(4):
        try:
            run('hdiutil', 'create', '-volname', 'vectorAIz', '-srcfolder', staging,
                '-ov', '-format', 'UDZO', output)
            return
        except subprocess.CalledProcessError:
            if attempt == 3:
                raise
            time.sleep(2 * (attempt + 1))


def sha256(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def verify_release(target_dir, version, triple):
    output = target_dir / 'stage1-release'
    build = json.loads((output / f'build-{triple}.json').read_text())
    dmg = output / f'vectorAIz_{version}_aarch64.dmg'
    if sha256(dmg) != build['files'][dmg.name]:
        raise SystemExit('Release DMG hash differs from the collected manifest')
    with tempfile.TemporaryDirectory(prefix='vz-release-mount-') as mount:
        run('hdiutil', 'attach', dmg, '-nobrowse', '-readonly', '-mountpoint', mount, timeout=120)
        try:
            app = Path(mount) / 'vectorAIz.app'
            run('codesign', '--verify', '--deep', '--strict', app, timeout=60)
            verify_installed_resources(app, version)
            if (app / 'Contents/Resources/assets/estate-presidio').exists():
                raise SystemExit('Release DMG contains the debug-only estate runtime')
            info = desktop_build_info(app, version)
            if info != build['desktop_build']:
                raise SystemExit('Release DMG and collected desktop build info differ')
            print(f'Release desktop build: {json.dumps(info)}', flush=True)
            result = run(app / 'Contents/MacOS/vectoraiz-cli', 'self-test',
                         capture_output=True, text=True, timeout=30)
            report = json.loads(result.stdout)
            verify_self_test(report, version)
            print(f'Release CLI self-test: {json.dumps(report)}', flush=True)
        finally:
            run('hdiutil', 'detach', mount, timeout=60)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('phase', choices=['prepare', 'collect', 'estate-runtime', 'verify-release'])
    parser.add_argument('--estate-runtime', type=Path)
    parser.add_argument('--estate-models', type=model_profile)
    parser.add_argument('--target-dir', type=Path, default=ROOT / 'target')
    parser.add_argument('--profile', choices=['debug', 'release'], default='debug')
    parser.add_argument('--sign', choices=apple_signing.MODES,
                        help=f'macOS signing for collect (default: ${apple_signing.MODE_ENV} or adhoc)')
    args = parser.parse_args()
    if args.sign and args.phase != 'collect':
        parser.error('--sign applies only to the collect phase')
    if args.phase == 'estate-runtime':
        if args.estate_runtime is None or args.estate_models is None:
            parser.error('estate-runtime requires --estate-runtime and --estate-models')
        prepare_estate_runtime(args.estate_runtime.resolve(), args.estate_models)
        return
    if args.estate_models is not None or (args.estate_runtime and args.phase != 'prepare'):
        parser.error('packaging accepts a prepared --estate-runtime only in the prepare phase')
    if args.profile == 'release' and args.estate_runtime:
        parser.error('the estate scanner runtime is restricted to debug packages')
    if (platform.system(), platform.machine()) != ('Darwin', 'arm64'):
        parser.error('packaging requires Apple Silicon')
    mode = credentials = None
    if args.phase == 'collect':
        mode = apple_signing.signing_mode(args.sign, os.environ)
        # Fail closed before touching outputs; Developer ID never falls back to ad-hoc.
        credentials = apple_signing.load_credentials(os.environ) if mode == 'developer-id' else None
    # Credentials are consumed once; no child process (packaging tools, signing
    # tools or the packaged app's --build-info) inherits the signing variables.
    apple_signing.scrub_environment(os.environ)
    triple = 'aarch64-apple-darwin'
    generated = ROOT / 'app/src-tauri/gen'
    bundle = generated / 'bundle'
    version = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']
    if args.phase == 'verify-release':
        verify_release(args.target_dir, version, triple)
        return
    if args.phase == 'prepare':
        validate_notices(ROOT / 'THIRD_PARTY_NOTICES')
        # Never copy the CI model cache into an installer (including stale inputs).
        shutil.rmtree(bundle, ignore_errors=True)
        bundle.mkdir(parents=True)
        runtime = bundle / 'assets/pdfium/lib'
        runtime.mkdir(parents=True)
        library = 'libpdfium.dylib'
        shutil.copy2(ROOT / '.assets/pdfium' / 'lib' / library, runtime / library)
        if args.estate_runtime:
            profile_digest = sha256(args.estate_runtime / 'models.json')
            notices = (ROOT / 'THIRD_PARTY_NOTICES').read_text(encoding='utf-8')
            if f'Model manifest SHA-256: {profile_digest}' not in notices:
                raise SystemExit('Generate third-party notices for the estate runtime before packaging.')
            for script in ('scan.py', 'recognizers.yml'):
                if (args.estate_runtime / script).read_bytes() != (ESTATE_SOURCE / script).read_bytes():
                    raise SystemExit('Estate scanner resources are stale.')
            shutil.copytree(args.estate_runtime, bundle / 'assets/estate-presidio', symlinks=True)
        assert not list(bundle.rglob('*.gguf')), 'Models must be imported or downloaded separately'
        shutil.copy2(ROOT / 'spike/fixtures/models.release.json', bundle / 'models.json')
        shutil.copy2(ROOT / 'spike/fixtures/providers.json', bundle / 'providers.json')
        shutil.copy2(ROOT / 'THIRD_PARTY_NOTICES', bundle / 'THIRD_PARTY_NOTICES')
        (generated / 'bin').mkdir(exist_ok=True)
        for name in ['vz-parser-worker', 'vectoraiz-mcp', 'vectoraiz-cli']:
            shutil.copy2(args.target_dir / args.profile / name, generated / f'bin/{name}-{triple}')
        # CI builds the same optimized Swift helper once for both Rust profiles.
        vision = generated / f'bin/vz-vision-ocr-{triple}'
        shutil.copy2(args.target_dir / 'debug/vz-vision-ocr', vision)
        run('strip', '-x', vision)
        config = json.loads((ROOT / 'app/src-tauri/tauri.stage1.conf.json').read_text())
        config['bundle']['externalBin'].append('gen/bin/vz-vision-ocr')
        (generated / 'stage1.conf.json').write_text(json.dumps(config, indent=2) + '\n')
        return
    print(f'macOS signing mode: {mode}', flush=True)
    with (apple_signing.DeveloperIdSigner(credentials) if credentials else contextlib.nullcontext()) as signer:
        collect(args, version, triple, signer)


def collect(args, version, triple, signer):
    output = args.target_dir / ('stage1-release' if args.profile == 'release' else 'stage1')
    # target/ is restored by rust-cache, including prior packaging outputs.
    # Never reuse stale installers/manifests or DMG symlinks.
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    app = args.target_dir / args.profile / 'bundle/macos/vectorAIz.app'
    # Sign every Mach-O leaf, including resource libraries, then the container.
    if signer is None:
        for file in macho_files(app):
            run('codesign', '--force', '--sign', '-', file)
        run('codesign', '--force', '--sign', '-', app)
    else:
        signer.sign_app(app, list(macho_files(app)), ROOT / ENTITLEMENTS)
    run('codesign', '--verify', '--deep', '--strict', '--verbose=2', app)
    estate = app / 'Contents/Resources/assets/estate-presidio'
    if estate.is_dir():
        for file in macho_files(estate):
            run('codesign', '--verify', '--strict', file)
        installed_notices = app / 'Contents/Resources/THIRD_PARTY_NOTICES'
        if sha256(installed_notices) != sha256(ROOT / 'THIRD_PARTY_NOTICES'):
            raise SystemExit('Installed estate notices differ from the generated notices.')
    release_metadata = {}
    if args.profile == 'release':
        release_metadata = {'desktop_build': desktop_build_info(app.resolve(), version),
                            'run_id': int(os.environ['GITHUB_RUN_ID']) if 'GITHUB_RUN_ID' in os.environ else None,
                            'run_attempt': int(os.environ['GITHUB_RUN_ATTEMPT']) if 'GITHUB_RUN_ATTEMPT' in os.environ else None}
    if signer is not None:
        # Staple before archiving so updater downloads carry the ticket too.
        signer.notarize_app(app)
    # Archive the final signed app here to keep Tauri updater signing out of CI.
    run('tar', '-czf', output / f'vectorAIz_{version}_aarch64.app.tar.gz', '-C', app.parent, app.name)
    staging = args.target_dir / 'dmg-stage'
    shutil.rmtree(staging, ignore_errors=True)
    staging.mkdir()
    shutil.copytree(app, staging / app.name, symlinks=True, dirs_exist_ok=True)
    (staging / 'Applications').symlink_to('/Applications', target_is_directory=True)
    dmg = output / f'vectorAIz_{version}_aarch64.dmg'
    create_dmg(staging, dmg)
    if signer is not None:
        signer.notarize_dmg(dmg)
    shutil.copy2(ROOT / 'THIRD_PARTY_NOTICES', output / f'THIRD_PARTY_NOTICES-{triple}.txt')
    manifest = {'source_sha': os.environ['SOURCE_SHA'], 'version': version, **release_metadata,
                'target': triple, 'profile': args.profile, 'updater_signed': False,
                'macos_signing': 'adhoc' if signer is None else 'developer-id',
                'updater_public_key': json.loads((ROOT / 'app/src-tauri/tauri.conf.json').read_text())['plugins']['updater']['pubkey'],
                'sizes_bytes': {p.name: p.stat().st_size for p in sorted(output.iterdir()) if p.is_file()},
                'files': {p.name: sha256(p)
                          for p in sorted(output.iterdir()) if p.is_file()}}
    if estate.is_dir():
        manifest['estate_scan'] = {
            'python_archive_sha256': PYTHON_SHA256,
            'wheel_lock_sha256': sha256(ESTATE_SOURCE / 'requirements.lock'),
            'rules_sha256': sha256(estate / 'recognizers.yml'),
            'scanner_sha256': sha256(estate / 'scan.py'),
            'models': json.loads((estate / 'models.json').read_text(encoding='utf-8')),
        }
    for name, size in manifest['sizes_bytes'].items():
        print(f'Packaged {name}: {size:,} bytes', flush=True)
    (output / f'build-{triple}.json').write_text(json.dumps(manifest, indent=2) + '\n')


if __name__ == '__main__':
    main()
