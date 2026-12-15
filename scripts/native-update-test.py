#!/usr/bin/env python3
"""Manual published-update acceptance, with a release-independent CI dry check."""
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile
from urllib.request import urlopen

from native_release_bundle import verify_installed_resources, verify_self_test

ROOT = Path(__file__).resolve().parents[1]
REPO = 'aidotmarket/vectoraiz'
LEGACY_REPO = 'aidotmarket/vectoraiz-test-builds'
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
    channel = os.environ.get('UPDATE_CHANNEL', 'legacy')
    if channel not in ('legacy', 'public'):
        raise SystemExit('UPDATE_CHANNEL must be legacy or public')
    repo = LEGACY_REPO if channel == 'legacy' else REPO
    feed_url = f'https://github.com/{repo}/releases/latest/download/latest.json'
    evidence = {'from_version': before, 'to_version': after, 'configured_latest_url': ENDPOINT,
                'channel': channel, 'latest_url': ENDPOINT if dry else feed_url,
                'runner': platform.platform(), 'stand_in': True, 'dry_check': dry}
    if dry:
        evidence['status'] = 'PASS: inputs and configured latest.json URL validated; no install attempted'
    else:
        exercise(before, after, repo, feed_url)
        evidence['status'] = f'PASS: signed {channel} in-app update with self-test, runtime resources and preserved data'
    Path('update-evidence.json').write_text(json.dumps(evidence, indent=2) + '\n')
    print(evidence['status'], flush=True)


def exercise(before, after, repo, feed_url):
    data = Path.home() / 'vectorAIz'
    installed = Path('/Applications/vectorAIz.app')
    assert not data.exists() and not installed.exists(), 'Requires fresh hosted runner'
    artifacts = Path('update-artifacts').resolve()
    with urlopen(feed_url, timeout=30) as response:
        feed = json.load(response)
    assert feed['version'] == after, 'Latest is not to_version'
    expected_archive = f'https://github.com/{repo}/releases/download/native-v{after}/vectorAIz_{after}_aarch64.app.tar.gz'
    assert feed['platforms']['darwin-aarch64']['url'] == expected_archive, 'Unexpected updater asset URL'
    if repo == LEGACY_REPO:
        # The first public beta has no public predecessor. The legacy installer
        # contains the debug updater stand-in and still points at the legacy feed.
        run('gh', 'release', 'download', f'native-v{before}', '--repo', repo,
            '--pattern', f'vectorAIz_{before}_aarch64.dmg', '--dir', artifacts)
    else:
        # Only the debug installer from the public predecessor's CI run has --update-test.
        run('gh', 'release', 'download', f'native-v{before}', '--repo', repo,
            '--pattern', 'publish-evidence.json', '--dir', artifacts)
        receipt = json.loads((artifacts / 'publish-evidence.json').read_text())
        match = re.fullmatch(rf'https://github\.com/{repo}/actions/runs/(\d+)', receipt['run_url'])
        assert match, 'Predecessor release has no native CI run URL'
        run('gh', 'run', 'download', match[1], '--repo', repo,
            '--name', 'native-installers-macos-15', '--dir', artifacts)
        build = json.loads((artifacts / 'build-aarch64-apple-darwin.json').read_text())
        assert build['profile'] == 'debug' and build['version'] == before, 'Wrong stand-in installer'
        assert build['source_sha'] == receipt['source_sha'], 'Stand-in does not match predecessor source'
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
        run('codesign', '--verify', '--deep', '--strict', installed)
        verify_installed_resources(installed, after)
        if repo == LEGACY_REPO:
            self_test(after)
        cli_report = Path(f'update-cli-self-test-{after}.json')
        with cli_report.open('w') as report, \
                Path(f'update-cli-self-test-{after}.log').open('w') as log:
            run(binary.with_name('vectoraiz-cli'), 'self-test', stdout=report, stderr=log)
        result = json.loads(cli_report.read_text())
        verify_self_test(result, after)
        assert sentinel.read_bytes() == preserved
    finally:
        shutil.rmtree(installed)
    assert not binary.exists()
    assert sentinel.read_bytes() == preserved


if __name__ == '__main__':
    main()
