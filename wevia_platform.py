"""Process and file conventions shared by native node installations."""
import json
import os
from pathlib import Path
import platform
import shlex
import subprocess
import tempfile


WINDOWS = os.name == 'nt'
SUFFIX = '.exe' if WINDOWS else ''
HOME = (Path(os.environ.get('LOCALAPPDATA', Path.home() / 'AppData/Local')) / 'ClaudeWorkbench' if WINDOWS
        else Path.home() / '.local/share/claude-workbench')
ARCH = f'{platform.system().lower()}-{platform.machine().lower().replace("amd64", "x86_64")}'
BACKGROUND = {'creationflags': subprocess.CREATE_NO_WINDOW} if WINDOWS else {}
DETACHED = {'creationflags': subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP} if WINDOWS else {
    'start_new_session': True}
if WINDOWS:
    import wevia_windows_lock as fcntl
    from wevia_windows_lock import replace_file
else:
    import fcntl
    from os import replace as replace_file


def read_json(file, default=None):
    """Best-effort object state. Damaged user registries use their own recovery."""
    try:
        value = json.loads(file.read_text(encoding='utf-8'))
        return value if isinstance(value, dict) else default
    except (OSError, ValueError):
        return default


def write_json(file, value, *, pretty=False):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile('w', encoding='utf-8', dir=file.parent, delete=False,
                                         prefix=file.name + '.' if pretty else None,
                                         suffix='.tmp' if pretty else None) as stream:
            temporary = Path(stream.name)
            if pretty:
                stream.write(json.dumps(value, ensure_ascii=False, indent=2) + '\n')
            else:
                json.dump(value, stream, ensure_ascii=False)
        replace_file(temporary, file)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def ssh_program(name):
    if WINDOWS:
        return str(Path(os.environ['WINDIR']) / 'System32/OpenSSH' / (name + '.exe'))
    return name


def mount_points():
    if not WINDOWS:
        return ['/']
    import ctypes
    bits = ctypes.windll.kernel32.GetLogicalDrives()
    return [f'{chr(65 + index)}:\\' for index in range(26) if bits & (1 << index)]


def shell_command(args):
    if WINDOWS:
        return '& ' + ' '.join("'" + str(arg).replace("'", "''") + "'" for arg in args)
    return shlex.join(args)


def stop_marker(state, pid):
    return state / f'node-stop-{pid}'
