"""Publisher tests with synthetic credentials and local CI artifacts."""
from contextlib import ExitStack
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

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
            ('vectorAIz.app/Contents/link', '../../outside'),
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


class DeveloperIdPublisher(unittest.TestCase):
    stem = 'vectorAIz_0.0.1_aarch64'

    def setUp(self):
        self.ci = build_tests.PublisherGate()
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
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
        elif args[:2] == ('tar', '-czf'):
            self.events.append(('tar',))
            with tarfile.open(args[2], 'w:gz') as bundle:
                bundle.add(args[4] / args[5], arcname=args[5])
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
        self.invoke('--dry-run')
        self.assertEqual([event[1] for event in self.events if event[0] == 'cloud'],
                         list(apple_signing.REQUIRED_ENV))
        self.assertTrue(self.updater.call_args.args[0])
        self.sign.assert_called_once()
        self.assertEqual([event[0] for event in self.events if event[0] in ('spctl', 'tar', 'dmg')],
                         ['spctl', 'tar', 'dmg', 'spctl'])
        self.assertTrue(any(argv[:5] == ['codesign', '--verify', '--deep', '--strict', '--verbose=2']
                            for argv, _ in self.apple.calls))
        evidence = json.loads((self.output / 'publish-evidence.json').read_text())
        self.assertEqual(evidence['macos_signing'], 'developer-id')
        latest = json.loads((self.output / 'latest.json').read_text())['platforms']['darwin-aarch64']
        self.assertEqual(latest['signature'], 'verified-final')
        self.assertTrue(latest['url'].endswith(self.archive.name))
        checksums = (self.output / 'SHA256SUMS').read_text().splitlines()
        self.assertIn(f'{self.signed_hash}  {self.archive.name}', checksums)
        self.assertIn(f"{hashlib.sha256(b'rebuilt-stapled').hexdigest()}  {self.dmg.name}", checksums)
        self.assertIsNone(self.responses[f'{self.ci.source}/git/ref/tags/{self.ci.tag}'])
        self.assertNotIn(f'{self.ci.source}/releases/latest', self.responses)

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
