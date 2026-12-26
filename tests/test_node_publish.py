"""Release eligibility and full package verification."""
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile


script = Path(__file__).resolve().parents[1] / 'tools/prepare-node-release.py'
spec = importlib.util.spec_from_file_location('prepare_node_release', script)
publish = importlib.util.module_from_spec(spec)
spec.loader.exec_module(publish)


class PublishPackageTest(unittest.TestCase):
    def test_ui_regression_requires_a_matching_passed_test(self):
        with patch.object(publish.subprocess, 'run') as run:
            run.return_value.returncode = 0
            for report in (b'<testcase name="tests/fixture.cjs"/>',
                           b'<testcase name="another"/>',
                           b'<testcase name="fixture skipped"><skipped/></testcase>'):
                run.return_value.stdout = b'<testsuites>' + report + b'</testsuites>'
                with self.assertRaisesRegex(RuntimeError, 'No matching UI'):
                    publish.ui_regression('tests/fixture.cjs', 'fixture')
            run.return_value.stdout = b'<testsuites><testcase name="fixture success"/></testsuites>'
            publish.ui_regression('tests/fixture.cjs', 'fixture')

    def test_stable_retry_requires_an_exact_request_and_no_existing_tag(self):
        stable = {"version": "1.1.1"}
        event = {"head_commit": {"message": "修复验收\n\nRelease-Retry: v1.1.1"}}
        with patch.object(publish, "remote_tag", return_value=None) as lookup:
            self.assertFalse(publish.should_publish(stable, stable, {}))
            old = {"version": "1.1.0"}
            self.assertFalse(publish.should_publish(old, old, event))
            lookup.assert_not_called()
            self.assertTrue(publish.should_publish(stable, stable, event))
            lookup.assert_called_once_with("v1.1.1")
            lookup.return_value = "a" * 40
            self.assertFalse(publish.should_publish(stable, stable, event))

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)
        self.release = {
            'version': '0.9.0', 'repository': 'example/project', 'node_runtime': 'rust',
            'archives': {target: f'wevia-{target}-{{version}}.zip' for target in publish.TARGETS},
        }
        self.packages = self.folder / self.release['version']
        self.packages.mkdir()
        for target in publish.TARGETS:
            self.package(target)

    def package(self, target, *, native_target=None, metadata=None):
        name = self.release['archives'][target].format(**self.release)
        native_target = native_target or target
        windows = native_target.startswith('windows-')
        suffix = '.exe' if windows else ''
        library = ('workbench_terminal_prototype.dll' if windows else
                   'libworkbench_terminal_prototype.dylib' if native_target.startswith('darwin-') else
                   'libworkbench_terminal_prototype.so')
        with zipfile.ZipFile(self.packages / name, 'w') as archive:
            archive.writestr('app/wevia-release.json', json.dumps(metadata or self.release))
            archive.writestr('Wevia.exe' if windows else 'wevia', b'launcher fixture')
            for executable in ('workbench' + suffix, 'workbench-terminal' + suffix, library):
                archive.writestr(f'app/terminal-bin/{native_target}/{executable}', b'native fixture')
            archive.writestr(f'app/tool-bin/{native_target}/rclone{suffix}', b'rclone fixture')
            archive.writestr(f'app/tool-bin/{native_target}/pigeons-{publish.PIGEONS_REVISION}{suffix}', b'pigeons fixture')
            for name in ('PIGEONS.md', 'PIGEONS-LICENSE-MIT.txt', 'PIGEONS-LICENSE-APACHE.txt'):
                archive.writestr(f'app/tool-bin/{native_target}/{name}', b'upstream license or source fixture')
            archive.writestr('app/build.json', json.dumps({'platform': native_target,
                'version': self.release['version'], 'components': {'pigeons': {'revision': publish.PIGEONS_REVISION}}}))
            archive.writestr(f'app/tool-bin/{native_target}/weviar-pigeons{suffix}', b'network fixture')

    def test_only_stable_version_increases_are_selected(self):
        for before, after, expected in [('0.8.30', '0.9.0', True), ('0.9.9', '0.9.10', True),
                                        ('0.9.0', '0.9.0', False), ('1.0.0', '0.9.0', False)]:
            with self.subTest(before=before, after=after):
                self.assertEqual(publish.release_bumped({'version': before}, {'version': after}), expected)
        for invalid in ('0.9.0-rc.1', '0.09.0', 'v0.9.0', '0.9.0\n', None):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                publish.release_bumped({'version': '0.8.30'}, {'version': invalid})

    def test_complete_set_produces_exact_download_checksums(self):
        self.assertEqual(set(publish.TARGETS), {'linux-x86_64', 'windows-x86_64'})
        # Cross multiple reads and leave a partial last block.
        with zipfile.ZipFile(next(self.packages.iterdir()), 'a') as archive:
            archive.writestr('app/chunks', b'x' * (1024 * 1024 + 1))
        expected = {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in self.packages.iterdir()}
        publish.verify_packages(self.folder, self.release)
        lines = (self.packages / 'SHA256SUMS').read_text(encoding='utf-8').splitlines()
        actual = {line.split('  ')[1]: line.split('  ')[0] for line in lines}
        self.assertEqual(actual, expected)

    def test_signed_android_draft_is_in_the_same_checksum_file(self):
        self.release['android_sha256'] = 'ab' * 32
        for target in publish.TARGETS:
            self.package(target)
        publish.verify_packages(self.folder, self.release)
        lines = (self.packages / 'SHA256SUMS').read_text(encoding='utf-8').splitlines()
        self.assertEqual(len(lines), len(publish.TARGETS) + 1)
        self.assertIn('ab' * 32 + '  weviar-android-0.9.0-arm64-v8a.apk', lines)
        with self.assertRaisesRegex(ValueError, 'Invalid Android'):
            publish.android_package({'android_sha256': 'missing'})

    def test_alpha_increases_can_promote_to_the_same_stable_version(self):
        chain = ['0.9.6', '0.9.7-alpha.2', '0.9.7-alpha.10', '0.9.7']
        for before, after in zip(chain, chain[1:]):
            self.assertTrue(publish.release_bumped({'version': before}, {'version': after}))
        self.assertEqual(publish.alpha_checks({'alpha_checks': ['sftp', 'updates']}), ['sftp', 'updates'])
        for invalid in ([], ['sftp', 'sftp'], ['unknown']):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                publish.alpha_checks({'alpha_checks': invalid})

    def test_missing_or_unexpected_assets_are_rejected(self):
        extra = self.packages / 'wevia-macos-arm64-0.9.0.zip'
        extra.touch()
        with self.assertRaisesRegex(ValueError, 'exactly the accepted'):
            publish.verify_packages(self.folder, self.release)
        extra.unlink()
        next(self.packages.iterdir()).unlink()
        with self.assertRaisesRegex(ValueError, 'exactly the accepted'):
            publish.verify_packages(self.folder, self.release)
        self.assertFalse((self.packages / 'SHA256SUMS').exists())

    def test_artifact_root_must_contain_the_single_accepted_version(self):
        old = self.folder / '0.8.30'
        old.mkdir()
        with self.assertRaisesRegex(ValueError, 'accepted version directory'):
            publish.verify_packages(self.folder, self.release)
        old.rmdir()
        for package in self.packages.iterdir():
            package.rename(self.folder / package.name)
        self.packages.rmdir()
        with self.assertRaisesRegex(ValueError, 'accepted version directory'):
            publish.verify_packages(self.folder, self.release)

    def test_same_filename_cannot_hide_wrong_version_or_platform(self):
        self.package('linux-x86_64', metadata={**self.release, 'version': '0.8.30'})
        with self.assertRaisesRegex(ValueError, 'metadata differs'):
            publish.verify_packages(self.folder, self.release)
        self.package('linux-x86_64', native_target='darwin-arm64')
        with self.assertRaisesRegex(ValueError, 'missing or duplicate|incorrect native platform'):
            publish.verify_packages(self.folder, self.release)
        self.assertFalse((self.packages / 'SHA256SUMS').exists())


if __name__ == '__main__':
    unittest.main()
