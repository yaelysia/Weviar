"""Check the release builder uses native binaries matching the asset platform."""
import importlib.util
import io
import json
from pathlib import Path
import runpy
import shutil
import struct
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


class NativePackageTest(unittest.TestCase):
    @unittest.skipUnless(ARCH.startswith(('linux-', 'darwin-')), 'POSIX 构建主机')
    def test_native_package_then_wrong_architecture(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in ('wevia', 'workbench', 'workbench-terminal'):
                shutil.copyfile(sys.executable, folder / name)
            shutil.copyfile(sys.executable, folder / release.system_library(ARCH))
            archive = folder / 'node.zip'
            release.build(archive, ARCH, folder)
            with zipfile.ZipFile(archive) as output:
                self.assertIn('wevia', output.namelist())
                self.assertIn(f'app/terminal-bin/{ARCH}/workbench', output.namelist())
                self.assertIn('app/wevia_console.py', output.namelist())
                for name in release.NATIVE_TLS_LICENSES:
                    self.assertEqual(output.read('app/licenses/' + name),
                                     (release.ROOT / 'vendor/native-tls' / name).read_bytes())
            smoke = runpy.run_path(str(script.with_name('test-node-package.py')))
            with self.assertRaisesRegex(AssertionError, 'missing its bundled Rclone'):
                smoke['verify'](archive, require_rclone=True)
            wrong = 'windows-arm64'
            for name in ('wevia', 'workbench', 'workbench-terminal'):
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
            for name in (*release.NATIVE, release.system_library('linux-x86_64')):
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
