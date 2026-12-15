#!/usr/bin/env python3
"""Manual published-update acceptance, with a release-independent CI dry check."""
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import subprocess
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
REPO = 'aidotmarket/vectoraiz'
ENDPOINT = f'https://github.com/{REPO}/releases/latest/download/latest.json'


def run(*args, timeout=240, **kwargs):
    print('Run: ' + subprocess.list2cmdline(list(map(str, args))), flush=True)
    return subprocess.run(list(map(str, args)), timeout=timeout, check=True, **kwargs)


def main():
    before, after = os.environ['FROM_VERSION'], os.environ['TO_VERSION']
    for version in (before, after):
        if not re.fullmatch(r'0\.0\.[1-9][0-9]*', version):
            raise SystemExit('Expected stage 1 version 0.0.N (N > 0)')
    assert int(after.split('.')[-1]) > int(before.split('.')[-1]), 'to_version must be newer'
    config = json.loads((ROOT / 'app/src-tauri/tauri.conf.json').read_text())
    assert config['plugins']['updater']['endpoints'] == [ENDPOINT], 'Unexpected updater endpoint'
    assert not config['plugins']['updater']['pubkey'].startswith('PLACEHOLDER-')
    dry = os.environ.get('DRY_CHECK', 'true').lower() == 'true'
    evidence = {'from_version': before, 'to_version': after, 'latest_url': ENDPOINT,
                'runner': platform.platform(), 'stand_in': True, 'dry_check': dry}
    if dry:
        evidence['status'] = 'PASS: inputs and configured latest.json URL validated; no install attempted'
    else:
        exercise(before, after)
        evidence['status'] = 'PASS: debug stand-in updated in-app to the signed public beta with self-test and preserved data'
    Path('update-evidence.json').write_text(json.dumps(evidence, indent=2) + '\n')
    print(evidence['status'], flush=True)


def exercise(before, after):
    data = Path.home() / 'vectorAIz'
    installed = Path('/Applications/vectorAIz.app')
    assert not data.exists() and not installed.exists(), 'Requires fresh hosted runner'
    artifacts = Path('update-artifacts').resolve()
    # Only the debug installer from the predecessor's CI run has --update-test.
    run('gh', 'release', 'download', f'native-v{before}', '--repo', REPO,
        '--pattern', 'publish-evidence.json', '--dir', artifacts)
    receipt = json.loads((artifacts / 'publish-evidence.json').read_text())
    match = re.fullmatch(rf'https://github\.com/{REPO}/actions/runs/(\d+)', receipt['run_url'])
    assert match, 'Predecessor release has no native CI run URL'
    run('gh', 'run', 'download', match[1], '--repo', REPO,
        '--name', 'native-installers-macos-15', '--dir', artifacts)
    build = json.loads((artifacts / 'build-aarch64-apple-darwin.json').read_text())
    assert build['profile'] == 'debug' and build['version'] == before, 'Wrong stand-in installer'
    assert build['source_sha'] == receipt['source_sha'], 'Stand-in does not match predecessor source'
    with urlopen(ENDPOINT, timeout=30) as response:
        feed = json.load(response)
    assert feed['version'] == after, 'Latest is not to_version'
    expected_archive = f'https://github.com/{REPO}/releases/download/native-v{after}/vectorAIz_{after}_aarch64.app.tar.gz'
    assert feed['platforms']['darwin-aarch64']['url'] == expected_archive, 'Unexpected updater asset URL'
    installer, = artifacts.glob('*.dmg')
    with tempfile.TemporaryDirectory(prefix='vz-update-mount-') as mount:
        run('hdiutil', 'attach', installer, '-nobrowse', '-mountpoint', mount)
        try:
            run('ditto', Path(mount) / installed.name, installed)
        finally:
            run('hdiutil', 'detach', mount)
    binary = installed / 'Contents/MacOS/vectoraiz'
    env = dict(os.environ)

    def self_test(version):
        report = Path(f'update-self-test-{version}.json').resolve()
        report.unlink(missing_ok=True)
        with Path(f'update-self-test-{version}.log').open('w') as log:
            run(binary, '--smoke-test', '--cpu', timeout=140,
                env=dict(env, VZ_INSTALLED_SELF_TEST_REPORT=str(report)), stdout=log, stderr=subprocess.STDOUT)
        result = json.loads(report.read_text())
        assert result['status'] == 'OK' and result['version'] == version, result

    try:
        self_test(before)
        sentinel = data / 'update-preserve.txt'
        sentinel.write_text('Must survive the in-app update and uninstall\n')
        preserved = sentinel.read_bytes()
        with Path('update-updater.log').open('w') as log:
            run(binary, '--update-test', timeout=300, env=dict(env, VZ_UPDATE_TO_VERSION=after),
                stdout=log, stderr=subprocess.STDOUT)
        with (installed / 'Contents/Info.plist').open('rb') as metadata:
            assert plistlib.load(metadata)['CFBundleShortVersionString'] == after, 'Wrong installed version'
        run('codesign', '--verify', '--deep', '--strict', installed)
        with Path(f'update-self-test-{after}.json').open('w') as report, \
                Path(f'update-self-test-{after}.log').open('w') as log:
            run(binary.with_name('vectoraiz-cli'), 'self-test', stdout=report, stderr=log)
        result = json.loads(Path(f'update-self-test-{after}.json').read_text())
        assert result['status'] == 'OK', result
        assert sentinel.read_bytes() == preserved
    finally:
        import shutil
        shutil.rmtree(installed)
    assert not binary.exists()
    assert sentinel.read_bytes() == preserved


if __name__ == '__main__':
    main()
