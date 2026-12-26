"""Plan a node release, validate its packages, or check its public status."""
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
from xml.etree import ElementTree


ROOT = Path(__file__).resolve().parents[1]
REPOSITORY = 'yaelysia/Weviar'
TARGETS = ('linux-x86_64', 'windows-x86_64')
PIGEONS_REVISION = 'v0.2.4-weviar.1'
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


def git_output(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, encoding='utf-8').strip()


def remote_tag(tag):
    ref = git_output('ls-remote', '--refs', f'https://github.com/{REPOSITORY}.git', f'refs/tags/{tag}')
    return ref.partition('\t')[0] or None


def should_publish(previous, current, event):
    if release_bumped(previous, current):
        return True
    if previous["version"] != current["version"]:
        return False
    tag = "v" + current["version"]
    message = (event.get("head_commit") or {}).get("message", "")
    # Keep normal stable pushes validation-only. A failed, untagged candidate
    # can run the same full release gate again on an explicit retry commit.
    if "-alpha." not in tag and f"Release-Retry: {tag}" not in message.splitlines():
        return False
    return remote_tag(tag) is None


def plan():
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text(encoding='utf-8'))
    before = event['before']
    if not re.fullmatch('[0-9a-f]{40}', before) or before == '0' * 40:
        raise ValueError('A release requires an existing master commit to compare.')
    previous = json.loads(git_output('show', f'{before}:wevia-release.json'))
    current = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
    current_version = current['version']
    if version(current_version) < version(previous['version']):
        raise ValueError('A release version cannot go backwards.')
    channel = 'alpha' if '-alpha.' in current_version else 'stable'
    publish = should_publish(previous, current, event)
    if publish and not (ROOT / 'docs/releases' / f'{current_version}.md').is_file():
        raise ValueError('The candidate is missing its docs/releases/<version>.md release notes.')
    if publish and channel == 'alpha':
        alpha_checks(current)
    with Path(os.environ['GITHUB_OUTPUT']).open('a', encoding='utf-8') as output:
        output.write(f'publish={str(publish).lower()}\nchannel={channel if publish else "none"}\n')
    print(f"Release version: {previous['version']} -> {current_version}; publish={publish}")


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
    if 'ui' in release.get('alpha_checks', ()):
        subprocess.run([sys.executable, '-B', '-m', 'unittest', 'tests.test_ai_runtime'], check=True)


def verify(release, target):
    command = [sys.executable, '-B', 'tools/test-node-package.py', str(package_path(release, target)), '--require-rclone']
    if target.startswith('linux-'):
        command.append('--browser')
    subprocess.run(command, check=True)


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


def ui_regression(path, pattern):
    # With no match Node can report a successful testcase for the file itself.
    # Require a real, matching, non-skipped test instead of the aggregate count.
    command = ['node', '--test', '--test-reporter=junit', '--test-name-pattern', pattern, str(path)]
    result = subprocess.run(command, stdout=subprocess.PIPE)
    if result.returncode:
        print(result.stdout.decode('utf-8', errors='replace'), file=sys.stderr)
        result.check_returncode()
    cases = ElementTree.fromstring(result.stdout).iter('testcase')
    passed = [case.get('name', '') for case in cases
              if case.get('name') not in (str(path), case.get('file'))
              and re.search(pattern, case.get('name', ''))
              and not any(case.find(tag) is not None for tag in ('skipped', 'failure', 'error'))]
    if not passed:
        raise RuntimeError(f'No matching UI regression passed in {path} for {pattern!r}.')
    print(f'{path}: {len(passed)} UI regression(s) passed.')


def regress(release):
    if '-alpha.' not in release['version']:
        return  # A stable release waits for the complete regression instead.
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
        ui_regression('tests/test_console_ui.cjs', '^中控')
        ui_regression('tests/test_storage_ui.cjs', 'storage explorer uses')


def archive_targets(release, targets=TARGETS):
    expected = {release['archives'][target].format(**release): target for target in targets}
    if len(expected) != len(targets) or any(Path(name).name != name for name in expected):
        raise ValueError('Release package names must be distinct filenames.')
    return expected


def android_package(release):
    if 'android_sha256' not in release:
        return None
    digest = release['android_sha256']
    if not isinstance(digest, str) or not re.fullmatch(r'[a-f0-9]{64}', digest):
        raise ValueError('Invalid Android APK SHA-256.')
    return f"weviar-android-{release['version']}-arm64-v8a.apk"


def verify_packages(folder, release):
    version(release['version'])
    if {path.name for path in folder.iterdir()} != {release['version']} or not (folder / release['version']).is_dir():
        raise ValueError('The artifacts must contain only the accepted version directory.')
    folder = folder / release['version']
    expected = archive_targets(release)
    actual = {path.name for path in folder.iterdir()}
    if actual != set(expected):
        raise ValueError(f'Expected exactly the accepted packages: {sorted(expected)}; got {sorted(actual)}')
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
                    prefix + library, f'app/tool-bin/{target}/weviar-pigeons{suffix}', f'app/tool-bin/{target}/rclone{suffix}', 'app/build.json',
                    f'app/tool-bin/{target}/pigeons-{PIGEONS_REVISION}{suffix}',
                    f'app/tool-bin/{target}/PIGEONS.md', f'app/tool-bin/{target}/PIGEONS-LICENSE-MIT.txt',
                    f'app/tool-bin/{target}/PIGEONS-LICENSE-APACHE.txt'}
        with zipfile.ZipFile(path) as archive:
            names = archive.namelist()
            if len(names) != len(set(names)) or not required.issubset(names):
                raise ValueError(f'{name}: missing or duplicate package components.')
            platforms = {item.split('/')[2] for item in names if item.startswith('app/terminal-bin/')}
            if platforms != {target}:
                raise ValueError(f'{name}: incorrect native platform {sorted(platforms)}.')
            if json.loads(archive.read('app/wevia-release.json')) != release:
                raise ValueError(f'{name}: packaged release metadata differs from the accepted commit.')
            build = json.loads(archive.read('app/build.json'))
            if (build.get('platform') != target or build.get('version') != release['version'] or
                    build.get('components', {}).get('pigeons', {}).get('revision') != PIGEONS_REVISION):
                raise ValueError(f'{name}: packaged Pigeons build record differs from the accepted component.')
            if any(archive.getinfo(item).file_size == 0 for item in required):
                raise ValueError(f'{name}: an empty required component was found.')
        with path.open('rb') as package:
            digest = hashlib.file_digest(package, 'sha256').hexdigest()
        checksums.append(f'{digest}  {name}\n')
    apk = android_package(release)
    if apk:
        checksums.append(f"{release['android_sha256']}  {apk}\n")
    (folder / 'SHA256SUMS').write_text(''.join(checksums), encoding='utf-8')


def github(*args, optional=False):
    result = subprocess.run(['gh', *args], cwd=ROOT, capture_output=True, encoding='utf-8')
    if result.returncode == 0:
        return result.stdout
    if optional and '(HTTP 404)' in result.stderr:
        return None
    raise RuntimeError(result.stderr.strip() or f'GitHub CLI exited with code {result.returncode}.')


def status(revision):
    sha = git_output('rev-parse', '--verify', '--end-of-options', f'{revision}^{{commit}}')
    manifest = json.loads(git_output('show', f'{sha}:wevia-release.json'))
    version(manifest['version'])
    if manifest['repository'] != REPOSITORY:
        raise ValueError('The release configuration does not belong to Weviar.')
    tag = f"v{manifest['version']}"
    print(f'{tag}  {sha}')
    runs = json.loads(github('run', 'list', '--repo', REPOSITORY, '--workflow', 'node.yml',
                             '--commit', sha, '--branch', 'master', '--event', 'push',
                             '--limit', '1', '--json', 'databaseId,status,conclusion,url'))
    if runs:
        run = runs[0]
        print(f"Actions {run['conclusion'] or run['status']}  {run['url']}")
        if run['conclusion'] == 'failure':
            jobs = json.loads(github('run', 'view', str(run['databaseId']), '--repo', REPOSITORY, '--json', 'jobs'))['jobs']
            for job in jobs:
                if job['conclusion'] == 'failure':
                    failures = [step['name'] for step in job['steps'] if step['conclusion'] == 'failure']
                    print('失败作业  ' + ' · '.join([job['name'], *failures]))
    else:
        print('该提交没有对应的主线推送工作流。')
    tag_sha = remote_tag(tag)
    if tag_sha is None:
        print('标签尚未创建。')
        return
    if tag_sha != sha:
        raise ValueError(f'{tag} 指向 {tag_sha}。请用该提交核对发行。')
    data = github('api', f'repos/{REPOSITORY}/releases/tags/{tag}', optional=True)
    release = json.loads(data) if data else None
    if release is None or release['draft']:
        print('标签已创建，Release 尚未公开。')
        return
    if release['tag_name'] != tag or release['prerelease'] != ('-alpha.' in tag):
        raise ValueError(f'{tag} 的发行类型或标签不符。')

    # Status can also inspect past releases that shipped a macOS package.
    targets = TARGETS + (('darwin-arm64',) if 'darwin-arm64' in manifest['archives'] else ())
    packages = set(archive_targets(manifest, targets))
    apk = android_package(manifest)
    if apk:
        packages.add(apk)
    assets = {asset['name']: asset for asset in release['assets']}
    if set(assets) != {*packages, 'SHA256SUMS'}:
        raise ValueError(f'{tag} 的发行资产不完整。')
    checksums = []
    for name in packages:
        asset = assets[name]
        digest = asset.get('digest') or ''
        if not re.fullmatch(r'sha256:[0-9a-f]{64}', digest) or asset['state'] != 'uploaded' or asset['size'] <= 0:
            raise ValueError(f'{name} 的 GitHub 资产信息无效。')
        if name == apk and digest[7:] != manifest['android_sha256']:
            raise ValueError(f'{name} 与发行提交记录的 APK 摘要不一致。')
        checksums.append(f'{digest[7:]}  {name}')
    published = github('release', 'download', tag, '--repo', REPOSITORY,
                       '--pattern', 'SHA256SUMS', '--output', '-')
    if sorted(published.splitlines()) != sorted(checksums):
        raise ValueError('SHA256SUMS 与 GitHub 记录的安装包摘要不一致。')
    print(f"{len(packages)} 个安装包的 SHA-256 已核对  {release['html_url']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'assets', 'smoke', 'restore', 'verify', 'regress', 'status'))
    parser.add_argument('--directory', type=Path, default=ROOT / 'output/publish')
    parser.add_argument('--target', choices=TARGETS)
    parser.add_argument('--revision', default='HEAD', help='Git revision to check with status (default: HEAD).')
    args = parser.parse_args()
    if args.action == 'plan':
        plan()
        return
    if args.action == 'status':
        status(args.revision)
        return
    release = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
    if args.action == 'assets':
        verify_packages(args.directory, release)
    elif args.action == 'regress':
        regress(release)
    else:
        if not args.target:
            parser.error(f'{args.action} requires --target.')
        {'smoke': smoke, 'restore': restore, 'verify': verify}[args.action](release, args.target)


if __name__ == '__main__':
    main()
