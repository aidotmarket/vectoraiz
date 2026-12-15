"""Checks shared by release packaging, publication and update acceptance."""
import json
import os
import plistlib
import subprocess


def expected_build_info(version):
    return {'version': version, 'debug_assertions': False, 'features': ['custom-protocol']}


def desktop_build_info(app, version):
    result = subprocess.run([app / 'Contents/MacOS/vectoraiz', '--build-info'],
                            check=True, capture_output=True, text=True, timeout=30)
    info = json.loads(result.stdout)
    if info != expected_build_info(version):
        raise SystemExit(f'Unexpected release desktop build: {info}')
    return info


def verify_installed_resources(app, version):
    contents = app / 'Contents'
    with (contents / 'Info.plist').open('rb') as metadata:
        if plistlib.load(metadata)['CFBundleShortVersionString'] != version:
            raise SystemExit(f'Expected installed version {version}')
    for binary in ('vectoraiz', 'vectoraiz-cli', 'vectoraiz-mcp', 'vz-parser-worker', 'vz-vision-ocr'):
        path = contents / 'MacOS' / binary
        if not path.is_file() or not os.access(path, os.X_OK):
            raise SystemExit(f'Missing executable in app bundle: {path}')
    for resource in ('models.json', 'providers.json', 'THIRD_PARTY_NOTICES', 'assets/pdfium/lib/libpdfium.dylib'):
        path = contents / 'Resources' / resource
        if not path.is_file() or path.stat().st_size == 0:
            raise SystemExit(f'Missing or empty runtime resource: {path}')


def verify_self_test(report, version):
    if report.get('status') != 'OK' or report.get('version') != version:
        raise SystemExit(f'Expected self-test OK at version {version}, got {report}')
