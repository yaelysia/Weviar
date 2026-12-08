"""Assemble the native Wevia distribution from already built components."""
import argparse
import ast
from fnmatch import fnmatchcase
import hashlib
import io
import json
import os
import platform
import re
from pathlib import Path
import shutil
import stat
import struct
import sys
import subprocess
from urllib.error import URLError
from urllib.request import Request, urlopen
import zipfile


ROOT = Path(__file__).resolve().parents[1]
RELEASE = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
BINS = ROOT / 'output/terminal'
VERSION = RELEASE['version']
NATIVE = ('wevia', 'workbench', 'workbench-terminal')


def system_library(arch):
    if arch.startswith('windows-'):
        return 'workbench_terminal_prototype.dll'
    if arch.startswith('darwin-'):
        return 'libworkbench_terminal_prototype.dylib'
    return 'libworkbench_terminal_prototype.so'
WEB_TYPES = {'.html', '.css', '.js'}
RCLONE_VERSION = '1.76.0'
RCLONE_ASSETS = {
    'windows-x86_64': ('windows-amd64', '8b4fd2737ade4e70c057ef4a49deb7cffe94b0fb9d7587c189d149823f21a1dc'),
    'windows-arm64': ('windows-arm64', 'c406c8a69a5a408e50624aa990fbb0a6266b3a4e83782a94de3cb96f50f86f10'),
    'linux-x86_64': ('linux-amd64', 'b00f00b3266c3764413afe599d3ec316f6f43b3e0ea8a0bc1d186d2133e46df7'),
    'linux-aarch64': ('linux-arm64', 'ee169016675e23a69d77240565133ff7dbc9b33d16fa8f7053d4af39f1eaeb78'),
    'darwin-x86_64': ('osx-amd64', '4f5835733d52b818340f97b1fc0348a70461534d123363a183ca2b660219595a'),
    'darwin-arm64': ('osx-arm64', 'e72dc90b70f4947a7b72b61bde4a4fbba5777b2874fb448951ffdde67ebd0ab7'),
}
RCLONE_LICENSE = '8cd2e9e750b90a04b7d82dbbca3930c696ae0309d7c10464f90a44f45754cd04'
WINDOWS_COMPAT = r'''param([string]$Action='Start',[string]$StateDirectory,[int]$SshPort,[switch]$Workbench,[string]$Agent)
$ErrorActionPreference='Stop'
if (!$StateDirectory -and $Workbench) { $StateDirectory = Join-Path $PSScriptRoot '.state/pigeons' }
$arguments=@($Action.ToLowerInvariant())
if ($StateDirectory) { $arguments+=@('--state',$StateDirectory) }
if ($Action -eq 'InstallAgent') { $arguments[0]='agent-install'; $arguments+=@('--agent',$Agent) }
if ($SshPort) { $arguments+=@('--ssh-port',$SshPort) }
if ($Workbench) { $arguments+='--workbench' }
if ($Action -eq 'Serve') {
    # The 0.7 updater owns and may terminate this PowerShell PID.
    $app = (Get-Item -LiteralPath (Join-Path $PSScriptRoot 'app')).FullName
    if (!$StateDirectory) {
        $StateDirectory = Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench/pigeons'
    }
    $state = [IO.Path]::GetFullPath($StateDirectory)
    $dll = @(Get-ChildItem -LiteralPath (Join-Path $app 'terminal-bin') -Directory -Filter 'windows-*' |
        ForEach-Object { Get-Item -LiteralPath (Join-Path $_.FullName 'workbench_terminal_prototype.dll') -ErrorAction SilentlyContinue })
    if ($dll.Count -ne 1) { throw 'The update package must contain its Windows node library.' }
    $location = $dll[0].FullName.Replace('"','""')
    Add-Type -Namespace Wevia -Name Compatibility -MemberDefinition @"
[System.Runtime.InteropServices.DllImport(@"$location", CallingConvention=System.Runtime.InteropServices.CallingConvention.Cdecl,
    CharSet=System.Runtime.InteropServices.CharSet.Unicode, ExactSpelling=true)]
public static extern int wevia_node_serve_windows(string app, uint appLength, string state, uint stateLength,
    uint workbench, uint legacy, ushort sshPort);
"@
    $status = [Wevia.Compatibility]::wevia_node_serve_windows($app,$app.Length,$state,$state.Length,[uint32]$Workbench.IsPresent,1,$SshPort)
    exit $status
}
& (Join-Path $PSScriptRoot 'Wevia.exe') @arguments
exit $LASTEXITCODE
'''
POSIX_COMPAT = '''import os
from pathlib import Path
import sys
root = Path(__file__).resolve().parent
entry = root / 'wevia'
args = sys.argv[1:]
if '--workbench' in args and not any(arg == '--state' or arg.startswith('--state=') for arg in args):
    args += ['--state', str(root / '.state/pigeons')]
os.execv(str(entry), [str(entry), *args])
'''


def native_binary_matches(path, arch):
    platform, cpu = arch.split('-', 1)
    intel = cpu == 'x86_64'
    with path.open('rb') as binary:
        header = binary.read(64)
        if len(header) < 64:
            return False
        if platform == 'linux':
            machine = 62 if intel else 183  # ELF EM_X86_64 / EM_AARCH64
            return header.startswith(b'\x7fELF\x02\x01') and struct.unpack_from('<H', header, 18)[0] == machine
        if platform == 'windows':
            if header[:2] != b'MZ':
                return False
            binary.seek(struct.unpack_from('<I', header, 60)[0])
            machine = 0x8664 if intel else 0xAA64
            return binary.read(6) == b'PE\0\0' + struct.pack('<H', machine)
        # Mach-O can be a thin 64-bit executable or a universal binary.
        machine = 0x01000007 if intel else 0x0100000C
        magic = header[:4]
        if magic == bytes.fromhex('cffaedfe'):
            return struct.unpack_from('<I', header, 4)[0] == machine
        fat_formats = {
            bytes.fromhex('cafebabe'): ('>', 20), bytes.fromhex('bebafeca'): ('<', 20),
            bytes.fromhex('cafebabf'): ('>', 32), bytes.fromhex('bfbafeca'): ('<', 32),
        }
        if magic not in fat_formats:
            return False
        endian, entry_size = fat_formats[magic]
        count = struct.unpack_from(endian + 'I', header, 4)[0]
        binary.seek(8)
        for _ in range(count):
            entry = binary.read(entry_size)
            if len(entry) != entry_size:
                return False
            if struct.unpack_from(endian + 'I', entry)[0] == machine:
                return True
        return False


def archive_file(output, source, name, executable=False):
    info = zipfile.ZipInfo.from_file(source, name)
    info.compress_type = zipfile.ZIP_DEFLATED
    if executable:
        info.create_system = 3
        info.external_attr = (stat.S_IFREG | 0o755) << 16
    with source.open('rb') as data, output.open(info, 'w') as target:
        shutil.copyfileobj(data, target)


def runtime(output, binaries):
    interpreter = Path(sys.executable).resolve()
    if os.name != 'nt':
        raise ValueError('Use the existing Windows Python interpreter to build the Windows package.')
    home = interpreter.parent
    if not native_binary_matches(home / 'python.exe', binaries.name):
        raise ValueError('Python runtime and native launcher architectures differ.')
    prefix = 'app/runtime/'
    for item in [home / 'python.exe', home / 'LICENSE.txt', *home.glob('python*.dll'), *home.glob('vcruntime*.dll')]:
        archive_file(output, item, prefix + item.name)
    excluded = {'site-packages', 'test', 'tests', 'idlelib', 'tkinter', 'ensurepip', 'venv', '__pycache__'}
    excluded_dlls = ('tcl*.dll', 'tk*.dll', '_tkinter.pyd', '_test*.pyd',
                     '_ctypes_test*.pyd', 'xxlimited*.pyd', 'xxsubtype*.pyd')
    for item in (home / 'DLLs').iterdir():
        if any(fnmatchcase(item.name.lower(), pattern) for pattern in excluded_dlls):
            continue
        if item.is_file() and item.suffix.lower() in ('.dll', '.pyd'):
            archive_file(output, item, prefix + 'DLLs/' + item.name)
    library = io.BytesIO()
    with zipfile.ZipFile(library, 'w', zipfile.ZIP_DEFLATED) as archive:
        stdlib = home / 'Lib'
        for directory, subdirs, files in os.walk(stdlib):
            subdirs[:] = sorted(item for item in subdirs if item not in excluded)
            for name in sorted(files):
                item = Path(directory) / name
                if item.suffix == '.py':
                    archive_file(archive, item, item.relative_to(stdlib).as_posix())
    tag = f'python{sys.version_info.major}{sys.version_info.minor}'
    output.writestr(f'{prefix}{tag}.zip', library.getvalue())
    output.writestr(f'{prefix}{tag}._pth', f'{tag}.zip\nDLLs\n.\n..\n')


def verified_asset(path, digest, urls):
    if path.is_file():
        cached = path.read_bytes()
        if hashlib.sha256(cached).hexdigest() == digest:
            return cached
    for url in urls:
        try:
            with urlopen(Request(url, headers={'User-Agent': 'curl/8.10.1'}), timeout=35) as response:
                data = response.read(128 * 1024 * 1024 + 1)
        except (URLError, TimeoutError):
            continue
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f'Rclone checksum mismatch for {path.name}.')
        path.write_bytes(data)
        return data
    raise ValueError(f'Could not download the verified Rclone asset {path.name}.')


def bundle_rclone(output, arch):
    platform, digest = RCLONE_ASSETS[arch]
    version = 'v' + RCLONE_VERSION
    asset = f'rclone-{version}-{platform}'
    archive = asset + '.zip'
    cache = ROOT / 'output/rclone'
    folder = cache / arch
    folder.mkdir(parents=True, exist_ok=True)
    package = verified_asset(cache / archive, digest, (
        f'https://downloads.rclone.org/{version}/{archive}',
        f'https://github.com/rclone/rclone/releases/download/{version}/{archive}',
    ))
    license_path = folder / 'COPYING'
    verified_asset(license_path, RCLONE_LICENSE, (f'https://raw.githubusercontent.com/rclone/rclone/{version}/COPYING',))
    name = 'rclone.exe' if arch.startswith('windows-') else 'rclone'
    executable = folder / name
    with zipfile.ZipFile(io.BytesIO(package)) as contents:
        data = contents.read(f'{asset}/{name}')
    if not executable.is_file() or executable.read_bytes() != data:
        executable.write_bytes(data)
    if not arch.startswith('windows-'):
        executable.chmod(executable.stat().st_mode | stat.S_IXUSR)
    archive_file(output, executable, f'app/tool-bin/{arch}/{name}', executable=True)
    archive_file(output, license_path, f'app/tool-bin/{arch}/RCLONE-LICENSE.txt')


def application_files():
    tracked = subprocess.check_output(['git', 'ls-files', '-z'], cwd=ROOT).decode('utf-8').split('\0')
    modules = {name for name in tracked if '/' not in name and name.endswith('.py') and name != 'workbench_node.py'}
    selected = {'wevia-release.json', 'wevia-capabilities.json', 'wevia-mcp-tools.json', 'nodes.html', 'dashboard.html'}
    for page in ('nodes.html', 'dashboard.html'):
        html = (ROOT / page).read_text(encoding='utf-8')
        selected.update(re.findall(r'(?:src|href)="/(?:assets/)?([\w.-]+\.(?:js|css))"', html))
    selected.discard('markdown-it.min.js')  # The dashboard serves this from vendor/.
    # The legacy SSH helper is independently installed by older peers.
    pending = ['wevia_update.py', 'dashboard.py', 'wevia_claude.py', 'remote_session.py', 'wevia_storage_peer.py']
    while pending:
        name = pending.pop()
        if name in selected:
            continue
        selected.add(name)
        references = set()
        for node in ast.walk(ast.parse((ROOT / name).read_text(encoding='utf-8-sig'))):
            if isinstance(node, ast.Import):
                references.update(item.name.split('.')[0] + '.py' for item in node.names)
            elif isinstance(node, ast.ImportFrom) and node.module:
                references.add(node.module.split('.')[0] + '.py')
            elif isinstance(node, ast.Constant) and isinstance(node.value, str) and node.value in modules:
                # Some RPC workers are passed to another process by filename.
                references.add(node.value)
        pending.extend((references & modules) - selected)
    return {**{name: ROOT / name for name in selected}, 'workbench_node.py': ROOT / 'tools/node-compat.py'}


def native_manifest(binaries, arch, revision):
    suffix = '.exe' if arch.startswith('windows-') else ''
    hashes = {}
    for name in [*(name + suffix for name in NATIVE), system_library(arch)]:
        path = binaries / name
        hashes[path.name] = hashlib.sha256(path.read_bytes()).hexdigest()
    return {'commit': revision, 'version': VERSION, 'platform': arch, 'sha256': hashes}


def native_build(binaries, arch, revision):
    suffix = '.exe' if arch.startswith('windows-') else ''
    manifest = ROOT / 'terminal-prototype/Cargo.toml'
    target = ROOT / 'terminal-prototype/target'
    subprocess.run(['cargo', 'build', '--bins', '--lib', '--release', '--locked', '--manifest-path', str(manifest),
                    '--target-dir', str(target)], check=True)
    binaries.mkdir(parents=True, exist_ok=True)
    for name in [*(name + suffix for name in NATIVE), system_library(arch)]:
        shutil.copy2(target / 'release' / name, binaries / name)
    record = native_manifest(binaries, arch, revision)
    (binaries / 'build.json').write_text(json.dumps(record, indent=2) + '\n', encoding='utf-8')


def verify_native_build(binaries, arch, revision):
    try:
        recorded = json.loads((binaries / 'build.json').read_text(encoding='utf-8'))
        actual = native_manifest(binaries, arch, revision)
    except (OSError, ValueError):
        recorded = actual = None
    if recorded is None or recorded != actual:
        raise ValueError(f'{arch}: native binaries do not match this commit and version. '
                         'Build them on the target host using --build-native.')


def build(path, arch, binaries, with_rclone=False):
    windows = arch.startswith('windows-')
    extension = '.exe' if windows else ''
    for name in [*(name + extension for name in NATIVE), system_library(arch)]:
        native = binaries / name
        if not native_binary_matches(native, arch):
            raise ValueError(f'{native} does not match the release target {arch}.')
    files = application_files()
    stage = path.with_suffix('.tmp')
    try:
        with zipfile.ZipFile(stage, 'w', zipfile.ZIP_DEFLATED) as output:
            archive_file(output, binaries / ('wevia' + extension), 'Wevia.exe' if windows else 'wevia', executable=True)
            archive_file(output, ROOT / 'NODE-README.md', 'README.md')
            for name, source in sorted(files.items()):
                prefix = 'app/web/' if source.suffix in WEB_TYPES else 'app/'
                archive_file(output, source, prefix + name)
            for name in ('workbench', 'workbench-terminal'):
                artifact = name + extension
                archive_file(output, binaries / artifact, f'app/terminal-bin/{arch}/{artifact}', executable=True)
            library = system_library(arch)
            archive_file(output, binaries / library, f'app/terminal-bin/{arch}/{library}', executable=True)
            for name in ('markdown-it.min.js', 'markdown-it.LICENSE', 'markdown-it.json'):
                archive_file(output, ROOT / 'vendor' / name, 'app/web/vendor/' + name)
            skill = 'skills/workbench-remote/SKILL.md'
            archive_file(output, ROOT / skill, 'app/' + skill)
            if with_rclone:
                bundle_rclone(output, arch)
            if windows:
                runtime(output, binaries)
        stage.replace(path)
    finally:
        stage.unlink(missing_ok=True)


def legacy_bridge(package, destination, arch, binaries):
    """Keep the 0.7 updater able to start the new app and verify its PID."""
    old_name = package.name.replace('wevia-', 'wevia-node-', 1)
    target = destination / old_name
    stage = target.with_suffix('.tmp')
    windows = arch.startswith('windows-')
    suffix = '.exe' if windows else ''
    try:
        shutil.copyfile(package, stage)
        with zipfile.ZipFile(stage, 'a', zipfile.ZIP_DEFLATED) as output:
            for name in ('nodes.html', 'wevia-release.json'):
                archive_file(output, ROOT / name, name)
            if windows:
                output.writestr('workbench-node.ps1', WINDOWS_COMPAT)
                archive_file(output, ROOT / 'wevia-update.ps1', 'wevia-update.ps1')
            else:
                output.writestr('workbench_node.py', POSIX_COMPAT)
                output.writestr('wevia_update.py', '# Compatibility marker for the 0.7 installer.\n')
            for name in ('workbench', 'workbench-terminal'):
                file = name + suffix
                archive_file(output, binaries / file, f'terminal-bin/{arch}/{file}', executable=True)
        stage.replace(target)
    finally:
        stage.unlink(missing_ok=True)


def release_revision():
    if subprocess.run(['git', 'diff', '--quiet', 'HEAD', '--', '.'], cwd=ROOT).returncode:
        raise ValueError('Commit tracked release changes before building a versioned distribution.')
    return subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--destination', type=Path, default=ROOT / 'output/distribution' / VERSION)
    parser.add_argument('--platform', action='append', choices=RELEASE['archives'], help='Default: this host.')
    parser.add_argument('--build-native', action='store_true', help='Build and record native binaries on this host.')
    parser.add_argument('--with-rclone', action='store_true', help='Bundle the verified Rclone binary for each target.')
    args = parser.parse_args()
    args.destination.mkdir(exist_ok=True, parents=True)
    host = f'{platform.system().lower()}-{platform.machine().lower().replace("amd64", "x86_64")}'
    targets = list(dict.fromkeys(args.platform or [host]))
    if args.build_native and targets != [host]:
        parser.error('--build-native builds for this host. Build other platforms on their own hosts.')
    revision = release_revision()
    for arch in targets:
        if arch not in RELEASE['archives']:
            parser.error(f'No archive is configured for {arch}.')
        binaries = BINS / arch
        if args.build_native:
            native_build(binaries, arch, revision)
        verify_native_build(binaries, arch, revision)
    if release_revision() != revision:
        parser.error('The release checkout changed during the native build. Rebuild from the intended commit.')
    for arch in targets:
        name = RELEASE['archives'][arch]
        binaries = BINS / arch
        package = args.destination / name.format(version=VERSION)
        build(package, arch, binaries, with_rclone=args.with_rclone)
        legacy_bridge(package, args.destination, arch, binaries)
        print(package)


if __name__ == '__main__':
    main()
