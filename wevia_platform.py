"""Process and file conventions shared by native node installations."""
import os
from pathlib import Path
import platform
import shlex
import subprocess


WINDOWS = os.name == 'nt'
SUFFIX = '.exe' if WINDOWS else ''
HOME = (Path(os.environ.get('LOCALAPPDATA', Path.home() / 'AppData/Local')) / 'ClaudeWorkbench' if WINDOWS
        else Path.home() / '.local/share/claude-workbench')
ARCH = f'{platform.system().lower()}-{platform.machine().lower().replace("amd64", "x86_64")}'
BACKGROUND = {'creationflags': subprocess.CREATE_NO_WINDOW} if WINDOWS else {}
DETACHED = {'creationflags': subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP} if WINDOWS else {
    'start_new_session': True}
if WINDOWS:
    from wevia_windows_lock import replace_file
else:
    from os import replace as replace_file


def ssh_program(name):
    if WINDOWS:
        return str(Path(os.environ['WINDIR']) / 'System32/OpenSSH' / (name + '.exe'))
    return name


def mount_points():
    if not WINDOWS:
        return ['/']
    import ctypes
    bits = ctypes.windll.kernel32.GetLogicalDrives()
    return [str(Path(f'{chr(65 + index)}:/')) for index in range(26) if bits & (1 << index)]


def shell_command(args):
    if WINDOWS:
        return '& ' + ' '.join("'" + str(arg).replace("'", "''") + "'" for arg in args)
    return shlex.join(args)


def stop_marker(state, pid):
    return state / f'node-stop-{pid}'
