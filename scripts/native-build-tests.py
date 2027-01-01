#!/usr/bin/env python3
"""Negative acceptance tests: version drift and release freeze must fail closed."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('version', Path(__file__).with_name('native-version.py'))
version = importlib.util.module_from_spec(spec)
spec.loader.exec_module(version)
publish_spec = importlib.util.spec_from_file_location('publisher', Path(__file__).with_name('publish-test-build.py'))
publisher = importlib.util.module_from_spec(publish_spec)
publish_spec.loader.exec_module(publisher)


class DefaultPinsFold(unittest.TestCase):
    def test_fetcher_ram_tiers_round_to_nearest_gib(self):
        spec = importlib.util.spec_from_file_location('fetch_assets', Path(__file__).with_name('fetch-assets.py'))
        fetcher = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fetcher)
        tiers = json.loads((version.ROOT / 'spike/fixtures/models.release.json').read_text())['answer_tiers']
        manifest = json.loads((version.ROOT / 'spike/fixtures/models.release.json').read_text())
        self.assertEqual(set(manifest), {'embedding', 'answer_tiers'})
        self.assertEqual(manifest['embedding']['name'], 'bge-m3')
        for tier in tiers:
            self.assertGreater(tier['memory']['bytes'], 0)
            self.assertEqual(tier['memory']['measured'], bool(tier['memory']['source']))
        for size, expected in [(8 << 30, 'qwen3-4b-instruct-2507'),
                               (16 << 30, 'ministral-3-8b'), (24 << 30, 'ministral-3-8b'),
                               (32 << 30, 'ministral-3-8b'), (64 << 30, 'qwen3.6-35b-a3b'),
                               (17_000_000_000, 'ministral-3-8b'), (34_000_000_000, 'ministral-3-8b')]:
            with self.subTest(bytes=size):
                self.assertEqual(fetcher.select_tier(tiers, size)['name'], expected)

    def test_release_profile_compiles_out_smoke_model_override(self):
        # Compile the actual override block in isolation with the feature enabled.
        # This pins the guard and checks both its executable and binary contents.
        source = (version.ROOT / 'app/src-tauri/src/desktop.rs').read_text()
        function = source[source.index('fn model_pin_path<'):]
        start = function.index('    #[cfg(')
        block = function[start:function.index('    let resources =')]
        self.assertTrue(block.startswith('    #[cfg(all(feature = "smoke-test", debug_assertions))]'))
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            src = root / 'override.rs'
            src.write_text('fn smoke_test_requested() -> bool { true }\n'
                           '#[allow(dead_code)]\nfn select() -> Result<std::path::PathBuf, String> {\n' + block +
                           'Ok(std::path::PathBuf::from("bundled")) }\n'
                           'fn main() { println!("{}", select().unwrap().display()); }\n')
            for debug in [False, True]:
                executable = root / 'override'
                subprocess.run(['rustc', str(src), '--cfg', 'feature="smoke-test"',
                                '-C', f'debug-assertions={"yes" if debug else "no"}', '-o', str(executable)],
                               check=True, capture_output=True, text=True)
                env = dict(os.environ, VZ_SMOKE_MODELS=str(root / 'fixture.json'))
                result = subprocess.run([str(executable)], env=env, check=True, capture_output=True, text=True)
                self.assertEqual(result.stdout.strip(), str(root / 'fixture.json') if debug else 'bundled')
                if not debug:
                    self.assertNotIn(b'VZ_SMOKE_MODELS', executable.read_bytes())
        workflow = (version.ROOT / '.github/workflows/native-ci.yml').read_text()
        self.assertIn('build --debug --ci --features smoke-test,custom-protocol', workflow)


class ListingOriginalsBuildGate(unittest.TestCase):
    feature = 'listing-originals'
    dedicated = 'run: cargo test --locked -p vz-pack --features listing-originals office_'

    def check_inputs(self, root):
        allowed = []
        for path in [*root.glob('.github/workflows/*'), *root.glob('scripts/**/*')]:
            if not path.is_file() or path.suffix not in {'.yml', '.yaml', '.py', '.sh', '.ps1', '.js', '.mjs', '.cjs', '.swift', '.bat', '.cmd'}:
                continue
            if path == root / 'scripts/native-build-tests.py':
                continue
            for line in path.read_text().splitlines():
                if self.feature in line:
                    self.assertEqual(path, root / '.github/workflows/native-ci.yml', str(path))
                    self.assertEqual(line.strip(), self.dedicated, line)
                    allowed.append(line)
        package = root / 'app/package.json'
        if package.exists():
            for name, command in json.loads(package.read_text()).get('scripts', {}).items():
                self.assertNotIn(self.feature, command, f'{package}: {name}')
        self.assertEqual(len(allowed), 1)
        for path in root.rglob('Cargo.toml'):
            if any(part in {'target', 'node_modules'} for part in path.parts):
                continue
            config = tomllib.loads(path.read_text())
            features = config.get('features', {})
            if self.feature in features:
                self.assertEqual(path, root / 'crates/vz-pack/Cargo.toml')
                self.assertEqual(features[self.feature], [])
            def reject_forwarding(table):
                for key, value in table.items():
                    if isinstance(value, list):
                        self.assertFalse(any(isinstance(v, str) and self.feature in v for v in value), str(path))
                    elif isinstance(value, dict):
                        reject_forwarding(value)
            reject_forwarding(config)
        for path in (root / 'app/src-tauri').rglob('*.json'):
            if 'node_modules' not in path.parts:
                self.assertNotIn(self.feature, path.read_text(), str(path))

    def test_originals_only_in_dedicated_test_command(self):
        self.check_inputs(version.ROOT)

    def test_originals_gate_rejects_shipping_and_forwarding(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / '.github/workflows').mkdir(parents=True)
            workflow = root / '.github/workflows/native-ci.yml'
            workflow.write_text(self.dedicated)
            self.check_inputs(root)
            workflow.write_text(self.dedicated + '\nrun: cargo build --features listing-originals')
            with self.assertRaises(AssertionError):
                self.check_inputs(root)
            workflow.write_text(self.dedicated)
            package = root / 'app/package.json'
            package.parent.mkdir(parents=True)
            package.write_text(json.dumps({'scripts': {'build': 'cargo build --features listing-originals'}}))
            with self.assertRaises(AssertionError):
                self.check_inputs(root)
            package.write_text(json.dumps({'scripts': {'build': 'vite build'}}))
            cargo = root / 'Cargo.toml'
            for text in ['[features]\ndefault=["listing-originals"]',
                         '[features]\nother=["vz-pack/listing-originals"]',
                         '[dependencies.vz-pack]\nfeatures=["listing-originals"]']:
                cargo.write_text(text)
                with self.assertRaises(AssertionError):
                    self.check_inputs(root)


class ListingPreviewBuildGate(unittest.TestCase):
    feature = 'listing-preview-test-switch'

    def check_inputs(self, root):
        allowed = []
        for path in [*root.glob('.github/workflows/*'), *root.glob('scripts/**/*')]:
            if not path.is_file() or path.suffix not in {'.yml', '.yaml', '.py', '.sh', '.ps1', '.js', '.mjs', '.cjs', '.swift', '.bat', '.cmd'}:
                continue
            if path == root / 'scripts/native-build-tests.py':
                continue
            for line in path.read_text().splitlines():
                if self.feature not in line:
                    continue
                self.assertEqual(path, root / '.github/workflows/native-ci.yml', str(path))
                estate_invoke_test = (
                    f'cargo test --locked -p vectoraiz-native --features {self.feature} '
                    'estate_ipc_uses_real_handlers_and_restricted_capability'
                )
                estate_pack_test = (
                    f'cargo test --locked -p vz-pack --features {self.feature} --lib '
                    'estate_scan_decisions_round_trip_independent_targets_and_authored_fields'
                )
                if line.strip() in (estate_invoke_test, estate_pack_test):
                    continue
                prefix = 'run: npm run tauri -- build --debug --ci --features smoke-test,custom-protocol,'
                self.assertTrue(line.strip().startswith(prefix + self.feature + ' --bundles '), line)
                self.assertIn('--config src-tauri/gen/stage1.conf.json', line)
                self.assertIn('--debug', line.split())
                allowed.append(line.split('--bundles ')[1].split()[0])
        self.assertCountEqual(allowed, ['app'])
        for path in root.rglob('Cargo.toml'):
            if any(part in {'target', 'node_modules'} for part in path.parts):
                continue
            features = tomllib.loads(path.read_text()).get('features', {})
            def defaults_enable(name, visited):
                if self.feature in name:
                    return True
                if name in visited:
                    return False
                return any(defaults_enable(child, visited | {name}) for child in features.get(name, []))
            self.assertFalse(defaults_enable('default', set()), str(path))
            if self.feature in features:
                self.assertIn(path.relative_to(root).as_posix(), ['crates/vz-pack/Cargo.toml', 'app/src-tauri/Cargo.toml'])
            for name, values in features.items():
                if any(self.feature in value for value in values):
                    self.assertEqual(path, root / 'app/src-tauri/Cargo.toml')
                    self.assertEqual(name, self.feature)
            def check_dependencies(table):
                for key, value in table.items():
                    if key == 'features' and isinstance(value, list):
                        self.assertFalse(any(self.feature in feature for feature in value), str(path))
                    elif isinstance(value, dict):
                        check_dependencies(value)
            check_dependencies(tomllib.loads(path.read_text()))
        for name in ['tauri.conf.json', 'tauri.stage1.conf.json', 'gen/stage1.conf.json']:
            path = root / 'app/src-tauri' / name
            if path.exists():
                self.assertNotIn(self.feature, path.read_text(), str(path))

    def test_switch_only_in_debug_stage1_command(self):
        self.check_inputs(version.ROOT)
        for name, expected in [('crates/vz-pack/Cargo.toml', []),
                               ('app/src-tauri/Cargo.toml', ['vz-pack/' + self.feature])]:
            features = tomllib.loads((version.ROOT / name).read_text())['features']
            self.assertEqual(features[self.feature], expected)

    def test_gate_rejects_other_workflow_script_default_config_and_missing_debug(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in ['.github/workflows', 'scripts']:
                (root / name).mkdir(parents=True)
            workflow = root / '.github/workflows/native-ci.yml'
            original = (version.ROOT / '.github/workflows/native-ci.yml').read_text()
            workflow.write_text(original)
            self.check_inputs(root)
            for name, text in [
                ('.github/workflows/other.yml', f'run: cargo build --features {self.feature}'),
                ('scripts/accidental.py', f'features = "{self.feature}"'),
                ('crates/accidental/Cargo.toml', f'[features]\ndefault = ["indirect"]\nindirect = ["{self.feature}"]'),
                ('app/src-tauri/gen/stage1.conf.json', json.dumps({'build': {'features': [self.feature]}})),
            ]:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
                with self.subTest(name=name), self.assertRaises(AssertionError):
                    self.check_inputs(root)
                path.unlink()
            workflow.write_text(original.replace('build --debug --ci --features smoke-test', 'build --ci --features smoke-test'))
            with self.assertRaises(AssertionError):
                self.check_inputs(root)

    def test_release_profile_compiles_out_listing_switch(self):
        source = (version.ROOT / 'crates/vz-pack/src/listing_policy.rs').read_text()
        functions = source[source.index('pub fn preview_enabled('):source.index('#[derive')]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            src = root / 'preview.rs'
            src.write_text('use std::sync::OnceLock;\n' + functions +
                           'fn main() { println!("{} {}", process_preview_enabled(), test_switch_on()); }')
            executable = root / 'preview'
            rtk = ['rtk', 'proxy'] if shutil.which('rtk') else []
            # Exercise both profiles so the release check cannot pass vacuously.
            for debug in [False, True]:
                with self.subTest(debug=debug):
                    subprocess.run([*rtk, 'rustc', str(src), '--cfg', f'feature="{self.feature}"',
                                    '--cfg', 'feature="listing-preview-harness"',
                                    '-C', f'debug-assertions={"yes" if debug else "no"}',
                                    '-O', '-o', str(executable)],
                                   check=True, capture_output=True, text=True)
                    result = subprocess.run([*rtk, str(executable)],
                                            env=dict(os.environ, VZ_LISTING_PREVIEW_TEST='1'),
                                            check=True, capture_output=True, text=True)
                    self.assertEqual(result.stdout.strip(), 'true true' if debug else 'false false')
                    if not debug:
                        self.assertNotIn(b'VZ_LISTING_PREVIEW_TEST', executable.read_bytes())


class ModelTLSFixture(unittest.TestCase):
    def test_loopback_bind_does_not_resolve_dns(self):
        spec = importlib.util.spec_from_file_location('model_fixture', Path(__file__).with_name('models-test-server.py'))
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        # Model an unavailable resolver without spending a real timeout budget.
        with patch('socket.getfqdn', side_effect=AssertionError('reverse DNS requested')):
            # Negative control: the inherited HTTPServer bind really calls DNS.
            with self.assertRaisesRegex(AssertionError, 'reverse DNS requested'):
                fixture.http.server.ThreadingHTTPServer(('127.0.0.1', int(os.environ.get('KD_BRIDGE_PORT_BASE', '0'))), fixture.http.server.BaseHTTPRequestHandler)
            with fixture.LoopbackServer(('127.0.0.1', int(os.environ.get('KD_BRIDGE_PORT_BASE', '0'))), fixture.http.server.BaseHTTPRequestHandler) as server:
                self.assertEqual(server.server_name, 'localhost')
                self.assertGreater(server.server_port, 0)


class VersionGate(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        (self.root / 'app/src-tauri').mkdir(parents=True)
        self.workspace_manifest = '[workspace]\nmembers = ["crates/*", "app/src-tauri"]\n[workspace.package]\nversion = "0.0.1"\n'
        (self.root / 'Cargo.toml').write_text(self.workspace_manifest)
        (self.root / 'crates/example').mkdir(parents=True)
        for member, name in [('crates/example', 'example'), ('app/src-tauri', 'app')]:
            (self.root / member / 'Cargo.toml').write_text(f'[package]\nname = "{name}"\nversion.workspace = true\n')
        self.lockfile = ('# Preserve lockfile formatting and registry versions.\nversion = 4\n'
                         '[[package]]\nname = "example"\nversion = "0.0.1"\n'
                         '[[package]]\nname = "app"\nversion = "0.0.1"\n'
                         '[[package]]\nname = "example"\nversion = "0.0.1"\nsource = "registry+https://example.test"\n')
        (self.root / 'Cargo.lock').write_text(self.lockfile)
        self.files = ['app/package.json', 'app/src-tauri/tauri.conf.json', 'app/package-lock.json']
        for name in self.files:
            value = {'version': '0.0.1', 'packages': {'': {'version': '0.0.1'}}}
            if 'tauri.conf' in name:
                value['plugins'] = {'updater': {'pubkey': 'PLACEHOLDER-ROTATION-REQUIRED-DO-NOT-RELEASE'}}
            (self.root / name).write_text(json.dumps(value))

    def invoke(self, *args):
        with patch.object(version, 'ROOT', self.root), patch.object(sys, 'argv', ['native-version.py', *args]), contextlib.redirect_stdout(io.StringIO()):
            version.main()

    def test_agreeing_versions_pass(self):
        self.invoke()

    def test_each_derived_version_mismatch_fails(self):
        for name in self.files:
            with self.subTest(file=name):
                path = self.root / name
                original = path.read_text()
                value = json.loads(original)
                value['version'] = '0.0.2'
                path.write_text(json.dumps(value))
                with self.assertRaises(SystemExit):
                    self.invoke()
                path.write_text(original)

    def test_write_derives_versions_and_lockfile(self):
        (self.root / 'Cargo.toml').write_text(self.workspace_manifest.replace('0.0.1', '0.0.7'))
        self.invoke('--write')
        self.invoke()
        for name in self.files:
            self.assertEqual(json.loads((self.root / name).read_text())['version'], '0.0.7')

        packages = tomllib.loads((self.root / 'Cargo.lock').read_text())['package']
        self.assertEqual([p['version'] for p in packages], ['0.0.7', '0.0.7', '0.0.1'])

    def test_cargo_lock_workspace_mismatch_fails_and_write_repairs_only_members(self):
        path = self.root / 'Cargo.lock'
        for name in ['example', 'app']:
            with self.subTest(member=name):
                drift = self.lockfile.replace(f'name = "{name}"\nversion = "0.0.1"',
                                              f'name = "{name}"\nversion = "0.0.2"', 1)
                path.write_text(drift)
                with self.assertRaisesRegex(SystemExit, f'Cargo.lock: {name} version differs'):
                    self.invoke()
                self.invoke('--write')
                self.assertEqual(path.read_text(), self.lockfile)
                self.invoke()

    def test_cargo_lock_missing_member_fails(self):
        (self.root / 'Cargo.lock').write_text(self.lockfile.replace(
            '[[package]]\nname = "app"\nversion = "0.0.1"\n', ''))
        for args in [(), ('--write',)]:
            with self.assertRaisesRegex(SystemExit, 'missing workspace members: app'):
                self.invoke(*args)

    def test_placeholder_cannot_release(self):
        with self.assertRaisesRegex(SystemExit, 'placeholder updater public key'):
            self.invoke('--release')


class UiTestShippingGate(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location('ui_gate', Path(__file__).with_name('native-ui-test-gate.py'))
        self.gate = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.gate)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        # Use unchanged repository inputs rather than an invented safe config.
        for name in ['app/src-tauri/Cargo.toml', 'app/src-tauri/tauri.conf.json',
                     'app/src-tauri/tauri.stage1.conf.json', 'app/src-tauri/capabilities',
                     '.github/workflows']:
            source = self.gate.ROOT / name
            dest = self.root / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            if source.is_dir():
                shutil.copytree(source, dest)
            else:
                shutil.copy2(source, dest)

    def invoke(self, stdout=''):
        # Dependency resolution is exercised by the real CI gate; these tests
        # isolate feature discovery and rejection without invoking Cargo.
        with patch.object(self.gate, 'ROOT', self.root), \
                patch.object(self.gate.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, stdout=stdout)) as cargo, \
                contextlib.redirect_stdout(io.StringIO()):
            self.gate.main()
        return cargo

    def add_features(self, name, features):
        path = self.root / 'app/src-tauri' / name
        path.parent.mkdir(parents=True, exist_ok=True)
        config = json.loads(path.read_text()) if path.exists() else {}
        config.setdefault('build', {})['features'] = features
        path.write_text(json.dumps(config))

    def test_unchanged_shipping_inputs_pass(self):
        self.assertGreater(self.invoke().call_count, 0)

    def test_crate_test_features_are_not_app_features(self):
        cargo = self.invoke()
        for call in cargo.call_args_list:
            self.assertNotIn(ListingOriginalsBuildGate.feature, ' '.join(call.args[0]))

    def test_only_standalone_other_package_tests_are_excluded(self):
        for command, expected in [
            ('cargo test --locked -p vz-pack --features crate-only office_', []),
            ('cargo test --package=vz-pack --features crate-only', []),
            ('cargo test -p vectoraiz-native --features app-feature', ['app-feature']),
            ('cargo test --features app-feature', ['app-feature']),
            ('cargo test --workspace -p vz-pack --features app-feature', ['app-feature']),
            ('cargo test -p vz-pack -p vectoraiz-native --features app-feature', ['app-feature']),
            ('cargo test -p vz-pack; cargo build --features app-feature', ['app-feature']),
            ('cargo test -p vz-pack --features app-feature \\', ['app-feature']),
            ('cargo test -p vz-pack $(cargo build --features app-feature)', ['app-feature']),
            ('cargo build -p vectoraiz-native --features app-feature', ['app-feature']),
            ('npm run tauri -- build --features app-feature', ['app-feature']),
        ]:
            with self.subTest(command=command):
                self.assertEqual(list(self.gate.shipping_cli_features('run: ' + command)), expected)

    def test_crate_test_cannot_hide_ui_test(self):
        path = self.root / '.github/workflows/crate-test.yml'
        path.write_text('      - run: cargo test -p vz-pack --features ui-test\n')
        with self.assertRaisesRegex(AssertionError, 'Shipping workflow enables ui-test'):
            self.invoke()

    def test_transitive_webdriver_fails(self):
        with self.assertRaisesRegex(AssertionError, 'WebDriver linked'):
            self.invoke(stdout='tauri-plugin-wdio-webdriver v0.1.0')

    def test_base_config_ui_test_fails(self):
        self.add_features('tauri.conf.json', ['ui-test'])
        with self.assertRaisesRegex(AssertionError, 'Shipping config enables ui-test'):
            self.invoke()

    def test_stage1_config_ui_test_fails(self):
        self.add_features('tauri.stage1.conf.json', ['ui-test'])
        with self.assertRaisesRegex(AssertionError, 'Shipping config enables ui-test'):
            self.invoke()

    def test_generated_overlay_ui_test_fails(self):
        self.add_features('gen/stage1.conf.json', ['ui-test'])
        with self.assertRaisesRegex(AssertionError, 'Shipping config enables ui-test'):
            self.invoke()

    def test_workflow_ui_test_fails(self):
        path = self.root / '.github/workflows/native-ci.yml'
        original = path.read_text()
        mutant = original.replace('--features smoke-test,custom-protocol',
                                  '--features smoke-test,custom-protocol,ui-test')
        self.assertNotEqual(original, mutant)
        path.write_text(mutant)
        with self.assertRaisesRegex(AssertionError, 'Shipping workflow enables ui-test'):
            self.invoke()

    def test_effective_features_include_cli_base_stage1_and_generated(self):
        self.add_features('tauri.conf.json', ['base-feature'])
        self.add_features('tauri.stage1.conf.json', ['stage1-feature'])
        self.add_features('gen/stage1.conf.json', ['generated-feature'])
        cargo = self.invoke()
        resolved = [set(call.args[0][call.args[0].index('--features') + 1].split(','))
                    for call in cargo.call_args_list]
        for features in resolved:
            self.assertTrue({'base-feature', 'stage1-feature', 'generated-feature'} <= features)
        self.assertTrue(any({'smoke-test', 'custom-protocol'} <= features for features in resolved))
        self.assertFalse(any('vectoraiz-native/smoke-test' in features for features in resolved))


class ProtocInstaller(unittest.TestCase):
    def installer(self):
        spec = importlib.util.spec_from_file_location('protoc', Path(__file__).with_name('install-protoc.py'))
        protoc = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(protoc)
        return protoc

    def test_download_retry_is_bounded_and_preserves_failure(self):
        protoc = self.installer()
        failure = OSError('download fixture failure')
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(protoc.urllib.request, 'urlopen', side_effect=failure) as request, \
                patch.object(protoc.time, 'sleep') as sleep:
            with self.assertRaisesRegex(OSError, 'download fixture failure'):
                protoc.download('https://example.test/archive.zip', Path(temporary) / 'archive.zip')
            self.assertEqual(request.call_count, 4)
            self.assertEqual([call.args[0] for call in sleep.call_args_list], [2, 4, 8])

    def test_checksum_mismatch_stops_before_extraction(self):
        protoc = self.installer()
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(protoc, 'download', side_effect=lambda url, path: path.write_bytes(b'corrupt archive')), \
                patch.object(protoc.zipfile, 'ZipFile') as unzip:
            with self.assertRaisesRegex(SystemExit, 'SHA-256 mismatch'):
                protoc.install(Path(temporary), 'Darwin', 'arm64')
            unzip.assert_not_called()

    def test_unsupported_platform_fails_before_download(self):
        protoc = self.installer()
        with patch.object(protoc, 'download') as download:
            with self.assertRaisesRegex(SystemExit, 'Unsupported protoc platform'):
                protoc.install(Path('unused'), 'Unsupported', 'ARM64')
            download.assert_not_called()


class PublisherGate(unittest.TestCase):
    commit = 'a' * 40
    tag = 'native-v0.0.1'
    source = f'repos/{publisher.SOURCE}'
    run_path = f'{source}/actions/runs/42'

    def invoke(self, *args):
        with patch.object(sys, 'argv', ['publish-test-build.py', *args]), contextlib.redirect_stdout(io.StringIO()):
            publisher.main()

    def ci_responses(self, step='success', **run_fields):
        return {
            self.run_path: {
                'head_sha': self.commit, 'path': '.github/workflows/native-ci.yml', 'conclusion': 'success',
                'event': 'push', 'head_branch': 'native', 'run_attempt': 2, 'html_url': 'https://example.test/run/42',
                **run_fields,
            },
            f'{self.run_path}/attempts/2/jobs': {'jobs': [{
                'name': 'build (macos-15)', 'conclusion': 'success',
                'steps': [{'name': 'Verify and execute release installer', 'conclusion': step}],
            }]},
        }

    def download_fixture(self, *args, corrupt_hash=False, **fields):
        self.assertEqual(args[:3], ('gh', 'run', 'download'))
        self.assertEqual(args[args.index('--pattern') + 1], 'native-release-installers-*')
        folder = Path(args[-1])
        target = 'aarch64-apple-darwin'
        dest = folder / target
        dest.mkdir()
        hashes = {}
        for name in ['test.app.tar.gz', 'test.dmg', 'mac-notices.txt']:
            payload = f'fixture:{name}'.encode()
            (dest / name).write_bytes(payload)
            hashes[name] = hashlib.sha256(payload).hexdigest()
        config = json.loads((publisher.ROOT / 'app/src-tauri/tauri.conf.json').read_text())
        (dest / f'build-{target}.json').write_text(json.dumps({
            'source_sha': self.commit, 'version': '0.0.1', 'target': target, 'profile': 'release',
            'run_id': 42, 'run_attempt': 2,
            'desktop_build': {'version': '0.0.1', 'debug_assertions': False, 'features': ['custom-protocol']},
            'updater_signed': False, 'updater_public_key': config['plugins']['updater']['pubkey'],
            'files': hashes, **fields,
        }))
        if corrupt_hash:
            (dest / 'test.dmg').write_bytes(b'wrong artifact')

    def test_signing_key_mismatch_refuses_publish(self):
        import base64
        embedded = base64.b64encode(b'untrusted comment: test\n' + base64.b64encode(b'A' * 42) + b'\n').decode()
        secret = base64.b64encode(b'fixture secret').decode()
        def recreate(*args, **kwargs):
            self.assertEqual(Path(args[args.index('-s') + 1]).stat().st_mode & 0o777, 0o600)
            Path(args[args.index('-p') + 1]).write_bytes(b'untrusted comment: test\n' + base64.b64encode(b'B' * 42) + b'\n')
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(publisher, 'rotated_secrets', return_value=(secret, '')), \
                patch.object(publisher, 'command', side_effect=recreate):
            with self.assertRaisesRegex(SystemExit, 'does not match Cloud signing key'):
                publisher.signing_environment(False, embedded, Path(temporary))

    def test_dry_run_assembles_artifacts_with_verified_throwaway_signatures_and_no_github_writes(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / 'out'

            with patch.object(publisher, 'api', side_effect=self.ci_responses(event='pull_request', head_branch='pr').__getitem__), \
                    patch.object(publisher, 'docker_checks', return_value={'first_stable': 'v1.2.3'}), \
                    patch.object(publisher, 'command', side_effect=self.download_fixture) as command, \
                    patch.object(publisher, 'signing_environment', return_value=({}, 'throwaway-public')) as signing, \
                    patch.object(publisher, 'sign_and_verify', side_effect=lambda f, *args: (f.with_name(f.name + '.sig').write_text('verified-fixture'), 'verified-fixture')[1]), \
                    patch.object(publisher, 'rotated_secrets') as secrets:
                self.invoke('--dry-run', '--version', '0.0.1', '--commit', 'a' * 40,
                            '--run-id', '42', '--output', str(output))
                self.assertEqual(command.call_count, 1)
                self.assertTrue(signing.call_args.args[0])
                secrets.assert_not_called()
            manifest = json.loads((output / 'latest.json').read_text())
            self.assertEqual(manifest['version'], '0.0.1')
            self.assertEqual(manifest['platforms'], {'darwin-aarch64': {
                'signature': 'verified-fixture',
                'url': 'https://github.com/aidotmarket/vectoraiz/releases/download/native-v0.0.1/test.app.tar.gz',
            }})
            self.assertEqual((output / 'test.app.tar.gz.sig').read_text(), 'verified-fixture')
            self.assertTrue((output / 'test.dmg').is_file())
            self.assertTrue(json.loads((output / 'publish-evidence.json').read_text())['signatures_verified'])
            checksums = {}
            for line in (output / 'SHA256SUMS').read_text().splitlines():
                digest, name = line.split('  ', 1)
                checksums[name] = digest
                self.assertEqual(hashlib.sha256((output / name).read_bytes()).hexdigest(), digest)
            self.assertEqual(checksums.keys(), {
                'test.dmg', 'test.app.tar.gz', 'test.app.tar.gz.sig', 'latest.json',
                'mac-notices.txt', 'publish-evidence.json',
            })

    def test_invalid_packages_are_rejected_before_signing(self):
        cases = [
            ({'profile': 'debug'}, 'Expected the release-profile build'),
            ({'source_sha': 'b' * 40}, 'Artifact provenance/version mismatch'),
            ({'run_attempt': 1}, 'Artifact provenance/version mismatch'),
            ({'corrupt_hash': True}, 'Artifact hash mismatch: test.dmg'),
            ({'updater_public_key': 'wrong-key'}, 'Artifact embedded public key differs'),
            ({'desktop_build': {'version': '0.0.1', 'debug_assertions': False,
                                'features': ['custom-protocol', 'smoke-test']}},
             'Artifact desktop binary must use the release profile and production features'),
        ]
        for fields, error in cases:
            with self.subTest(fields=fields), tempfile.TemporaryDirectory() as temporary, \
                    patch.object(publisher, 'api', side_effect=self.ci_responses().__getitem__), \
                    patch.object(publisher, 'docker_checks'), \
                    patch.object(publisher, 'command', side_effect=lambda *args: self.download_fixture(*args, **fields)), \
                    patch.object(publisher, 'signing_environment') as sign:
                with self.assertRaisesRegex(SystemExit, error):
                    self.invoke('--dry-run', '--version', '0.0.1', '--commit', self.commit,
                                '--run-id', '42', '--output', str(Path(temporary) / 'out'))
                sign.assert_not_called()

    def test_invalid_ci_is_rejected_before_downloading_or_signing(self):
        cases = [
            ({'head_sha': 'b' * 40}, 'CI run does not match'),
            ({'path': '.github/workflows/other.yml'}, 'Wrong CI workflow'),
            ({'conclusion': 'failure'}, 'CI must be complete and green'),
            ({'event': 'pull_request'}, 'Publish only a native push build'),
        ]
        for fields, error in cases:
            with self.subTest(fields=fields), tempfile.TemporaryDirectory() as temporary, \
                    patch.object(publisher, 'api', side_effect=self.ci_responses(**fields).__getitem__), \
                    patch.object(publisher, 'command') as gh, patch.object(publisher, 'signing_environment') as sign:
                with self.assertRaisesRegex(SystemExit, error):
                    self.invoke('--publish', '--version', '0.0.1', '--commit', self.commit,
                                '--run-id', '42', '--output', str(Path(temporary) / 'out'))
                gh.assert_not_called()
                sign.assert_not_called()

    def test_execution_gate_rejects_skipped_release_check(self):
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(publisher, 'api', side_effect=self.ci_responses(step='skipped').__getitem__), \
                patch.object(publisher, 'command') as gh, patch.object(publisher, 'signing_environment') as sign:
            with self.assertRaisesRegex(SystemExit, 'Release installer execution step must pass'):
                self.invoke('--dry-run', '--version', '0.0.1', '--commit', self.commit,
                            '--run-id', '42', '--output', str(Path(temporary) / 'out'))
            gh.assert_not_called()
            sign.assert_not_called()

    def test_publish_rejects_existing_release_or_conflicting_tag_before_signing(self):
        releases_path = f'{self.source}/releases?per_page=100'
        tag_path = f'{self.source}/git/ref/tags/{self.tag}'
        for releases, tag, error in [
            ([], {'object': {'type': 'commit', 'sha': 'b' * 40}}, 'points to'),
            ([{'tag_name': self.tag, 'draft': False}], None, 'Release already exists'),
            ([{'tag_name': self.tag, 'draft': True}], None, 'Release already exists'),
        ]:
            api = self.ci_responses()
            api.update({f'{self.source}/compare/{self.commit}...native': {'status': 'ahead'},
                        releases_path: releases, tag_path: tag})
            with self.subTest(error=error, releases=releases), tempfile.TemporaryDirectory() as temporary, \
                    patch.object(publisher, 'api', side_effect=lambda path, **kwargs: api[path]), \
                    patch.object(publisher, 'command') as gh, patch.object(publisher, 'signing_environment') as sign:
                with self.assertRaisesRegex(SystemExit, error):
                    self.invoke('--publish', '--version', '0.0.1', '--commit', self.commit,
                                '--run-id', '42', '--output', str(Path(temporary) / 'out'))
                gh.assert_not_called()
                sign.assert_not_called()

    def test_public_and_override_release_commands(self):
        cases = [(publisher.SOURCE, None), ('other-owner/artifact-repo', None),
                 (publisher.SOURCE, 'tag'), (publisher.SOURCE, 'latest')]
        for dest, failure in cases:
            with self.subTest(dest=dest, failure=failure), tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary).resolve() / 'out'
                tag_path = f'repos/{dest}/git/ref/tags/{self.tag}'
                compare_path = f'{self.source}/compare/{self.commit}...native'
                responses = self.ci_responses()
                responses.update({
                    compare_path: {'status': 'identical'},
                    f'{self.source}/releases?per_page=100': [
                        {'tag_name': 'v1.2.3', 'prerelease': False, 'draft': False},
                        {'tag_name': 'v1.2.4-rc.2', 'prerelease': True, 'draft': True},
                        {'tag_name': 'v1.2.4-rc.1', 'prerelease': True, 'draft': False},
                    ],
                    tag_path: None,
                    f'repos/{dest}/releases/latest': {'tag_name': 'v1.2.3' if failure == 'latest' else self.tag},
                })
                if dest != publisher.SOURCE:
                    responses[f'repos/{dest}/git/commits/{self.commit}'] = {'sha': self.commit}
                    responses[f'repos/{dest}/releases?per_page=100'] = []

                def sign(*args):
                    responses[compare_path] = {'status': 'ahead'}
                    return 'verified-fixture'

                def command(*args):
                    if args[:3] == ('gh', 'run', 'download'):
                        self.download_fixture(*args)
                        return
                    self.assertEqual(responses[compare_path]['status'], 'ahead')
                    if args[:2] == ('gh', 'api'):
                        self.assertEqual(args, ('gh', 'api', f'repos/{dest}/git/refs', '-X', 'POST',
                                                '-f', f'ref=refs/tags/{self.tag}', '-f', f'sha={self.commit}'))
                        responses[tag_path] = {'object': {'type': 'commit', 'sha': self.commit}}
                        return
                    self.assertEqual(args[:4], ('gh', 'release', 'create', self.tag))
                    self.assertIn(output / 'test.dmg', args)
                    self.assertIn(output / 'test.app.tar.gz', args)
                    self.assertEqual(args[args.index('--repo') + 1], dest)
                    self.assertIn('--verify-tag', args)
                    self.assertEqual(args[args.index('--title') + 1], 'vectorAIz 0.0.1 beta for Mac (Apple Silicon)')
                    self.assertIn('--latest', args)
                    notes = Path(args[args.index('--notes-file') + 1]).read_text()
                    for text in ['not yet notarized by Apple', 'System Settings → Privacy & Security → Open Anyway',
                                 'macOS 13–14', 'Control-click vectorAIz → Open']:
                        self.assertIn(text, notes)
                    if failure == 'tag':
                        responses[tag_path]['object']['sha'] = 'b' * 40

                override = ('--dest', dest) if dest != publisher.SOURCE else ()
                with patch.object(publisher, 'api', side_effect=lambda path, **kwargs: responses[path]), \
                        patch.object(publisher, 'command', side_effect=command) as gh, \
                        patch.object(publisher, 'signing_environment', return_value=({}, 'public-fixture')), \
                        patch.object(publisher, 'sign_and_verify', side_effect=sign):
                    args = ('--publish', '--version', '0.0.1', '--commit', self.commit,
                            '--run-id', '42', '--output', str(output), *override)
                    if failure:
                        error = 'does not resolve to' if failure == 'tag' else 'releases/latest does not point'
                        with self.assertRaisesRegex(SystemExit, error):
                            self.invoke(*args)
                    else:
                        self.invoke(*args)
                    self.assertEqual(gh.call_count, 3)
                manifest = json.loads((output / 'latest.json').read_text())
                self.assertEqual(manifest['platforms']['darwin-aarch64']['url'],
                                 f'https://github.com/{dest}/releases/download/native-v0.0.1/test.app.tar.gz')
                evidence = json.loads((output / 'publish-evidence.json').read_text())
                self.assertEqual(evidence['docker_checks'], {'first_stable': 'v1.2.3', 'first_prerelease': 'v1.2.4-rc.1'})


class NoticeGenerators(unittest.TestCase):
    def test_generator_failure_stops_before_combining_and_keeps_prior_output(self):
        spec = importlib.util.spec_from_file_location('notices', Path(__file__).with_name('native-generate-notices.py'))
        notices = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(notices)
        worker_dependencies = {
            'charset': '0.1.5',
            'data-encoding': '2.11.1',
            'mailparse': '0.16.1',
            'quoted_printable': '0.5.1',
        }
        pack_dependencies = {'csv': '1.4.0', 'regex': '1.12.2'}
        rust_notices = 'Rust licence\n' + ''.join(
            f'- {name} {version}\n' for name, version in (worker_dependencies | pack_dependencies).items())
        worker_tree = ''.join(f'{name} v{version}\n' for name, version in worker_dependencies.items())
        pack_tree = ''.join(f'{name} v{version}\n' for name, version in pack_dependencies.items())
        for failing in range(5):
            with self.subTest(generator=failing), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                output = root / 'THIRD_PARTY_NOTICES'
                output.write_text('prior output')
                folder = root / 'docs/native-worker-licenses'
                folder.mkdir(parents=True)
                (folder / 'manifest.json').write_text('[]')
                calls = []

                def generate(argv, **kwargs):
                    calls.append(argv)
                    if len(calls) - 1 == failing:
                        raise subprocess.CalledProcessError(1, argv)
                    if '-o' in argv:
                        Path(argv[argv.index('-o') + 1]).write_text(rust_notices)
                    elif argv[:2] == ['cargo', 'tree']:
                        tree = pack_tree if 'vz-pack' in argv else worker_tree
                        return subprocess.CompletedProcess(argv, 0, stdout=tree)
                    else:
                        kwargs['stdout'].write(b'licence')

                with patch.object(notices, 'ROOT', root), \
                        patch.object(notices.subprocess, 'run', side_effect=generate), \
                        self.assertRaises(subprocess.CalledProcessError):
                    notices.main([])
                self.assertEqual(len(calls), failing + 1)
                self.assertEqual(output.read_text(), 'prior output')

    def test_worker_notice_hashes_accept_crlf_and_reject_changed_text(self):
        spec = importlib.util.spec_from_file_location('notices', Path(__file__).with_name('native-generate-notices.py'))
        notices = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(notices)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            folder = root / 'docs/native-worker-licenses'
            folder.mkdir(parents=True)
            source = b'MIT licence\nCopyright holder\n'
            (folder / 'manifest.json').write_text(json.dumps([{
                'name': 'dependency', 'version': '1.0', 'file': 'license.txt',
                'license_sha256': hashlib.sha256(source).hexdigest(),
            }]))
            with patch.object(notices, 'ROOT', root):
                for data in [source, source.replace(b'\n', b'\r\n')]:
                    (folder / 'license.txt').write_bytes(data)
                    result = notices.complete_worker_notices('', 'dependency v1.0\n')
                    self.assertIn(source.decode(), result)
                    self.assertNotIn('\r', result)
                (folder / 'license.txt').write_bytes(source + b'changed')
                with self.assertRaisesRegex(SystemExit, 'Worker licence text changed'):
                    notices.complete_worker_notices('', 'dependency v1.0\n')

    def test_worker_notices_cover_bundle_and_refuse_unlisted_dependencies(self):
        spec = importlib.util.spec_from_file_location('notices', Path(__file__).with_name('native-generate-notices.py'))
        notices = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(notices)
        tree = 'vz-parser-worker v0.0.26 (/private/workspace)\nrust-ini v0.21.3\nordered-multimap v0.7.3\ndlv-list v0.5.2\nserde v1.0.229 (*)\n'
        text = notices.complete_worker_notices('- serde 1.0.229\n', tree)
        for dependency in ['rust-ini 0.21.3', 'ordered-multimap 0.7.3', 'dlv-list 0.5.2']:
            self.assertIn('- ' + dependency, text)
        self.assertEqual(notices.complete_worker_notices(text, tree), text)
        with self.assertRaisesRegex(SystemExit, 'missing from third-party notices'):
            notices.complete_worker_notices(text, tree + 'unknown v1.0.0\n')


class HelperDiagnostics(unittest.TestCase):
    def test_failed_helper_retains_private_stderr_without_printing_values(self):
        def fail(*args, **kwargs):
            kwargs['stderr'].write(b'private diagnostic fixture')
            raise subprocess.CalledProcessError(9, args, output=b'secret stdout fixture')
        with patch.object(publisher, 'command', side_effect=fail):
            with self.assertRaises(SystemExit) as caught:
                publisher.rotated_secrets()
        message = str(caught.exception)
        self.assertNotIn('fixture', message)
        path = Path(message.split('private stderr: ', 1)[1])
        self.addCleanup(path.unlink)
        self.assertEqual(path.read_bytes(), b'private diagnostic fixture')
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)


class PackageGate(unittest.TestCase):
    notices = ('THIRD_PARTY_NOTICES — Rust dependencies\nRust licence\n'
               'llama.cpp revision\nNative licence\n'
               'PDFium chromium/8111:\nPDFium licence\n'
               'Provisional model licences and source notices:\nModel licence\n'
               'Release model licences and source notices:\nRelease licence\n'
               'UI npm dependencies\nnpm licence\n')

    def test_public_ci_package_uses_only_production_features(self):
        workflow = (version.ROOT / '.github/workflows/native-ci.yml').read_text()
        for line in [
            'cargo build --locked --release --workspace --features vectoraiz-native/custom-protocol --bin vz-parser-worker --bin vectoraiz-cli --bin vectoraiz-mcp',
            'python scripts/native-package.py prepare --profile release',
            'npm run tauri -- build --ci --features custom-protocol --bundles app --config src-tauri/gen/stage1.conf.json -- --locked',
            'python scripts/native-package.py collect --profile release',
            'python scripts/native-package.py verify-release',
        ]:
            self.assertIn('        run: ' + line + '\n', workflow)
        for name in ['tauri.conf.json', 'tauri.stage1.conf.json', 'gen/stage1.conf.json']:
            path = version.ROOT / 'app/src-tauri' / name
            if path.exists():
                configured = json.loads(path.read_text()).get('build', {}).get('features', [])
                self.assertLessEqual(set(configured), {'custom-protocol'}, str(path))
        features = tomllib.loads((version.ROOT / 'app/src-tauri/Cargo.toml').read_text())['features']
        self.assertEqual(set(features), {'custom-protocol', 'listing-preview-test-switch', 'smoke-test', 'ui-test'})
        for feature in features:
            main = (version.ROOT / 'app/src-tauri/src/main.rs').read_text()
            self.assertRegex(main, rf'"{feature}",\s*cfg!\(feature = "{feature}"\)')
        self.assertIn('if: github.event_name == \'pull_request\'\n        run: |\n'
                      '          changes="$(git diff --name-only HEAD^1 HEAD -- .github/workflows/native-ci.yml '
                      'scripts/native-package.py scripts/native_release_bundle.py scripts/publish-test-build.py '
                      'Cargo.toml Cargo.lock rust-toolchain.toml app/src-tauri)"\n', workflow)
        self.assertIn('echo \'packaging=true\' >> "$GITHUB_OUTPUT"', workflow)
        constraints = ('        if: runner.os == \'macOS\' && ((github.event_name == \'push\' && '
                       'github.ref == \'refs/heads/native\') || steps.release-scope.outputs.packaging == \'true\')\n')
        for step in ['Build release sidecars for macOS', 'Prepare release bundle inputs',
                     'Package ad-hoc macOS release app', 'Collect release installer and unsigned update archive',
                     'Verify and execute release installer']:
            self.assertIn(f'      - name: {step}\n' + constraints, workflow)

    def test_dev_strip_is_scoped_to_stage1_rust_build_steps(self):
        workflow = (version.ROOT / '.github/workflows/native-ci.yml').read_text()
        key = 'CARGO_PROFILE_DEV_STRIP'
        steps = [
            'Build stage 1 sidecars for macOS',
            'Package ad-hoc macOS app (no updater signing key)',
        ]
        for step in steps:
            with self.subTest(step=step):
                self.assertRegex(workflow, rf"(?m)^      - name: {re.escape(step)}\n"
                                 rf"(?:        if: [^\n]+\n)?        env:\n"
                                 rf"          {key}: 'true'$")
        self.assertEqual(workflow.count(key), len(steps))

    def package_module(self):
        spec = importlib.util.spec_from_file_location('package', Path(__file__).with_name('native-package.py'))
        package = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(package)
        return package

    def test_prepare_refuses_missing_or_empty_notice_sections(self):
        package = self.package_module()
        headers = ['THIRD_PARTY_NOTICES — Rust dependencies', 'llama.cpp ',
                   'PDFium chromium/8111:', 'Provisional model licences and source notices:',
                   'Release model licences and source notices:', 'UI npm dependencies']
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'Cargo.toml').write_text('[workspace.package]\nversion="0.0.1"\n')
            notices = root / 'THIRD_PARTY_NOTICES'
            notices.write_text(self.notices, encoding='utf-8')
            package.validate_notices(notices)
            for header in headers:
                with self.subTest(missing=header):
                    notices.write_text(self.notices.replace(header, ''), encoding='utf-8')
                    with patch.object(package, 'ROOT', root), \
                            patch.object(package.platform, 'system', return_value='Darwin'), \
                            patch.object(package.platform, 'machine', return_value='arm64'), \
                            patch.object(sys, 'argv', ['native-package.py', 'prepare']), \
                            self.assertRaisesRegex(SystemExit, 'Incomplete third-party notices'):
                        package.main()
            for body in ['Rust licence', 'PDFium licence', 'Model licence', 'Release licence', 'npm licence']:
                with self.subTest(empty=body):
                    notices.write_text(self.notices.replace(body, ''), encoding='utf-8')
                    with self.assertRaisesRegex(SystemExit, 'empty'):
                        package.validate_notices(notices)

    def test_dmg_retry_is_bounded_and_preserves_failure(self):
        package = self.package_module()
        failure = subprocess.CalledProcessError(1, ['hdiutil', 'create'])
        with patch.object(package, 'run', side_effect=[failure, None]) as run, \
                patch.object(package.time, 'sleep') as sleep:
            package.create_dmg('stage', 'image.dmg')
            self.assertEqual(run.call_count, 2)
            sleep.assert_called_once_with(2)
        with patch.object(package, 'run', side_effect=failure) as run, \
                patch.object(package.time, 'sleep') as sleep:
            with self.assertRaises(subprocess.CalledProcessError):
                package.create_dmg('stage', 'image.dmg')
            self.assertEqual(run.call_count, 4)
            self.assertEqual(sleep.call_count, 3)

    def test_prepare_drops_cached_models_and_stale_resources(self):
        config = json.loads((Path(__file__).resolve().parents[1] / 'app/src-tauri/tauri.stage1.conf.json').read_text())
        self.assertEqual(config['bundle']['resources']['gen/bundle/providers.json'], 'providers.json')
        package = self.package_module()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in ['.assets/pdfium/lib/libpdfium.dylib', '.assets/huge.gguf',
                         'app/src-tauri/gen/bundle/assets/stale.gguf',
                         'spike/fixtures/models.json', 'spike/fixtures/models.release.json', 'spike/fixtures/providers.json', 'THIRD_PARTY_NOTICES',
                         'target/debug/vz-parser-worker', 'target/debug/vectoraiz-mcp',
                         'target/debug/vectoraiz-cli', 'target/debug/vz-vision-ocr']:
                file = root / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b'fixture')
            (root / 'spike/fixtures/models.release.json').write_text('release pins')
            (root / 'Cargo.toml').write_text('[workspace.package]\nversion="0.0.1"\n')
            (root / 'THIRD_PARTY_NOTICES').write_text(self.notices, encoding='utf-8')
            (root / 'app/src-tauri/tauri.stage1.conf.json').write_text('{"bundle":{"externalBin":[]}}')
            with patch.object(package, 'ROOT', root), patch.object(package.platform, 'system', return_value='Darwin'), \
                    patch.object(package.platform, 'machine', return_value='arm64'), \
                    patch.object(package, 'run') as run, \
                    patch.object(sys, 'argv', ['native-package.py', 'prepare']):
                package.main()
            run.assert_called_once_with('strip', '-x', root / 'app/src-tauri/gen/bin/vz-vision-ocr-aarch64-apple-darwin')
            bundle = root / 'app/src-tauri/gen/bundle'
            self.assertEqual((bundle / 'models.json').read_bytes(),
                             (root / 'spike/fixtures/models.release.json').read_bytes())
            self.assertEqual((bundle / 'providers.json').read_bytes(),
                             (root / 'spike/fixtures/providers.json').read_bytes())
            self.assertEqual(list(bundle.rglob('*.gguf')), [])
            self.assertTrue((bundle / 'assets/pdfium/lib/libpdfium.dylib').is_file())

    def test_collect_replaces_cached_installers_and_provenance(self):
        package = self.package_module()
        for profile in ['debug', 'release']:
            with self.subTest(profile=profile), tempfile.TemporaryDirectory() as temporary:
                self.collect_fixture(package, Path(temporary), profile)

    def collect_fixture(self, package, root, profile):
        output = root / ('target/stage1' if profile == 'debug' else 'target/stage1-release')
        bundle = root / f'target/{profile}/bundle/macos'
        for file in [output / 'old.dmg', output / 'build-stale.json',
                     bundle / 'vectorAIz.app/Contents/MacOS/vectoraiz', root / 'THIRD_PARTY_NOTICES']:
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(b'fixture')
        (root / 'Cargo.toml').write_text('[workspace.package]\nversion="0.0.1"\n')
        config = root / 'app/src-tauri/tauri.conf.json'
        config.parent.mkdir(parents=True)
        config.write_text('{"plugins":{"updater":{"pubkey":"public-fixture"}}}')

        def run_package(*args):
            if args[0] == 'tar':
                self.assertEqual(args[-2], bundle)
                args[2].write_bytes(b'update archive')

        build_info = {'version': '0.0.1', 'debug_assertions': False, 'features': ['custom-protocol']}
        flags = ['--profile', profile] if profile == 'release' else []
        with patch.object(package, 'ROOT', root), patch.object(package.platform, 'system', return_value='Darwin'), \
                patch.object(package.platform, 'machine', return_value='arm64'), \
                patch.dict(os.environ, {'SOURCE_SHA': 'a' * 40, 'GITHUB_RUN_ID': '42', 'GITHUB_RUN_ATTEMPT': '2'}), \
                patch.object(package, 'run', side_effect=run_package), \
                patch.object(package, 'create_dmg', side_effect=lambda staging, output: output.write_bytes(b'dmg')), \
                patch.object(package, 'desktop_build_info', return_value=build_info) as desktop, \
                patch.object(sys, 'argv', ['native-package.py', 'collect', *flags]):
            package.main()
            package.main()
        self.assertFalse((output / 'old.dmg').exists())
        self.assertFalse((output / 'build-stale.json').exists())
        manifest = json.loads((output / 'build-aarch64-apple-darwin.json').read_text())
        self.assertEqual(manifest['profile'], profile)
        self.assertEqual(set(manifest['files']), {
            'vectorAIz_0.0.1_aarch64.dmg', 'vectorAIz_0.0.1_aarch64.app.tar.gz',
            'THIRD_PARTY_NOTICES-aarch64-apple-darwin.txt',
        })
        if profile == 'release':
            self.assertEqual(desktop.call_count, 2)
            self.assertEqual(manifest['desktop_build'], build_info)
            self.assertEqual((manifest['run_id'], manifest['run_attempt']), (42, 2))
        else:
            desktop.assert_not_called()
            self.assertNotIn('desktop_build', manifest)

    def test_release_verifier_rejects_wrong_cli_version_and_detaches(self):
        package = self.package_module()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.collect_fixture(package, root, 'release')
            build_info = {'version': '0.0.1', 'debug_assertions': False, 'features': ['custom-protocol']}
            result = subprocess.CompletedProcess([], 0, stdout='{"status":"OK","version":"0.0.2"}')
            with patch.object(package, 'run', return_value=result) as run, \
                    patch.object(package, 'verify_installed_resources') as verify, \
                    patch.object(package, 'desktop_build_info', return_value=build_info), \
                    contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(SystemExit, 'Expected self-test OK at version 0.0.1'):
                    package.verify_release(root / 'target', '0.0.1', 'aarch64-apple-darwin')
                self.assertEqual(verify.call_args.args[0].name, 'vectorAIz.app')
                self.assertEqual(run.call_args_list[-2].args[1], 'self-test')
                self.assertEqual(run.call_args.args[:2], ('hdiutil', 'detach'))


def load_tests(loader, tests, pattern):
    # Keep the bake-off's offline scoring/download tests in the existing Python gate.
    tests.addTests(loader.discover(str(Path(__file__).resolve().parents[1] / 'spike/bakeoff'), pattern='test_*.py'))
    # Offline Developer ID signing/notarization tests (no Apple tools run).
    tests.addTests(loader.discover(str(Path(__file__).resolve().parent), pattern='test_apple_signing.py'))
    tests.addTests(loader.discover(str(Path(__file__).resolve().parent), pattern='test_publish_test_build.py'))
    return tests


if __name__ == '__main__':
    unittest.main()
