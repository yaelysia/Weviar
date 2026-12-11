"""D0 feasibility: Rclone's external SSH, the native start gate and real SFTP.
The transport adapter below is only a local fixture, not a node RPC or an sshd
configuration change. It exercises the binary streams and inherited lease.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
import uuid


def wait_until(condition, seconds=10):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if condition():
            return
        time.sleep(.02)
    raise AssertionError("D0 condition did not become true")


def leased(path):
    import fcntl
    with path.open("rb+") as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


def external_ssh():
    import fcntl
    # Rclone must still see a subsystem request, rather than an arbitrary
    # command. The test substitutes the fixed server for the SSH transport.
    if sys.argv[2:] != ["-s", "sftp"]:
        raise SystemExit("Unexpected external SSH command")
    base = Path(os.environ["WEVIA_D0_SESSIONS"])
    folder = base / uuid.uuid4().hex
    folder.mkdir()
    nonce = uuid.uuid4().hex
    record = folder / f"writer-{nonce}.json"
    ready = folder / f"writer-{nonce}.ready"
    lease = folder / f"writer-{nonce}.lease"

    def persist(value):
        temp = record.with_suffix(".tmp")
        temp.write_text(json.dumps(value), encoding="utf-8")
        temp.replace(record)

    persist({"nonce": nonce, "stage": "prepared"})
    with lease.open("a+b") as log:
        fcntl.flock(log, fcntl.LOCK_EX)
        child = subprocess.Popen(
            [os.environ["WEVIA_TEST_BINARY"], "__storage-exec", str(folder),
             nonce, "pipe", os.environ["WEVIA_D0_SFTP"]],
            stdin=subprocess.PIPE, stdout=sys.stdout.buffer, stderr=log,
            cwd=os.environ["WEVIA_D0_ROOT"],
        )
    # The actual native launcher/server, not this adapter, holds the lease.
    try:
        wait_until(ready.is_file, 5)
        identity = json.loads(ready.read_bytes())
        assert identity["nonce"] == nonce and identity["pid"] == child.pid
        persist({"nonce": nonce, "stage": "armed", "identity": identity})
        child.stdin.write(nonce.encode("ascii"))
        child.stdin.flush()
        while True:
            data = os.read(0, 65536)
            if not data:
                break
            child.stdin.write(data)
            child.stdin.flush()
        child.stdin.close()
        return child.wait(timeout=5)
    except BrokenPipeError:
        return child.wait(timeout=5)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=5)


@unittest.skipUnless(os.name == "posix" and os.environ.get("WEVIA_TEST_PAIRED_RCLONE"),
                     "requires packaged Rclone and Unix OpenSSH SFTP")
class DispatchD0Test(unittest.TestCase):
    def test_native_gate_external_sftp_and_lease(self):
        import select
        server = next((p for p in map(Path, ["/usr/lib/openssh/sftp-server",
                                           "/usr/libexec/sftp-server"]) if p.is_file()), None)
        self.assertIsNotNone(server, "OpenSSH SFTP subsystem is required")
        rclone = Path(os.environ["WEVIA_TEST_PAIRED_RCLONE"]).resolve(strict=True)
        native = Path(os.environ["WEVIA_TEST_BINARY"]).resolve(strict=True)
        with tempfile.TemporaryDirectory(prefix="weviar-d0-") as temporary:
            root = Path(temporary).resolve()
            sessions = root / "sessions"
            sessions.mkdir()
            remote = root / "remote"
            remote.mkdir()
            alias = root / "alias"
            alias.symlink_to(remote, target_is_directory=True)
            source = root / "source.bin"
            payload = bytes(range(256)) * 257
            source.write_bytes(payload)
            adapter = [sys.executable, "-B", str(Path(__file__).resolve()), "--ssh"]
            external = " ".join('"' + a.replace('"', '""') + '"' for a in adapter)
            env = {**{k: v for k, v in os.environ.items() if not k.startswith("RCLONE_")},
                   "WEVIA_TEST_BINARY": str(native), "WEVIA_D0_SESSIONS": str(sessions),
                   "WEVIA_D0_SFTP": str(server), "WEVIA_D0_ROOT": str(root),
                   "RCLONE_CONFIG_D0_TYPE": "sftp", "RCLONE_CONFIG_D0_SSH": external,
                   "RCLONE_CONFIG_D0_SHELL_TYPE": "none",
                   "RCLONE_CONFIG_D0_DISABLE_HASHCHECK": "true"}
            def copy(src, dst):
                result = subprocess.run(
                    [str(rclone), "copyto", str(src), str(dst), "--config", os.devnull,
                     "--transfers", "1", "--checkers", "1", "--retries", "1",
                     "--low-level-retries", "1", "--immutable"],
                    env=env, timeout=25, capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))

            target = "d0:" + str(alias / "data.bin")
            copy(source, target)
            self.assertEqual((remote / "data.bin").read_bytes(), payload)
            output = root / "received.bin"
            copy(target, output)
            self.assertEqual(output.read_bytes(), payload)
            files = list(sessions.glob("*/writer-*.lease"))
            self.assertTrue(files, "Rclone never used the external adapter")
            wait_until(lambda: not any(leased(p) for p in files))

            # Send a real SFTP INIT frame; the VERSION frame proves that
            # the actual server is running with binary stdout intact.
            before = set(sessions.iterdir())
            proc = subprocess.Popen([*adapter, "-s", "sftp"], env=env,
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE)
            try:
                proc.stdin.write(b"\x00\x00\x00\x05\x01\x00\x00\x00\x03")
                proc.stdin.flush()
                self.assertTrue(select.select([proc.stdout], [], [], 10)[0],
                                "SFTP server did not return a VERSION frame")
                def read_exact(n):
                    result = bytearray()
                    deadline = time.monotonic() + 5
                    while len(result) < n:
                        self.assertTrue(select.select([proc.stdout], [], [],
                                        max(0, deadline-time.monotonic()))[0])
                        chunk = os.read(proc.stdout.fileno(), n-len(result))
                        self.assertTrue(chunk)
                        result.extend(chunk)
                    return bytes(result)
                length = int.from_bytes(read_exact(4), "big")
                self.assertLess(length, 65536)
                self.assertEqual(read_exact(length)[:5], b"\x02\x00\x00\x00\x03")
                session, = set(sessions.iterdir()) - before
                hold, = session.glob("writer-*.lease")
                self.assertTrue(leased(hold))
                # Controller disappearance closes the data pipe. The lease
                # must not be removed independently of the actual server.
                proc.kill()
                proc.wait(timeout=5)
                wait_until(lambda: not leased(hold))
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                for stream in (proc.stdin, proc.stdout, proc.stderr):
                    stream.close()



def windows_forward_fixture():
    """Emulate only the SSH direct-tcpip carrier, not the native SFTP server.

    The production Windows adapter must send a grant header and then preserve
    all binary frames through multiple stdin writes. The actual native gate
    runs the system's Win32-OpenSSH sftp-server.exe.
    """
    if sys.argv[2:] != ["-T", "-W", "127.0.0.1:12345", "peer"]:
        raise SystemExit("Expected the fixed SSH forwarding command")
    import base64
    frame = sys.stdin.buffer.read(65)
    prefix = (os.environ["WEVIA_D0_GRANT"] + "S").encode("ascii")
    if len(frame) != 65 or frame[:33] != prefix:
        raise SystemExit("Incorrect resource stream preamble")
    client = frame[33:]
    server = uuid.uuid4().hex.encode("ascii")
    folder = Path(os.environ["WEVIA_D0_SESSIONS"]) / uuid.uuid4().hex
    folder.mkdir()
    # Test-only signer. Git for Windows ships OpenSSL; use its actual
    # Ed25519 implementation rather than duplicating cryptography in Python.
    openssl=os.environ["WEVIA_D0_OPENSSL"]
    signer=os.environ["WEVIA_D0_SIGNER"]
    def material(role):
        return b"Weviar/member-session/v1\0Weviar/storage-stream/v2\0"+role+prefix+client+server
    message=folder/"auth-message"
    message.write_bytes(material(b"S"))
    signature=subprocess.check_output([openssl,"pkeyutl","-sign","-rawin","-inkey",signer,"-keyform","DER","-in",str(message)])
    sys.stdout.buffer.write(server+base64.b64encode(signature))
    sys.stdout.buffer.flush()
    sig=folder/"auth-signature"
    sig.write_bytes(base64.b64decode(sys.stdin.buffer.read(88),validate=True))
    message.write_bytes(material(b"C"))
    key=Path(os.environ["WEVIA_D0_EXECUTOR_STATE"])/"mesh/member.pk8"
    pub=folder/"executor-public.der"
    # ring emits PKCS#8 v2 with an appended Ed25519 public-key BIT STRING.
    # OpenSSL's private-key decoder does not consistently accept that
    # optional v2 field. Verify using only the fixture's public key.
    document=key.read_bytes()
    if not (document[-35:-32]==b"\x03\x21\x00" or document[-35:-32]==b"\x81\x21\x00"):
        raise RuntimeError("Unexpected fixture Ed25519 public-key encoding")
    pub.write_bytes(bytes.fromhex("302a300506032b6570032100")+document[-32:])
    subprocess.run([openssl,"pkeyutl","-verify","-rawin","-pubin","-inkey",str(pub),"-keyform","DER",
                    "-in",str(message),"-sigfile",str(sig)],check=True,capture_output=True)
    sys.stdout.buffer.write(b"OK")
    sys.stdout.buffer.flush()
    nonce = uuid.uuid4().hex
    record = folder / f"writer-{nonce}.json"
    ready = folder / f"writer-{nonce}.ready"

    def persist(value):
        temp = record.with_suffix(".tmp")
        temp.write_text(json.dumps(value), encoding="utf-8")
        temp.replace(record)

    persist({"nonce": nonce, "stage": "prepared"})
    with (folder / "server.log").open("ab") as log:
        child = subprocess.Popen(
            [os.environ["WEVIA_TEST_BINARY"], "__storage-exec", str(folder),
             nonce, "pipe", os.environ["WEVIA_D0_SFTP"]],
            stdin=subprocess.PIPE, stdout=sys.stdout.buffer, stderr=log,
            cwd=os.environ["WEVIA_D0_ROOT"],
        )
        try:
            wait_until(ready.is_file, 5)
            identity = json.loads(ready.read_bytes())
            persist({"nonce": nonce, "stage": "armed", "identity": identity})
            child.stdin.write(nonce.encode("ascii"))
            child.stdin.flush()
            while True:
                data = sys.stdin.buffer.read1(65536)
                if not data:
                    break
                child.stdin.write(data)
                child.stdin.flush()
            child.stdin.close()
            return child.wait(timeout=10)
        except BrokenPipeError:
            return child.wait(timeout=10)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=10)


@unittest.skipUnless(os.name == "nt" and os.environ.get("WEVIA_TEST_LIFETIME_RCLONE"),
                     "requires Windows and packaged Rclone")
class WindowsNativeStreamTest(unittest.TestCase):
    def test_native_windows_adapter_and_system_sftp_binary_stream(self):
        import base64
        import shutil
        server = Path(os.environ["WINDIR"]) / "System32/OpenSSH/sftp-server.exe"
        self.assertTrue(server.is_file(), "Windows OpenSSH Server is required for this test")
        native = Path(os.environ["WEVIA_TEST_BINARY"]).resolve(strict=True)
        rclone = Path(os.environ["WEVIA_TEST_LIFETIME_RCLONE"]).resolve(strict=True)
        with tempfile.TemporaryDirectory(prefix="weviar-windows-stream-") as temporary:
            root = Path(temporary).resolve()
            sessions = root / "sessions"
            sessions.mkdir()
            remote = root / "remote"
            remote.mkdir()
            source = root / "source.bin"
            received = root / "received.bin"
            # Multiple SFTP request/response windows, including NUL and
            # non-UTF8 bytes. A one-shot stdin/EOF relay cannot pass this.
            payload = bytes(range(256)) * 8193
            source.write_bytes(payload)
            grant = uuid.uuid4().hex
            executor_state=root/"executor"
            executor_state.mkdir()
            git=shutil.which("git")
            candidates=[shutil.which("openssl")]
            roots=[Path(os.environ.get("ProgramFiles",r"C:\Program Files"))/"Git"]
            if git:
                roots.extend(Path(git).resolve().parents)
            for root in roots:
                candidates.extend(str(root/name) for name in ("usr/bin/openssl.exe","mingw64/bin/openssl.exe"))
            openssl=next((str(p) for p in candidates if p and Path(p).is_file()),None)
            self.assertIsNotNone(openssl,"OpenSSL from Git for Windows is required for the synthetic signing peer")
            signer=root/"fixture-signer.der"
            signer.write_bytes(bytes.fromhex("302e020100300506032b657004220420")+bytes(range(1,33)))
            public=subprocess.check_output([openssl,"pkey","-in",str(signer),"-inform","DER","-pubout","-outform","DER"])
            owner_member=public[-32:].hex()

            def encode(value):
                return base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip("=")

            config = encode({
                "ssh": [Path(sys.executable).as_posix(), "-B", Path(__file__).resolve().as_posix(),
                        "--windows-forward", "-T", "peer"],
                "ticket": encode({"id": grant}),
                "stream_port": 12345,
                "executor_state":str(executor_state),"owner_member":owner_member,
            })
            external = f'"{native.as_posix()}" __storage-ssh {config}'
            env = {
                **{k:v for k,v in os.environ.items() if not k.startswith("RCLONE_")},
                "WEVIA_TEST_BINARY": str(native), "WEVIA_D0_GRANT": grant,
                "WEVIA_D0_OPENSSL":openssl,"WEVIA_D0_SIGNER":str(signer),
                "WEVIA_D0_EXECUTOR_STATE":str(executor_state),
                "WEVIA_D0_SESSIONS": str(sessions), "WEVIA_D0_ROOT": str(root),
                "WEVIA_D0_SFTP": str(server), "RCLONE_CONFIG_D0_TYPE": "sftp",
                "RCLONE_CONFIG_D0_SSH": external, "RCLONE_CONFIG_D0_SHELL_TYPE": "none",
                "RCLONE_CONFIG_D0_DISABLE_HASHCHECK": "true",
            }
            target = "d0:/" + (remote / "data.bin").as_posix()
            empty_config = root / "rclone.conf"
            empty_config.touch()

            def copy(src, dst):
                result = subprocess.run(
                    [str(rclone), "copyto", str(src), str(dst), "--config", str(empty_config),
                     "--transfers", "1", "--checkers", "1", "--retries", "1",
                     "--low-level-retries", "1", "--immutable"],
                    env=env, timeout=45, capture_output=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))

            copy(source, target)
            self.assertEqual((remote / "data.bin").read_bytes(), payload)
            copy(target, received)
            self.assertEqual(received.read_bytes(), payload)
            self.assertTrue(list(sessions.glob("*/writer-*.ready")), "native launch gate did not run")

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--windows-forward":
        sys.exit(windows_forward_fixture())
    if len(sys.argv) > 1 and sys.argv[1] == "--ssh":
        sys.exit(external_ssh())
    unittest.main()
