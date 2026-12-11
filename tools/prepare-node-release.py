"""Select a version bump and verify the current CI run's accepted release packages."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
TARGETS = ('linux-x86_64', 'windows-x86_64', 'darwin-arm64')
ALPHA_CHECKS = ('updates', 'sftp', 'ui')


def version(value):
    number = r'(0|[1-9][0-9]{0,5})'
    match = isinstance(value, str) and re.fullmatch(rf'{number}\.{number}\.{number}(?:-alpha\.([1-9][0-9]{{0,5}}))?', value)
    if not match:
        raise ValueError(f'Expected major.minor.patch or major.minor.patch-alpha.N, got {value!r}.')
    major, minor, patch, alpha = match.groups()
    return int(major), int(minor), int(patch), int(alpha) if alpha else 1_000_000


def release_bumped(before, current):
    return version(current['version']) > version(before['version'])


def plan():
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text(encoding='utf-8'))
    before = event['before']
    if not re.fullmatch('[0-9a-f]{40}', before) or before == '0' * 40:
        raise ValueError('A release requires an existing master commit to compare.')
    previous = json.loads(subprocess.check_output(
        ['git', 'show', f'{before}:wevia-release.json'], cwd=ROOT, text=True))
    current = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
    bumped = release_bumped(previous, current)
    if version(current['version']) < version(previous['version']):
        raise ValueError('A release version cannot go backwards.')
    if bumped and not (ROOT / 'docs/releases' / f"{current['version']}.md").is_file():
        raise ValueError('The version bump is missing its docs/releases/<version>.md release notes.')
    channel = 'alpha' if '-alpha.' in current['version'] else 'stable'
    if bumped and channel == 'alpha':
        alpha_checks(current)
    with Path(os.environ['GITHUB_OUTPUT']).open('a', encoding='utf-8') as output:
        output.write(f'publish={str(bumped).lower()}\nchannel={channel if bumped else "none"}\n')
    print(f"Release version: {previous['version']} -> {current['version']}; publish={bumped}")


def alpha_checks(release):
    checks = release.get('alpha_checks')
    if not isinstance(checks, list) or not checks or any(check not in ALPHA_CHECKS for check in checks) or len(set(checks)) != len(checks):
        raise ValueError(f'Choose distinct alpha_checks from {ALPHA_CHECKS}.')
    return checks


def package_path(release, target):
    return Path('output/distribution') / release['version'] / release['archives'][target].format(**release)


def smoke(release, target):
    subprocess.run([sys.executable, '-B', 'tools/build-node-release.py', '--build-native', '--platform', target, '--with-rclone'], check=True)
    subprocess.run([sys.executable, '-B', 'tools/test-node-package.py', str(package_path(release, target)),
                    '--smoke', '--require-rclone'], check=True)


def restore(release, target):
    package = package_path(release, target)
    windows = target.startswith('windows-')
    suffix = '.exe' if windows else ''
    library = ('workbench_terminal_prototype.dll' if windows else
               'libworkbench_terminal_prototype.dylib' if target.startswith('darwin-') else
               'libworkbench_terminal_prototype.so')
    prefix = f'app/terminal-bin/{target}/'
    native = Path('terminal-prototype/target/release')
    rclone = f'rclone{suffix}'
    files = {'Wevia.exe' if windows else 'wevia': native / f'wevia{suffix}',
             **{prefix + name: native / name for name in (f'workbench{suffix}', f'workbench-terminal{suffix}', library)},
             f'app/tool-bin/{target}/{rclone}': Path('output/rclone') / target / rclone}
    with zipfile.ZipFile(package) as archive:
        if json.loads(archive.read('app/wevia-release.json')) != release:
            raise ValueError(f'{package}: unexpected build metadata.')
        for entry, path in files.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(entry) as source, path.open('wb') as destination:
                shutil.copyfileobj(source, destination)
            path.chmod(0o755)


def regress(release):
    checks = alpha_checks(release)
    subprocess.run([sys.executable, '-B', '-m', 'unittest', 'tests.test_node_publish'], check=True)
    if 'updates' in checks or 'sftp' in checks:
        sys.path.insert(0, str(ROOT))
        if 'sftp' in checks:
            os.environ['WEVIA_TEST_PAIRED_RCLONE'] = str((ROOT / 'output/rclone/linux-x86_64/rclone').resolve(strict=True))
            if not Path('/usr/sbin/sshd').is_file():
                raise RuntimeError('The SFTP regression requires OpenSSH Server.')
        tests = []
        if 'updates' in checks:
            tests.append('tests.test_wevia_update.NativeSlotTest.test_alpha_requires_opt_in_and_can_promote_to_its_stable_version')
        if 'sftp' in checks:
            tests.extend((
                'tests.test_native_mesh.MeshTransportTest.test_member_update_uses_one_download_and_offline_install_with_rollback',
                'tests.test_native_mesh.MeshTransportTest.test_member_storage_pool_copy_and_retirement',
            ))
        suite = unittest.defaultTestLoader.loadTestsFromNames(tests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        if not result.wasSuccessful() or result.skipped:
            raise RuntimeError('Every selected alpha regression must run and pass.')
    if 'ui' in checks:
        subprocess.run(['node', '--test', '--test-name-pattern', 'storage explorer uses', 'tests/test_storage_ui.cjs'], check=True)


def verify_packages(folder, release):
    version(release['version'])
    if {path.name for path in folder.iterdir()} != {release['version']} or not (folder / release['version']).is_dir():
        raise ValueError('The artifacts must contain only the accepted version directory.')
    folder = folder / release['version']
    expected = {release['archives'][target].format(**release): target for target in TARGETS}
    if len(expected) != len(TARGETS) or any(Path(name).name != name for name in expected):
        raise ValueError('Release package names must be distinct filenames.')
    actual = {path.name for path in folder.iterdir()}
    if actual != set(expected):
        raise ValueError(f'Expected exactly the three accepted packages: {sorted(expected)}; got {sorted(actual)}')
    checksums = []
    for name, target in sorted(expected.items()):
        path = folder / name
        windows = target.startswith('windows-')
        suffix = '.exe' if windows else ''
        library = ('workbench_terminal_prototype.dll' if windows else
                   'libworkbench_terminal_prototype.dylib' if target.startswith('darwin-') else
                   'libworkbench_terminal_prototype.so')
        prefix = f'app/terminal-bin/{target}/'
        required = {'Wevia.exe' if windows else 'wevia', 'app/wevia-release.json',
                    prefix + 'workbench' + suffix, prefix + 'workbench-terminal' + suffix,
                    prefix + library, f'app/tool-bin/{target}/rclone{suffix}', f'app/tool-bin/{target}/weviar-pigeons{suffix}'}
        with zipfile.ZipFile(path) as archive:
            names = archive.namelist()
            if len(names) != len(set(names)) or not required.issubset(names):
                raise ValueError(f'{name}: missing or duplicate package components.')
            platforms = {item.split('/')[2] for item in names if item.startswith('app/terminal-bin/')}
            if platforms != {target}:
                raise ValueError(f'{name}: incorrect native platform {sorted(platforms)}.')
            if json.loads(archive.read('app/wevia-release.json')) != release:
                raise ValueError(f'{name}: packaged release metadata differs from the accepted commit.')
            if any(archive.getinfo(item).file_size == 0 for item in required):
                raise ValueError(f'{name}: an empty required component was found.')
        with path.open('rb') as package:
            digest = hashlib.file_digest(package, 'sha256').hexdigest()
        checksums.append(f'{digest}  {name}\n')
    (folder / 'SHA256SUMS').write_text(''.join(checksums), encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'assets', 'smoke', 'restore', 'regress'))
    parser.add_argument('--directory', type=Path, default=ROOT / 'output/publish')
    parser.add_argument('--target', choices=TARGETS)
    args = parser.parse_args()
    if args.action == 'plan':
        plan()
        return
    release = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
    if args.action == 'assets':
        verify_packages(args.directory, release)
    elif args.action == 'regress':
        regress(release)
    else:
        if not args.target:
            parser.error(f'{args.action} requires --target.')
        {'smoke': smoke, 'restore': restore}[args.action](release, args.target)


if __name__ == '__main__':
    main()
