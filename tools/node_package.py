"""File names shared by the desktop builder, artifact checks and CI restore."""
from pathlib import Path

from network_components import NETWORK_NATIVE, component_names


CORE_NATIVE = ('wevia', 'workbench', 'workbench-terminal')
NATIVE = (*CORE_NATIVE, NETWORK_NATIVE)
PIGEONS_FILES = ('PIGEONS.md', 'PIGEONS-LICENSE-MIT.txt', 'PIGEONS-LICENSE-APACHE.txt')


def system_library(arch):
    if arch.startswith('windows-'):
        return 'workbench_terminal_prototype.dll'
    if arch.startswith('darwin-'):
        return 'libworkbench_terminal_prototype.dylib'
    return 'libworkbench_terminal_prototype.so'


class PackageFiles:
    """Map archive entries to local binary names, even when cross-checking a different OS."""

    def __init__(self, arch):
        suffix = '.exe' if arch.startswith('windows-') else ''
        self.launcher = 'Wevia.exe' if suffix else 'wevia'
        self.terminal = f'app/terminal-bin/{arch}/workbench-terminal{suffix}'
        self.tools = f'app/tool-bin/{arch}/'
        self.rclone = 'rclone' + suffix
        terminal = [name + suffix for name in CORE_NATIVE[1:]] + [system_library(arch)]
        self.core = {self.launcher: 'wevia' + suffix,
                     **{f'app/terminal-bin/{arch}/{name}': name for name in terminal}}
        self.native = {**self.core, **{self.tools + name: name for name in component_names(arch)}}
        self.required = {*self.native, 'app/build.json', 'app/wevia-release.json',
                         self.tools + self.rclone, *(self.tools + name for name in PIGEONS_FILES)}
        self.restore = {entry: Path('terminal-prototype/target/release') / name for entry, name in self.core.items()}
        self.restore[self.tools + self.rclone] = Path('output/rclone') / arch / self.rclone
