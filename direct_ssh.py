"""Alternate direct route for recovery of the legacy VPS SSH output subscription."""

import os
from pathlib import Path, PureWindowsPath
import shlex
import socket
import subprocess
import sys
import threading


def recovery_command(client, host):
    """Reuse the configured Windows identity and pinned host keys in WSL."""
    output = subprocess.check_output([*client, '-T', '-G', host], text=True, timeout=5)
    settings = dict(line.split(' ', 1) for line in output.splitlines() if ' ' in line)
    if not all(settings.get(option) for option in ('identityfile', 'userknownhostsfile', 'user', 'hostname')):
        raise subprocess.SubprocessError('SSH 备用直连缺少身份或主机配置')
    config = PureWindowsPath(client[client.index('-F') + 1])
    identity = settings['identityfile']
    if identity.startswith('~/'):
        identity = str(config.parent.parent / identity[2:])

    def wsl_path(path):
        return subprocess.check_output(['wslpath', '-u', path], text=True, timeout=5).strip()

    identity_bytes = Path(wsl_path(identity)).read_bytes()
    known_hosts = wsl_path(settings['userknownhostsfile'])
    # The SSH client closes inherited descriptors. Refer to the parent's
    # anonymous file instead, held open only for this subscription.
    fd = os.memfd_create('workbench-ssh-identity')
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(os.dup(fd), 'wb') as stream:
            stream.write(identity_bytes)
        bind_address = settings.get('bindaddress', '')
        pipe = shlex.join([sys.executable, str(Path(__file__).resolve()), bind_address, '%h', '%p'])
        command = [
            'ssh', '-T', '-F', '/dev/null', '-p', '443', '-l', settings['user'],
            '-i', f'/proc/{os.getpid()}/fd/{fd}', '-o', 'IdentitiesOnly=yes',
            '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=yes',
            '-o', 'UserKnownHostsFile=' + known_hosts, '-o', 'UpdateHostKeys=no',
            '-o', 'ConnectTimeout=10', '-o', 'ServerAliveInterval=15',
            '-o', 'ServerAliveCountMax=2', '-o', 'ProxyCommand=' + pipe,
            settings['hostname'],
        ]
        return command, fd
    except BaseException:
        os.close(fd)
        raise


def relay(bind_address, hostname, port):
    # This is a local pipe to the same VPS. Limit segment size only on this
    # socket so it can pass through the direct path that stalled on bulk data.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as connection:
        connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_MAXSEG, 1000)
        if bind_address:
            connection.bind((bind_address, 0))
        connection.settimeout(10)
        connection.connect((hostname, int(port)))
        connection.settimeout(None)

        def upload():
            try:
                while chunk := os.read(sys.stdin.fileno(), 65536):
                    connection.sendall(chunk)
                connection.shutdown(socket.SHUT_WR)
            except OSError:
                return

        threading.Thread(target=upload, daemon=True).start()
        while chunk := connection.recv(65536):
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()


if __name__ == '__main__':
    relay(*sys.argv[1:])
