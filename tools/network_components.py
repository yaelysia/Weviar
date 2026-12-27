"""Build, test and reuse the two pinned network components of a node package.

They change far less often than the node, yet compiling Iroh dominates a package
build. A finished pair is recorded under the digest of everything that produced
it. The record is written only after the tests pass, so an intact pair with the
same digest has already been tested and can be packaged again.
"""
import hashlib
import json
import os
import platform
import re
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
NETWORK_NATIVE = 'weviar-pigeons'
PIGEONS_TAG = 'v0.2.4'
PIGEONS_COMMIT = '3a3641cf0c7cd9e99ee059988b8435895ff3f883'
PIGEONS_SOURCE = 'https://github.com/n0-computer/pigeons.git'
PIGEONS_REVISION = 'v0.2.4-weviar.1'
PIGEONS_PATCH = 'vendor/pigeons/relay-proxy.patch'
PIGEONS_MANIFESTS = ('Cargo.toml', 'Cargo.lock')
# Already resolved in the pinned lockfile. Naming their types adds no package.
IROH_TYPES = ('iroh-base', 'n0-watcher', 'noq-udp', 'socket2')
# Weviar sources and the place each takes in the pinned upstream package.
INJECTED = {
    'tools/network-pigeons.rs': 'src/bin/weviar-pigeons.rs',
    'tools/network-session.rs': 'src/weviar_session.rs',
    'crates/weviar-core/src/lan_hints.rs': 'src/weviar_lan_hints.rs',
    'crates/weviar-core/src/direct.rs': 'src/weviar_direct.rs',
}
PROFILE = {'CARGO_PROFILE_RELEASE_LTO': 'false', 'CARGO_PROFILE_RELEASE_STRIP': 'symbols',
           'CARGO_PROFILE_RELEASE_PANIC': 'unwind'}


def host():
    return f'{platform.system().lower()}-{platform.machine().lower().replace("amd64", "x86_64")}'


def pigeons_name(arch):
    return f'pigeons-{PIGEONS_REVISION}' + ('.exe' if arch.startswith('windows-') else '')


def component_names(arch):
    return NETWORK_NATIVE + ('.exe' if arch.startswith('windows-') else ''), pigeons_name(arch)


def digest(*parts):
    total = hashlib.sha256()
    for part in parts:
        data = part if isinstance(part, bytes) else str(part).encode('utf-8')
        total.update(len(data).to_bytes(8, 'big') + data)
    return total.hexdigest()


def sha256_file(path):
    with path.open('rb') as stream:
        if hasattr(hashlib, 'file_digest'):
            return hashlib.file_digest(stream, 'sha256').hexdigest()
        digest = hashlib.sha256()
        while block := stream.read(256 * 1024):
            digest.update(block)
        return digest.hexdigest()


def toolchain(arch):
    # A Linux build also inherits the C library of the host that linked it.
    return arch, subprocess.check_output(['rustc', '-vV'], text=True), *platform.libc_ver()


def dependencies(arch):
    """Identify the compiled upstream graph, which outlives edits to our sources."""
    return digest(*toolchain(arch), PIGEONS_COMMIT, *IROH_TYPES, *sorted(PROFILE.items()))


def inputs(arch):
    """Identify a finished pair by its toolchain, sources and this build recipe."""
    files = sorted({*INJECTED, PIGEONS_PATCH, Path(__file__).resolve().relative_to(ROOT).as_posix()})
    return digest(*toolchain(arch), *(part for name in files for part in (name, (ROOT / name).read_bytes())))


def finished(folder, arch, identity):
    try:
        record = json.loads((folder / 'record.json').read_text(encoding='utf-8'))
        actual = {name: sha256_file(folder / name) for name in component_names(arch)}
    except (OSError, ValueError):
        return False
    return record == {'inputs': identity, 'sha256': actual}


def prepare(arch):
    """Return the tested pair for this checkout, compiling it only when needed."""
    folder, identity = ROOT / 'output/network-components' / arch, inputs(arch)
    if finished(folder, arch, identity):
        print(f'Reusing the tested network components {identity[:12]}.', flush=True)
    else:
        shutil.rmtree(folder, ignore_errors=True)
        folder.mkdir(parents=True)
        native_network_build(folder, arch)
        build_pigeons(folder, arch)
        record = {'inputs': identity,
                  'sha256': {name: sha256_file(folder / name) for name in component_names(arch)}}
        (folder / 'record.json').write_text(json.dumps(record, indent=2) + '\n', encoding='utf-8')
    return [folder / name for name in component_names(arch)]


def expose_iroh_transports(source):
    """Enable Iroh's custom transport interface without resolving anything new."""
    manifest, lock = (source / name for name in PIGEONS_MANIFESTS)
    text, locked = manifest.read_text(encoding='utf-8'), lock.read_text(encoding='utf-8')
    versions = {}
    for name in ('iroh', *IROH_TYPES):
        found = re.findall(rf'^name = "{name}"\nversion = "([^"]+)"$', locked, re.M)
        if len(found) != 1:
            raise ValueError(f'The pinned lockfile must contain exactly one {name}.')
        versions[name] = found[0]
    text, count = re.subn(r'^iroh = "[^"]+"$', '\n'.join([
        f'iroh = {{ version = "={versions["iroh"]}", features = ["unstable-custom-transports"] }}',
        *(f'{name} = "={versions[name]}"' for name in IROH_TYPES)]), text, count=1, flags=re.M)
    own = re.search(r'(name = "iroh-pigeons"\nversion = "[^"]+"\ndependencies = \[\n)(.*?)(\])', locked, re.S)
    if count != 1 or not own:
        raise ValueError('The pinned Pigeons manifest has an unexpected layout.')
    names = sorted({*own[2].splitlines(), *(f' "{name}",' for name in IROH_TYPES)})
    manifest.write_text(text, encoding='utf-8', newline='\n')
    lock.write_text(locked[:own.start(2)] + '\n'.join(names) + '\n' + locked[own.end(2):],
                    encoding='utf-8', newline='\n')


def prepare_network_source():
    """Use the exact upstream package and lockfile, not a moving dependency."""
    cache = ROOT / 'output/network-pigeons'
    cache.mkdir(parents=True, exist_ok=True)
    source = cache / PIGEONS_COMMIT
    if not source.exists():
        with tempfile.TemporaryDirectory(prefix='source-', dir=cache) as folder:
            checkout = Path(folder) / 'checkout'
            subprocess.run(['git', 'init', '-q', str(checkout)], check=True)
            subprocess.run(['git', '-C', str(checkout), 'fetch', '--depth=1',
                            PIGEONS_SOURCE, 'refs/tags/' + PIGEONS_TAG], check=True)
            subprocess.run(['git', '-C', str(checkout), 'checkout', '--detach', 'FETCH_HEAD'], check=True)
            actual = subprocess.check_output(['git', '-C', str(checkout), 'rev-parse', 'HEAD'], text=True).strip()
            if actual != PIGEONS_COMMIT:
                raise ValueError('The pinned Pigeons tag does not match its expected commit.')
            checkout.rename(source)
    actual = subprocess.check_output(['git', '-C', str(source), 'rev-parse', 'HEAD'], text=True).strip()
    if actual != PIGEONS_COMMIT:
        raise ValueError('The cached Pigeons checkout does not match the pinned commit.')
    subprocess.run(['git', '-C', str(source), 'checkout', '-q', 'HEAD', '--', *PIGEONS_MANIFESTS], check=True)
    subprocess.run(['git', '-C', str(source), 'diff', '--exit-code', 'HEAD', '--'], check=True)
    expose_iroh_transports(source)
    for name, place in INJECTED.items():
        (source / place).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / name, source / place)
    return source


def native_network_build(binaries, arch):
    source = prepare_network_source()
    target = ROOT / 'output/network-pigeons-target'
    options = ['--release', '--locked', '--manifest-path', str(source / 'Cargo.toml'),
               '--target-dir', str(target), '--bin', NETWORK_NATIVE]
    env = {**os.environ, **PROFILE}
    # These are real loopback QUIC tests; they never use the production roster
    # or public relays. Build and tests share the same locked release dependencies.
    subprocess.run(['cargo', 'test', *options, '--', '--nocapture'], cwd=source, env=env, check=True)
    subprocess.run(['cargo', 'build', *options], cwd=source, env=env, check=True)
    name = component_names(arch)[0]
    shutil.copy2(target / 'release' / name, binaries / name)


def build_pigeons(binaries, arch):
    upstream = prepare_network_source()
    cache = ROOT / 'output/pigeons'
    cache.mkdir(parents=True, exist_ok=True)
    # Reuse the already verified upstream checkout. Apply the CLI-only patch in
    # a disposable local clone without downloading the same revision again.
    with tempfile.TemporaryDirectory(prefix='source-', dir=cache) as folder:
        source = Path(folder)
        subprocess.run(['git', 'clone', '--quiet', '--shared', '--no-checkout',
                        '--', str(upstream), str(source)], check=True)
        def git(*args):
            subprocess.run(['git', '-C', str(source), *args], check=True)
        git('config', 'core.autocrlf', 'false')
        git('-c', 'advice.detachedHead=false', 'checkout', '--quiet', '--detach', PIGEONS_COMMIT)
        git('apply', str(ROOT / PIGEONS_PATCH))
        # Both transports use the same pinned upstream graph. Reuse the
        # resident build's dependency artifacts with the same release profile.
        target = ROOT / 'output/network-pigeons-target'
        subprocess.run(['cargo', 'build', '--release', '--locked', '--bin', 'pigeons',
                        '--manifest-path', str(source / 'Cargo.toml'),
                        '--target-dir', str(target)], env={**os.environ, **PROFILE}, check=True)
        binary = target / 'release' / ('pigeons.exe' if arch.startswith('windows-') else 'pigeons')
        reported = subprocess.check_output([str(binary), 'version'], text=True, timeout=10).strip()
        if reported != f'pigeons {PIGEONS_REVISION}':
            raise ValueError('The built Pigeons component reports an unexpected revision.')
        shutil.copy2(binary, binaries / pigeons_name(arch))


if __name__ == '__main__':
    for component in prepare(host()):
        print(component.relative_to(ROOT))
