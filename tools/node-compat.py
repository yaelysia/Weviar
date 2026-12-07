"""Keep a previous updater's tracked PID while it activates the Rust node."""
import os
from pathlib import Path
import sys


def main():
    app = Path(__file__).resolve().parent
    args = sys.argv[1:]
    launcher = app.parent / ('Wevia.exe' if os.name == 'nt' else 'wevia')
    if os.name != 'nt':
        os.execv(str(launcher), [str(launcher), *args])
    if not args or args[0] != 'serve':
        import subprocess
        return subprocess.call([str(launcher), *args])

    # Windows has no exec. The old updater checks the interpreter's actual PID
    # and may terminate that process if activation fails.
    import argparse
    import ctypes
    parser = argparse.ArgumentParser()
    parser.add_argument('--state', type=Path)
    parser.add_argument('--workbench', action='store_true')
    parser.add_argument('--ssh-port', type=int, default=0)
    parser.add_argument('--claude', action='store_true')
    options = parser.parse_args(args[1:])
    if not 0 <= options.ssh_port <= 65535:
        parser.error('SSH port must fit in 16 bits')
    state = options.state or (app / '.state/pigeons' if options.workbench else
                              Path(os.environ['LOCALAPPDATA']) / 'ClaudeWorkbench/pigeons')
    libraries = list((app / 'terminal-bin').glob('windows-*/workbench_terminal_prototype.dll'))
    if len(libraries) != 1:
        raise RuntimeError('The update package must contain its Windows node library.')
    library = ctypes.CDLL(str(libraries[0]))
    serve = library.wevia_node_serve_windows
    serve.argtypes = (ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_wchar_p, ctypes.c_uint32,
                      ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint16)
    serve.restype = ctypes.c_int32
    app, state = str(app), str(state.resolve())
    units = lambda value: len(value.encode('utf-16-le', errors='surrogatepass')) // 2
    return serve(app, units(app), state, units(state), options.workbench, 0, options.ssh_port)


if __name__ == '__main__':
    raise SystemExit(main())
