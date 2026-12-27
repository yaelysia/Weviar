"""Identify the client half of an accepted node connection using OS socket ownership."""
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import os
import socket
import struct
import subprocess
import sys
import time

import wevia_native_system


def account_name():
    if os.name == 'nt':
        import ctypes as ct
        from ctypes import wintypes as wt
        # UNLEN is 256. Read the account of the calling thread/process token.
        name = ct.create_unicode_buffer(257)
        size = wt.DWORD(len(name))
        if not ct.WinDLL('advapi32', use_last_error=True).GetUserNameW(name, ct.byref(size)):
            raise ct.WinError(ct.get_last_error())
        return name.value
    import pwd
    return pwd.getpwuid(os.geteuid()).pw_name


def linux_owner(client, server):
    for table, family in (('/proc/net/tcp', socket.AF_INET), ('/proc/net/tcp6', socket.AF_INET6)):
        def address(endpoint):
            host, port = endpoint
            packed = socket.inet_pton(family, host if family == socket.AF_INET else '::ffff:' + host)
            words = struct.unpack('=' + 'I' * (len(packed) // 4), packed)
            return ''.join(f'{word:08X}' for word in words) + f':{port:04X}'
        pair = [address(client), address(server)]
        try:
            with open(table, encoding='ascii') as rows:
                for row in rows:
                    fields = row.split()
                    if fields[1:3] == pair and fields[3] == '01' and fields[9] != '0':
                        return int(fields[7]) == os.geteuid()
        except FileNotFoundError:
            continue
    return False


def mac_owner(client, server):
    # Select only descriptors held by this UID. Match the outbound socket,
    # since the reverse direction always belongs to the node itself.
    result = subprocess.run(['/usr/sbin/lsof', '-nP', '-a', '-u', str(os.geteuid()),
                             '-iTCP:' + str(server[1]), '-sTCP:ESTABLISHED', '-Fn'],
                            capture_output=True, timeout=5, text=True, errors='replace')
    expected = f'n{client[0]}:{client[1]}->{server[0]}:{server[1]}'
    names = result.stdout.replace('[::ffff:', '').replace(']', '').splitlines()
    return result.returncode == 0 and expected in names


def windows_owner(client, server):
    import ctypes as ct
    from ctypes import wintypes as wt
    from contextlib import ExitStack

    kernel = ct.WinDLL('kernel32', use_last_error=True)
    security = ct.WinDLL('advapi32', use_last_error=True)
    tcp_table = ct.WinDLL('iphlpapi').GetExtendedTcpTable
    tcp_table.argtypes = (ct.c_void_p, ct.POINTER(wt.DWORD), wt.BOOL, wt.ULONG, ct.c_int, wt.ULONG)
    tcp_table.restype = wt.DWORD
    kernel.OpenProcess.argtypes = (wt.DWORD, wt.BOOL, wt.DWORD)
    kernel.OpenProcess.restype = wt.HANDLE
    kernel.CloseHandle.argtypes = (wt.HANDLE,)
    security.OpenProcessToken.argtypes = (wt.HANDLE, wt.DWORD, ct.POINTER(wt.HANDLE))
    security.GetTokenInformation.argtypes = (wt.HANDLE, ct.c_int, ct.c_void_p, wt.DWORD, ct.POINTER(wt.DWORD))
    security.EqualSid.argtypes = (ct.c_void_p, ct.c_void_p)

    def client_pid(family):
        # MIB_TCPTABLE_OWNER_PID and MIB_TCP6TABLE_OWNER_PID use network-order
        # addresses/ports and native DWORDs for PID and connection state.
        size = wt.DWORD()
        table = None
        for _ in range(4):
            code = tcp_table(table, ct.byref(size), False, family, 5, 0)  # TCP_TABLE_OWNER_PID_ALL
            if code == 0 and table is not None:
                break
            if code != 122:  # ERROR_INSUFFICIENT_BUFFER
                return None
            table = ct.create_string_buffer(size.value)
        else:
            return None
        ipv4 = family == socket.AF_INET
        row = struct.Struct('=I4sI4sII' if ipv4 else '=16sII16sIIII')
        count, = struct.unpack_from('=I', table)
        for index in range(count):
            fields = row.unpack_from(table, 4 + index * row.size)
            if ipv4:
                state, local, lp, remote, rp, pid = fields
            else:
                local, _, lp, remote, _, rp, state, pid = fields
            if state != 5 or lp != socket.htons(client[1]) or rp != socket.htons(server[1]):
                continue
            prefix = '' if ipv4 else '::ffff:'
            if (local == socket.inet_pton(family, prefix + client[0]) and
                    remote == socket.inet_pton(family, prefix + server[0])):
                return pid
        return None

    def token_user(process, handles):
        token = wt.HANDLE()
        if not security.OpenProcessToken(process, 8, ct.byref(token)):  # TOKEN_QUERY
            raise ct.WinError(ct.get_last_error())
        handles.callback(kernel.CloseHandle, token)
        size = wt.DWORD()
        security.GetTokenInformation(token, 1, None, 0, ct.byref(size))  # TokenUser
        if not size.value:
            raise ct.WinError(ct.get_last_error())
        data = ct.create_string_buffer(size.value)
        if not security.GetTokenInformation(token, 1, data, size, ct.byref(size)):
            raise ct.WinError(ct.get_last_error())
        return data  # TOKEN_USER's first field points to the SID inside this buffer.

    for family in (socket.AF_INET, socket.AF_INET6):
        pid = client_pid(family)
        if not pid:
            continue
        with ExitStack() as handles:
            process = kernel.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
            if not process:
                return False
            handles.callback(kernel.CloseHandle, process)
            if client_pid(family) != pid:
                return False
            caller = token_user(process, handles)
            owner = token_user(wt.HANDLE(-1), handles)  # GetCurrentProcess pseudo-handle
            return bool(security.EqualSid(ct.c_void_p.from_buffer(caller), ct.c_void_p.from_buffer(owner)))
    return False


def owned_by_node_account(connection):
    try:
        client = connection.getpeername()
        server = connection.getsockname()
        if server[0] != '127.0.0.1' or not client[0].startswith('127.'):
            return False
        native = wevia_native_system.socket_owner(client, server)
        if native is not None:
            return native
        if sys.platform == 'linux':
            return linux_owner(client, server)
        if sys.platform == 'darwin':
            return mac_owner(client, server)
        if os.name == 'nt':
            return windows_owner(client, server)
    except (OSError, ValueError, subprocess.SubprocessError, struct.error):
        pass
    return False


def connect_owned(connection):
    """Connect to an account-local HTTP server and verify the accepted socket before writing."""
    connection.connect()
    deadline = time.monotonic() + 1
    while not owned_by_node_account(connection.sock):
        if time.monotonic() >= deadline:
            connection.close()
            raise PermissionError('无法确认回环服务属于当前账户')
        time.sleep(.01)


@contextmanager
def owned_http(port, timeout):
    """Check the account before exposing the connected socket, including for TLS bootstrap."""
    with closing(HTTPConnection('127.0.0.1', port, timeout=timeout)) as connection:
        connect_owned(connection)
        yield connection
