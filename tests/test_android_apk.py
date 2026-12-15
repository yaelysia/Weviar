"""Focused release checks: wrong signer, leaked probes and invalid ELF/ZIP alignment."""
import importlib.util
from pathlib import Path
import struct
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("check_android_apk", ROOT / "tools/check-android-apk.py")
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)


def elf(alignment=16384, address=0):
    data = bytearray(120)
    data[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", data, 18, 183)
    struct.pack_into("<Q", data, 32, 64)
    struct.pack_into("<HH", data, 54, 56, 1)
    struct.pack_into("<IIQQQQQQ", data, 64, 1, 5, 0, address, 0, len(data), len(data), alignment)
    return bytes(data)


def write_apk(path, align_zip=True, payload=None):
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_STORED) as archive:
        for name in ("libweviar_core.so", "libjnidispatch.so"):
            entry = zipfile.ZipInfo("lib/arm64-v8a/" + name)
            if align_zip:
                base = archive.fp.tell() + 30 + len(entry.filename.encode("utf-8"))
                padding = (-base) % 16384
                if 0 < padding < 4:
                    padding += 16384
                if padding:
                    entry.extra = struct.pack("<HH", 0xCAFE, padding - 4) + bytes(padding - 4)
            archive.writestr(entry, payload or elf())


class AndroidApkTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        (ROOT / ".cache").mkdir(exist_ok=True)

    def test_actual_elf_and_zip_alignment(self):
        with tempfile.TemporaryDirectory(prefix="weviar-apk-", dir=ROOT / ".cache") as directory:
            apk = Path(directory) / "synthetic.apk"
            write_apk(apk)
            libraries = CHECK.native_payloads(apk, "arm64-v8a", 16384)
            self.assertEqual(len(libraries), 2)
            self.assertTrue(all(item["zip_data_offset"] % 16384 == 0 for item in libraries))
            write_apk(apk, align_zip=False)
            with self.assertRaisesRegex(ValueError, "ZIP data"):
                CHECK.native_payloads(apk, "arm64-v8a", 16384)
            write_apk(apk, payload=elf(alignment=4096))
            with self.assertRaisesRegex(ValueError, "ELF LOAD alignment"):
                CHECK.native_payloads(apk, "arm64-v8a", 16384)

    def test_misaligned_or_wrong_architecture_elf_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "not congruent"):
            CHECK.elf_load_segments(elf(address=4096), "arm64-v8a", 16384)
        with self.assertRaisesRegex(ValueError, "machine"):
            CHECK.elf_load_segments(elf(), "x86_64", 16384)

    def test_release_rejects_debuggable_and_debug_manifest_components(self):
        badging = ("package: name='org.weviar.android' versionCode='6' versionName='0.1.0-rc.1'\n"
                   "sdkVersion:'30'\ntargetSdkVersion:'36'\nnative-code: 'arm64-v8a'\n"
                   "launchable-activity: name='org.weviar.android.MainActivity'  label='织域' icon='res/mipmap/ic_launcher.xml'\n")
        metadata = CHECK.apk_metadata(badging, "")
        args = ("org.weviar.android", 6, "0.1.0-rc.1", "arm64-v8a", 30, 36, False)
        CHECK.check_metadata(metadata, *args)
        for missing in ("织域", "res/mipmap/ic_launcher.xml"):
            with self.assertRaisesRegex(ValueError, "launcher"):
                CHECK.check_metadata(CHECK.apk_metadata(badging.replace(missing, ""), ""), *args)
        leaked = CHECK.apk_metadata(badging, 'A: android:name=".ProbeReceiver"')
        with self.assertRaisesRegex(ValueError, "Debug manifest"):
            CHECK.check_metadata(leaked, *args)
        debug = CHECK.apk_metadata(badging + "application-debuggable\n", "")
        with self.assertRaisesRegex(ValueError, "debuggable"):
            CHECK.check_metadata(debug, *args)
        CHECK.check_metadata(debug, *args[:-1], True)

    def test_signer_mismatch_is_rejected_for_upgrade(self):
        expected = "ab" * 32
        output = "Signer #1 certificate SHA-256 digest: " + expected + "\n"
        self.assertEqual(CHECK.signer_digest(output, expected), expected)
        with self.assertRaisesRegex(ValueError, "differs"):
            CHECK.signer_digest(output, "cd" * 32)


if __name__ == "__main__":
    (ROOT / ".cache").mkdir(exist_ok=True)
    unittest.main()
