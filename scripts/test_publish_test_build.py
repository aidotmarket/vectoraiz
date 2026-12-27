"""Publisher tests with synthetic credentials and local CI artifacts."""
from contextlib import ExitStack
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import apple_signing
from test_apple_signing import FakeApple, make_app, synthetic_environment

spec = importlib.util.spec_from_file_location('build_tests', Path(__file__).with_name('native-build-tests.py'))
build_tests = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build_tests)
publisher = build_tests.publisher


class Extraction(unittest.TestCase):
    def test_unsafe_members(self):
        for name, link in [
            ('../outside', None), ('/absolute', None), ('vectorAIz.app/../outside', None),
            ('vectorAIz.app/link', '/Applications'), ('vectorAIz.app/link', '../outside'),
            ('vectorAIz.app/Contents/link', '../../outside'), ('vectorAIz.app/link', 'missing'),
        ]:
            with self.subTest(name=name, link=link), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                archive = root / 'app.tar.gz'
                with tarfile.open(archive, 'w:gz') as bundle:
                    member = tarfile.TarInfo(name)
                    if link:
                        member.type = tarfile.SYMTYPE
                        member.linkname = link
                    bundle.addfile(member)
                stage = root / 'stage'
                stage.mkdir()
                with self.assertRaises(tarfile.FilterError):
                    publisher.extract_app(archive, stage)
                self.assertFalse((root / 'outside').exists())

    def test_updater_rejects_bad_members_before_apple_checks(self):
        for name, kind, link in [
            ('._vectorAIz.app', tarfile.REGTYPE, ''),
            ('vectorAIz.app/Contents/._file', tarfile.REGTYPE, ''),
            ('vectorAIz.app/copy', tarfile.LNKTYPE, 'vectorAIz.app/file'),
            ('other/file', tarfile.REGTYPE, ''),
            ('/vectorAIz.app/file', tarfile.REGTYPE, ''),
            ('vectorAIz.app/../file', tarfile.REGTYPE, ''),
            ('vectorAIz.app/link', tarfile.SYMTYPE, '/Applications'),
            ('vectorAIz.app/link', tarfile.SYMTYPE, '../outside'),
            ('vectorAIz.app/link', tarfile.SYMTYPE, 'missing'),
            ('vectorAIz.app/fifo', tarfile.FIFOTYPE, ''),
            ('vectorAIz.app', tarfile.DIRTYPE, ''),
            ('vectorAIz.app/file', tarfile.REGTYPE, ''),
        ]:
            with self.subTest(name=name, kind=kind), tempfile.TemporaryDirectory() as work:
                archive = Path(work) / 'app.tar.gz'
                with tarfile.open(archive, 'w:gz') as bundle:
                    root = tarfile.TarInfo('vectorAIz.app')
                    root.type = tarfile.DIRTYPE
                    bundle.addfile(root)
                    bundle.addfile(tarfile.TarInfo('vectorAIz.app/file'))
                    member = tarfile.TarInfo(name)
                    member.type = kind
                    member.linkname = link
                    bundle.addfile(member)
                signer = Mock()
                with self.assertRaises((tarfile.FilterError, FileExistsError)):
                    publisher.verify_updater_archive(archive, signer)
                signer.run.assert_not_called()

    def test_host_tar_sidecars_and_hard_links_are_absent_from_repack(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work).resolve()
            app = make_app(root)
            binary = app / 'Contents/MacOS/vectoraiz'
            binary.chmod(0o751)
            copy = binary.with_name('copy')
            os.link(binary, copy)
            (app / 'Contents/link').symlink_to('../Contents/MacOS/vectoraiz')
            (app / 'Contents/._file').touch()
            (app.parent / '._vectorAIz.app').touch()
            bad = root / 'host.tar.gz'
            rtk = ['rtk', 'proxy'] if shutil.which('rtk') else []
            subprocess.run([*rtk, '/usr/bin/tar', '-czf', bad, '-C', app.parent,
                            '._vectorAIz.app', app.name], check=True, env=dict(os.environ, COPYFILE_DISABLE='1'))
            with tarfile.open(bad) as bundle:
                self.assertIn('._vectorAIz.app', bundle.getnames())
                self.assertIn('vectorAIz.app/Contents/._file', bundle.getnames())
                self.assertTrue(any(member.islnk() for member in bundle))
            with self.assertRaises(tarfile.FilterError):
                publisher.verify_updater_archive(bad, Mock())
            stage = root / 'stage'
            stage.mkdir()
            with self.assertRaisesRegex(tarfile.FilterError, 'hard links'):
                publisher.extract_app(bad, stage)

            clean = root / 'clean.tar.gz'
            publisher.write_updater_archive(app, clean)
            with tarfile.open(clean) as bundle:
                self.assertEqual({Path(m.name).parts[0] for m in bundle}, {app.name})
                self.assertFalse(any(m.islnk() or Path(m.name).name.startswith('._') for m in bundle))
                self.assertEqual(bundle.getmember('vectorAIz.app/Contents/MacOS/vectoraiz').mode, 0o751)
                self.assertEqual(bundle.getmember('vectorAIz.app/Contents/link').linkname, '../Contents/MacOS/vectoraiz')
                self.assertEqual(bundle.extractfile('vectorAIz.app/Contents/MacOS/copy').read(), binary.read_bytes())
            def check_extracted(argv, label):
                extracted = argv[-1] / 'Contents'
                self.assertEqual((extracted / 'link').resolve(), extracted / 'MacOS/vectoraiz')
                self.assertEqual((extracted / 'MacOS/copy').stat().st_mode & 0o777, 0o751)

            signer = Mock()
            signer.run.side_effect = check_extracted
            publisher.verify_updater_archive(clean, signer)
            self.assertEqual(signer.run.call_count, 2)


class DeveloperIdPublisher(unittest.TestCase):
    stem = 'vectorAIz_0.0.1_aarch64'

    def setUp(self):
        self.ci = build_tests.PublisherGate()
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        self.output = self.root / 'out'
        self.archive = self.output / (self.stem + '.app.tar.gz')
        self.dmg = self.output / (self.stem + '.dmg')
        self.credentials = synthetic_environment()
        self.events = []
        self.apple = FakeApple(self.credentials, self.events)
        self.responses = self.ci.ci_responses()
        self.responses.update({
            f'{self.ci.source}/compare/{self.ci.commit}...native': {'status': 'identical'},
            f'{self.ci.source}/releases?per_page=100': [],
            f'{self.ci.source}/git/ref/tags/{self.ci.tag}': None,
        })
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.object(publisher, 'api', side_effect=lambda path, **kwargs: self.responses[path]))
        stack.enter_context(patch.object(publisher, 'command', side_effect=self.command))
        stack.enter_context(patch.object(subprocess, 'run', side_effect=self.run_tool))
        self.updater = stack.enter_context(patch.object(publisher, 'signing_environment', return_value=({}, 'public')))
        self.sign = stack.enter_context(patch.object(publisher, 'sign_and_verify', side_effect=self.minisign))

    def command(self, *args, **kwargs):
        if args[:3] == ('gh', 'run', 'download'):
            self.ci.download_fixture(*args)
            manifest = next(Path(args[-1]).rglob('build-*.json'))
            build = json.loads(manifest.read_text())
            app = make_app(self.root)
            (app / 'Contents/link').symlink_to('MacOS/vectoraiz')
            for suffix in ['.app.tar.gz', '.dmg']:
                name = self.stem + suffix
                file = manifest.parent / name
                (manifest.parent / ('test' + suffix)).rename(file)
                del build['files']['test' + suffix]
                if suffix == '.app.tar.gz':
                    with tarfile.open(file, 'w:gz') as bundle:
                        bundle.add(app, arcname=app.name)
                build['files'][name] = publisher.sha256(file)
            self.ci_hashes = {name: build['files'][name] for name in (self.archive.name, self.dmg.name)}
            manifest.write_text(json.dumps(build))
        elif args[:2] == ('gh', 'api'):
            self.responses[f'{self.ci.source}/git/ref/tags/{self.ci.tag}'] = {
                'object': {'type': 'commit', 'sha': self.ci.commit}}
        elif args[:3] == ('gh', 'release', 'create'):
            self.assertEqual([p for p in args if isinstance(p, Path) and p.name.endswith('.app.tar.gz')],
                             [self.archive])
            self.assertEqual([p for p in args if isinstance(p, Path) and p.name.endswith('.dmg')], [self.dmg])
            self.assertEqual(publisher.sha256(self.archive), self.signed_hash)
            self.assertEqual(self.dmg.read_bytes(), b'rebuilt-stapled')
            self.assertIn('Apple notarized', Path(args[args.index('--notes-file') + 1]).read_text())
            self.responses[f'{self.ci.source}/releases/latest'] = {'tag_name': self.ci.tag}
        elif args[0] == 'env':
            self.assertEqual(args[-2:], ('prod', '/koskadeux'))
            self.assertTrue(set(apple_signing.REQUIRED_ENV).isdisjoint(kwargs['env']))
            self.assertFalse(any(value in args for value in self.credentials.values()))
            self.assertEqual(os.fstat(kwargs['stderr'].fileno()).st_mode & 0o777, 0o600)
            self.assertIs(kwargs['stdout'], subprocess.PIPE)
            self.events.append(('cloud', args[-3]))
            return subprocess.CompletedProcess(args, 0, self.credentials[args[-3]].encode())
        else:
            self.fail(f'Unexpected command {args[:3]}')

    def run_tool(self, argv, **kwargs):
        if argv[:2] == ['hdiutil', 'create']:
            stage = Path(argv[argv.index('-srcfolder') + 1])
            self.assertEqual((stage / 'Applications').readlink(), Path('/Applications'))
            self.assertTrue((stage / 'vectorAIz.app/stapled').is_file())
            Path(argv[-1]).write_bytes(b'rebuilt')
            self.events.append(('dmg',))
            return subprocess.CompletedProcess(argv, 0)
        result = self.apple(argv, **kwargs)
        if argv[:3] == ['xcrun', 'stapler', 'staple']:
            target = Path(argv[3])
            if target.is_dir():
                (target / 'stapled').touch()
            else:
                target.write_bytes(target.read_bytes() + b'-stapled')
        return result

    def minisign(self, file, *args):
        self.assertEqual(file, self.archive)
        self.assertEqual(self.dmg.read_bytes(), b'rebuilt-stapled')
        checks = [argv for argv, _ in self.apple.calls if argv[:4] == ['codesign', '--verify', '--deep', '--strict']]
        self.assertEqual(len(checks), 2)
        self.assertNotEqual(checks[0][-1], checks[1][-1])
        self.assertIn(['xcrun', 'stapler', 'validate', checks[1][-1]], [argv for argv, _ in self.apple.calls])
        self.assertIn([checks[0][-1] + '/Contents/MacOS/vectoraiz', '--build-info'],
                      [argv for argv, _ in self.apple.calls])
        with tarfile.open(file) as bundle:
            self.assertIn('vectorAIz.app/stapled', bundle.getnames())
            self.assertEqual(bundle.getmember('vectorAIz.app/Contents/MacOS/vectoraiz').mode & 0o111, 0o111)
            self.assertEqual(bundle.getmember('vectorAIz.app/Contents/link').linkname, 'MacOS/vectoraiz')
        self.signed_hash = publisher.sha256(file)
        file.with_name(file.name + '.sig').write_text('verified-final')
        return 'verified-final'

    def invoke(self, mode):
        self.ci.invoke(mode, '--apple-signing', 'developer-id', '--version', '0.0.1',
                       '--commit', self.ci.commit, '--run-id', '42', '--output', str(self.output))

    def test_developer_id_dry_run(self):
        with patch.object(publisher, 'check_release_target') as target:
            self.invoke('--dry-run')
            target.assert_not_called()
        self.assertEqual([event[1] for event in self.events if event[0] == 'cloud'],
                         list(apple_signing.REQUIRED_ENV))
        self.assertTrue(self.updater.call_args.args[0])
        self.sign.assert_called_once()
        self.assertEqual([event[0] for event in self.events if event[0] in ('spctl', 'dmg')],
                         ['spctl', 'dmg', 'spctl'])
        publisher.verify_updater_archive(self.archive, Mock())
        evidence = json.loads((self.output / 'publish-evidence.json').read_text())
        self.assertEqual(evidence['macos_signing'], 'developer-id')
        self.assertEqual(evidence['replaced_ci_hashes'], self.ci_hashes)
        latest = json.loads((self.output / 'latest.json').read_text())['platforms']['darwin-aarch64']
        self.assertEqual(latest['signature'], 'verified-final')
        self.assertTrue(latest['url'].endswith(self.archive.name))
        checksums = (self.output / 'SHA256SUMS').read_text().splitlines()
        self.assertIn(f'{self.signed_hash}  {self.archive.name}', checksums)
        self.assertIn(f"{hashlib.sha256(b'rebuilt-stapled').hexdigest()}  {self.dmg.name}", checksums)
        self.assertIsNone(self.responses[f'{self.ci.source}/git/ref/tags/{self.ci.tag}'])
        self.assertNotIn(f'{self.ci.source}/releases/latest', self.responses)

    def test_untrusted_dry_runs_stop_before_credentials_or_signing(self):
        for fields, status, error in [
            ({'event': 'pull_request'}, 'identical', 'native push'),
            ({'head_branch': 'feature'}, 'identical', 'native push'),
            ({}, 'diverged', 'Source is not on native'),
        ]:
            with self.subTest(fields=fields, status=status), \
                    patch.object(publisher, 'apple_credentials') as credentials, \
                    patch.object(publisher, 'sign_macos_release') as sign:
                self.responses[self.ci.run_path] = self.ci.ci_responses(**fields)[self.ci.run_path]
                self.responses[f'{self.ci.source}/compare/{self.ci.commit}...native'] = {'status': status}
                with self.assertRaisesRegex(SystemExit, error):
                    self.invoke('--dry-run')
                credentials.assert_not_called()
                sign.assert_not_called()
                self.updater.assert_not_called()
                self.assertFalse(self.output.exists())

    def test_failed_updater_signature_verification_blocks_minisign(self):
        self.apple.fail = lambda argv, words: argv[:2] == ['codesign', '--verify'] and 'vz-updater-' in argv[-1]
        with self.assertRaises(apple_signing.SigningError):
            self.invoke('--dry-run')
        self.updater.assert_not_called()
        self.sign.assert_not_called()

    def test_failed_updater_staple_validation_blocks_minisign(self):
        self.apple.fail = lambda argv, words: argv[:3] == ['xcrun', 'stapler', 'validate'] and 'vz-updater-' in argv[-1]
        with self.assertRaises(apple_signing.SigningError):
            self.invoke('--dry-run')
        self.updater.assert_not_called()
        self.sign.assert_not_called()

    def test_publish_uploads_only_final_mac_assets(self):
        self.invoke('--publish')
        self.assertFalse(self.updater.call_args.args[0])
        self.assertEqual(self.responses[f'{self.ci.source}/releases/latest']['tag_name'], self.ci.tag)

    def test_credentials_scrubbed_on_validation_failure(self):
        self.credentials.pop('APPLE_TEAM_ID')
        with patch.object(publisher, 'cloud_secrets', return_value=self.credentials):
            with self.assertRaisesRegex(apple_signing.SigningError, 'APPLE_TEAM_ID'):
                publisher.apple_credentials()
        self.assertEqual(self.credentials, {})

    def test_failed_dmg_notarization_blocks_publish(self):
        self.apple.statuses = ['Accepted', 'Invalid']
        with self.assertRaisesRegex(apple_signing.SigningError, 'was not accepted'):
            self.invoke('--publish')
        self.updater.assert_not_called()
        self.sign.assert_not_called()
        self.assertFalse(list(self.output.iterdir()))

    def test_empty_credential_blocks_publish(self):
        self.credentials['APPLE_DEVELOPER_ID_P12_PASSWORD'] = ''
        with self.assertRaisesRegex(apple_signing.SigningError, 'APPLE_DEVELOPER_ID_P12_PASSWORD'):
            self.invoke('--publish')
        self.assertFalse(self.apple.calls)
        self.updater.assert_not_called()
        self.assertFalse(list(self.output.iterdir()))


if __name__ == '__main__':
    unittest.main()
