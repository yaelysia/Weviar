"""Select a version bump and verify the current CI run's accepted release packages."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import zipfile


ROOT = Path(__file__).resolve().parents[1]
TARGETS = ('linux-x86_64', 'windows-x86_64', 'darwin-arm64')
PIGEONS_REVISION = 'v0.2.4-weviar.1'


def version(value):
    if not isinstance(value, str) or not re.fullmatch(r'(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)', value):
        raise ValueError(f'Expected a stable major.minor.patch release version, got {value!r}.')
    return tuple(map(int, value.split('.')))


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
    if bumped and not (ROOT / 'docs/releases' / f"{current['version']}.md").is_file():
        raise ValueError('The version bump is missing its docs/releases/<version>.md release notes.')
    with Path(os.environ['GITHUB_OUTPUT']).open('a', encoding='utf-8') as output:
        output.write(f'publish={str(bumped).lower()}\n')
    print(f"Release version: {previous['version']} -> {current['version']}; publish={bumped}")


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
                    prefix + library, f'app/tool-bin/{target}/rclone{suffix}', 'app/build.json',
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
    (folder / 'SHA256SUMS').write_text(''.join(checksums), encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('plan', 'assets'))
    parser.add_argument('--directory', type=Path, default=ROOT / 'output/publish')
    args = parser.parse_args()
    if args.action == 'plan':
        plan()
    else:
        release = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
        verify_packages(args.directory, release)


if __name__ == '__main__':
    main()
