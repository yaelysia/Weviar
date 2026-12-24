"""Check the release builder uses native binaries matching the asset platform."""
import importlib.util
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from unittest.mock import patch

from wevia_platform import ARCH


script = Path(__file__).resolve().parents[1] / 'tools/build-node-release.py'
spec = importlib.util.spec_from_file_location('build_node_release', script)
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
network = release.network_components


class NativePackageTest(unittest.TestCase):
    def test_pigeons_cli_reuses_pinned_local_source_without_changing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            upstream = root / 'cached-upstream'
            upstream.mkdir()
            subprocess.run(['git', 'init', '--quiet', str(upstream)], check=True)
            # Match the LF upstream checkout and vendor/pigeons/*.patch on Windows too.
            (upstream / 'version.txt').write_bytes(b'original\n')
            subprocess.run(['git', '-C', str(upstream), 'add', '.'], check=True)
            subprocess.run(['git', '-C', str(upstream), '-c', 'user.name=Fixture',
                            '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'fixture'], check=True)
            revision = subprocess.check_output(['git', '-C', str(upstream), 'rev-parse', 'HEAD'], text=True).strip()
            patch_dir = root / 'vendor/pigeons'
            patch_dir.mkdir(parents=True)
            (patch_dir / 'relay-proxy.patch').write_bytes(
                b'--- a/version.txt\n+++ b/version.txt\n@@ -1 +1 @@\n-original\n+patched\n')
            binaries = root / 'binaries'
            binaries.mkdir()
            binary = root / 'output/network-pigeons-target/release/pigeons'
            real_run, real_output = subprocess.run, subprocess.check_output
            commands = []

            def run(command, **kwargs):
                commands.append(command)
                if command[0] == 'cargo':
                    source = Path(command[command.index('--manifest-path') + 1]).parent
                    self.assertEqual((source / 'version.txt').read_text(), 'patched\n')
                    binary.parent.mkdir(parents=True)
                    binary.write_bytes(b'synthetic CLI')
                    return subprocess.CompletedProcess(command, 0)
                return real_run(command, **kwargs)

            def output(command, **kwargs):
                if command == [str(binary), 'version']:
                    return f'pigeons {network.PIGEONS_REVISION}\n'
                return real_output(command, **kwargs)

            with patch.object(network, 'ROOT', root), patch.object(network, 'PIGEONS_COMMIT', revision), \
                    patch.object(network, 'prepare_network_source', return_value=upstream), \
                    patch.object(subprocess, 'run', side_effect=run), \
                    patch.object(subprocess, 'check_output', side_effect=output):
                network.build_pigeons(binaries, 'linux-x86_64')
            self.assertFalse(any('fetch' in command for command in commands))
            self.assertEqual((upstream / 'version.txt').read_text(), 'original\n')
            self.assertEqual((binaries / release.pigeons_name('linux-x86_64')).read_bytes(), b'synthetic CLI')
            self.assertEqual(list((root / 'output/pigeons').iterdir()), [])

    def test_network_components_are_reused_only_intact_and_for_the_same_inputs(self):
        with tempfile.TemporaryDirectory() as directory:
            root, arch = Path(directory).resolve(), 'linux-x86_64'
            tool = root / 'tools/network_components.py'
            inputs = (*network.INJECTED, network.PIGEONS_PATCH, 'tools/network_components.py')
            for name in inputs:
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(name, encoding='utf-8')
            builds, passing = [], True

            def compile_and_test(binaries, arch):
                builds.append(arch)
                (binaries / network.component_names(arch)[0]).write_bytes(b'resident transport')
                if not passing:
                    raise subprocess.CalledProcessError(101, 'cargo test')

            def compile_cli(binaries, arch):
                (binaries / network.pigeons_name(arch)).write_bytes(b'CLI')

            with patch.object(network, 'ROOT', root), patch.object(network, '__file__', str(tool)), \
                    patch.object(network, 'toolchain', return_value=('fixture',)), \
                    patch.object(network, 'native_network_build', side_effect=compile_and_test), \
                    patch.object(network, 'build_pigeons', side_effect=compile_cli):
                resident, cli = network.prepare(arch)
                self.assertEqual((resident.read_bytes(), cli.read_bytes()), (b'resident transport', b'CLI'))
                network.prepare(arch)
                self.assertEqual(len(builds), 1)
                resident.write_bytes(b'damaged')
                network.prepare(arch)
                self.assertEqual(len(builds), 2)
                self.assertEqual(resident.read_bytes(), b'resident transport')
                for expected, name in enumerate(inputs, start=3):
                    (root / name).write_text('edited', encoding='utf-8')
                    network.prepare(arch)
                    self.assertEqual(len(builds), expected, name)
                # A pair whose tests failed must never be packaged by a retry.
                (root / 'tools/network-session.rs').write_text('broken', encoding='utf-8')
                passing = False
                for _ in range(2):
                    with self.assertRaises(subprocess.CalledProcessError):
                        network.prepare(arch)
                self.assertEqual(len(builds), 2 + len(inputs) + 2)

    @unittest.skipUnless(ARCH.startswith(('linux-', 'darwin-')), 'POSIX 构建主机')
    def test_native_package_then_wrong_architecture(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in release.NATIVE:
                shutil.copyfile(sys.executable, folder / name)
            shutil.copyfile(sys.executable, folder / release.system_library(ARCH))
            shutil.copyfile(sys.executable, folder / release.pigeons_name(ARCH))
            (folder / 'build.json').write_text(json.dumps(release.native_manifest(folder, ARCH, 'fixture')), encoding='utf-8')
            archive = folder / 'node.zip'
            release.build(archive, ARCH, folder)
            with zipfile.ZipFile(archive) as output:
                self.assertIn('wevia', output.namelist())
                self.assertIn(f'app/terminal-bin/{ARCH}/workbench', output.namelist())
                self.assertIn(f'app/tool-bin/{ARCH}/{release.pigeons_name(ARCH)}', output.namelist())
                self.assertEqual(json.loads(output.read('app/build.json'))['components']['pigeons']['revision'],
                                 release.PIGEONS_REVISION)
                for name in release.PIGEONS_FILES:
                    self.assertEqual(output.read(f'app/tool-bin/{ARCH}/{name}'),
                                     (release.ROOT / 'vendor/pigeons' / name).read_bytes())
                self.assertIn(f'app/tool-bin/{ARCH}/{release.NETWORK_NATIVE}', output.namelist())
                for name in release.NETWORK_LICENSES:
                    self.assertEqual(output.read('app/licenses/pigeons/' + name),
                                     (release.ROOT / 'vendor/pigeons' / name).read_bytes())
                self.assertIn('app/wevia_console.py', output.namelist())
                for retired in ('codex_app_server', 'workbench_node', 'wevia_manage', 'wevia_storage', 'wevia_panel_events'):
                    self.assertNotIn(f'app/{retired}.py', output.namelist())
                self.assertNotIn('app/project_sync.py',output.namelist())
                self.assertNotIn('app/sync_merge.py',output.namelist())
                self.assertNotIn('app/web/sync-editor.js',output.namelist())
                self.assertNotIn(b'id="sync-dialog"',output.read('app/web/dashboard.html'))
                self.assertIn(b'id="terminal-pane"',output.read('app/web/dashboard.html'))
                self.assertIn(b'id="message-input"',output.read('app/web/dashboard.html'))
                for name in ('app/wevia_sdk.py','app/agent_panel.py','app/web/agents.js','app/web/agent-tools.js',
                             'app/web/agents.css','app/web/vendor/markdown-it.min.js',
                             'app/cc_terminal.py','app/cc_hook.py','app/cc_history_migration.py','app/web/cc.js','app/web/cc-chat.js','app/web/reset-cards.js',
                             'app/web/vendor/xterm.js','app/web/vendor/xterm.css','app/web/vendor/xterm.LICENSE'):
                    self.assertIn(name,output.namelist())
                output.extractall(folder/'unpacked')
                subprocess.run([sys.executable,'-I','-B','-c',
                    "import sys;sys.path.insert(0,sys.argv[1]);import dashboard,workbench as w;"
                    "p=w.register(sys.argv[2])['id'];w.prepare(p);assert 'automatic_sync' not in w.config(p);"
                    "route=w.sessions.create(p);sid=w.state(route)['session_id'];"
                    "w.append(route,'user','migration fixture',session_id=sid);"
                    "v=w.overview(route);assert v['messages'][-1]['text']=='migration fixture';"
                    "assert 'usage_ledger' in v and 'cache_management' not in v",
                    str(folder/'unpacked/app'),str(folder)],check=True,cwd=folder,
                    env={**os.environ,'WEVIA_CLAUDE_STATE':str(folder/'cc')})
                for name in release.NATIVE_TLS_LICENSES:
                    self.assertEqual(output.read('app/licenses/' + name),
                                     (release.ROOT / 'vendor/native-tls' / name).read_bytes())
            smoke = runpy.run_path(str(script.with_name('test-node-package.py')))
            with self.assertRaisesRegex(AssertionError, 'missing its bundled Rclone'):
                smoke['verify'](archive, require_rclone=True)
            wrong = 'windows-arm64'
            for name in release.NATIVE:
                (folder / name).rename(folder / (name + '.exe'))
            with self.assertRaisesRegex(ValueError, wrong):
                release.build(archive, wrong, folder)
            with zipfile.ZipFile(archive) as output:
                self.assertIn(f'app/terminal-bin/{ARCH}/workbench-terminal', output.namelist())

    def test_windows_runtime_omits_tk_and_cpython_test_extensions(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            dlls = home / 'DLLs'
            dlls.mkdir()
            (home / 'Lib').mkdir()
            for name in ('python.exe', 'LICENSE.txt', 'python312.dll'):
                (home / name).touch()
            for name in ('Tcl86t.dll', 'tk86t.dll', '_tkinter.pyd', '_testclinic_limited.pyd',
                         '_ctypes_test.pyd', 'xxlimited_35.pyd', 'xxsubtype.pyd',
                         '_ctypes.pyd', '_ssl.pyd', 'libssl-3.dll'):
                (dlls / name).touch()
            with zipfile.ZipFile(io.BytesIO(), 'w') as output, \
                    patch.object(release, 'os', wraps=release.os) as host, \
                    patch.object(sys, 'executable', str(home / 'python.exe')), \
                    patch.object(release, 'native_binary_matches', return_value=True):
                host.name = 'nt'
                release.runtime(output, Path('windows-x86_64'))
                prefix = 'app/runtime/DLLs/'
                self.assertEqual({name[len(prefix):] for name in output.namelist() if name.startswith(prefix)},
                                 {'_ctypes.pyd', '_ssl.pyd', 'libssl-3.dll'})

    def test_native_artifacts_must_match_revision_version_and_contents(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in (*release.NATIVE, release.system_library('linux-x86_64'), release.pigeons_name('linux-x86_64')):
                (folder / name).write_bytes(b'build-1')
            archive = folder / 'build.json'
            first = release.native_manifest(folder, 'linux-x86_64', 'revision-a')
            archive.write_text(json.dumps(first))
            release.verify_native_build(folder, 'linux-x86_64', 'revision-a')
            with self.assertRaises(ValueError):
                release.verify_native_build(folder, 'linux-x86_64', 'revision-b')
            archive.write_text(json.dumps({**first, 'version': '0.0.0'}))
            with self.assertRaises(ValueError):
                release.verify_native_build(folder, 'linux-x86_64', 'revision-a')
            archive.write_text(json.dumps(first))
            (folder / 'workbench').write_bytes(b'build-2')
            with self.assertRaises(ValueError):
                release.verify_native_build(folder, 'linux-x86_64', 'revision-a')

    def test_pe_and_universal_macho_cpu_selection(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / 'program'
            pe = bytearray(72)
            pe[:2] = b'MZ'
            struct.pack_into('<I', pe, 60, 64)
            struct.pack_into('<4sH', pe, 64, b'PE\0\0', 0xAA64)
            binary.write_bytes(pe)
            self.assertTrue(release.native_binary_matches(binary, 'windows-arm64'))
            self.assertFalse(release.native_binary_matches(binary, 'windows-x86_64'))
            arch_table = struct.pack('>II', 0xcafebabe, 2)
            for cpu in (0x0100000C, 0x01000007):
                arch_table += struct.pack('>IIIII', cpu, 0, 64, 64, 0)
            binary.write_bytes(arch_table + bytes(128))
            self.assertTrue(release.native_binary_matches(binary, 'darwin-arm64'))
            self.assertTrue(release.native_binary_matches(binary, 'darwin-x86_64'))
            self.assertFalse(release.native_binary_matches(binary, 'linux-x86_64'))
