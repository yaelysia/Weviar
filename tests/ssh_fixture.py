"""Linux OpenSSH servers used by both session and membership tests."""
import os
import shutil
import subprocess
import time

from tests.ports import free_port


def ssh_key(path):
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(path)], check=True, timeout=10)


def start_sshd(cleanup, root, account, authorized, *, program='/usr/sbin/sshd', subsystem=None):
    """Start one pinned, public-key-only listener. Only mesh tests need PAM and SFTP."""
    key = root / 'sshd_ed25519'
    ssh_key(key)
    port = free_port()
    config, pidfile, log = root / 'sshd.conf', root / 'sshd.pid', root / 'sshd.log'
    monitor = []
    if subsystem:
        # CI uses a privileged monitor for PTY login records. On hosts without
        # passwordless sudo the same PTY assertions run under the test user.
        if os.geteuid() and shutil.which('sudo'):
            if subprocess.run(['sudo', '-n', 'true'], capture_output=True).returncode == 0:
                monitor = ['sudo', '-n']
        home = root
        extra = f'StrictModes no\nUsePAM yes\nSubsystem sftp {subsystem}'
    else:
        home = root / 'home'
        extra = 'UsePAM no\nMaxSessions 10\nLogLevel VERBOSE'
    config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
HostKey "{key}"
PidFile "{pidfile}"
AuthorizedKeysFile "{authorized}"
AllowUsers {account}
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
AllowTcpForwarding local
PermitOpen 127.0.0.1:*
SetEnv HOME={home}
{extra}
""")
    with log.open('wb') as output:
        daemon = subprocess.Popen([*monitor, program, '-De', '-f', str(config)], stdin=subprocess.DEVNULL,
                                  stdout=output, stderr=output)

    pid = None

    def stop():
        if daemon.poll() is None:
            if monitor and pid:
                subprocess.run([*monitor, 'kill', '-TERM', pid], capture_output=True)
            else:
                daemon.terminate()
            daemon.wait(timeout=8)

    cleanup(stop)
    for _ in range(100):
        if daemon.poll() is not None:
            raise RuntimeError(log.read_text(errors='replace'))
        if pidfile.is_file():
            value = pidfile.read_text().strip()
            if value.isdecimal() and int(value) > 1:
                pid = value
                return port
        time.sleep(.03)
    raise RuntimeError('Loopback SSH did not start: ' + log.read_text(errors='replace'))
