"""Check a built Android APK with the installed SDK and its actual ELF payloads."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
import zipfile


ABI_MACHINE = {"arm64-v8a": 183, "x86_64": 62}
DEBUG_COMPONENTS = ("org.weviar.android.ProbeReceiver",
                    "org.weviar.android.ComputerUseFixtureActivity")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def elf_load_segments(data, abi, page_size):
    require(data[:6] == b"\x7fELF\x02\x01", "Expected a little-endian ELF64 library.")
    require(len(data) >= 64, "Truncated ELF header.")
    machine = struct.unpack_from("<H", data, 18)[0]
    require(machine == ABI_MACHINE[abi], "ELF machine does not match the selected ABI.")
    offset = struct.unpack_from("<Q", data, 32)[0]
    entry_size, count = struct.unpack_from("<HH", data, 54)
    require(entry_size >= 56 and offset + entry_size * count <= len(data),
            "Invalid ELF program-header table.")
    result = []
    for index in range(count):
        header = struct.unpack_from("<IIQQQQQQ", data, offset + index * entry_size)
        if header[0] != 1:
            continue
        file_offset, address, alignment = header[2], header[3], header[7]
        require(alignment >= page_size and alignment % page_size == 0,
                f"ELF LOAD alignment {alignment} is smaller than {page_size}.")
        require((file_offset - address) % page_size == 0,
                f"ELF LOAD offset/address are not congruent modulo {page_size}.")
        result.append({"offset": file_offset, "virtual_address": address, "alignment": alignment})
    require(result, "ELF contains no LOAD segments.")
    return result


def native_payloads(apk, abi, page_size):
    result = []
    with zipfile.ZipFile(apk) as archive, Path(apk).open("rb") as raw:
        entries = [entry for entry in archive.infolist()
                   if entry.filename.startswith("lib/") and entry.filename.endswith(".so")]
        names = [entry.filename for entry in entries]
        require(len(names) == len(set(names)), "APK contains duplicate native entries.")
        require({name.split("/")[1] for name in names} == {abi},
                "APK native libraries do not match the requested single ABI.")
        required = {f"lib/{abi}/libweviar_core.so", f"lib/{abi}/libjnidispatch.so"}
        require(required.issubset(names), "APK is missing weviar-core or JNA.")
        for entry in entries:
            raw.seek(entry.header_offset)
            local_header = raw.read(30)
            require(len(local_header) == 30 and local_header[:4] == b"PK\x03\x04",
                    "Invalid ZIP local header.")
            name_length, extra_length = struct.unpack_from("<HH", local_header, 26)
            data_offset = entry.header_offset + 30 + name_length + extra_length
            if entry.compress_type == zipfile.ZIP_STORED:
                require(data_offset % page_size == 0,
                        f"{entry.filename}: ZIP data is not aligned to {page_size}.")
            result.append({
                "path": entry.filename, "size": entry.file_size,
                "compressed": entry.compress_type != zipfile.ZIP_STORED,
                "zip_data_offset": data_offset,
                "load_segments": elf_load_segments(archive.read(entry), abi, page_size),
            })
    return result


def apk_metadata(badging, manifest):
    package = re.search(r"^package: name='([^']+)' versionCode='(\d+)' versionName='([^']*)'",
                        badging, re.MULTILINE)
    minimum = re.search(r"^sdkVersion:'(\d+)'", badging, re.MULTILINE)
    target = re.search(r"^targetSdkVersion:'(\d+)'", badging, re.MULTILINE)
    native = re.search(r"^native-code:\s*(.+)$", badging, re.MULTILINE)
    launcher = re.search(r"^launchable-activity:.*$", badging, re.MULTILINE)
    require(package and minimum and target and native, "aapt did not report complete APK metadata.")
    return {
        "application_id": package[1], "version_code": int(package[2]), "version_name": package[3],
        "min_sdk": int(minimum[1]), "target_sdk": int(target[1]),
        "abis": re.findall(r"'([^']+)'", native[1]),
        "launcher": launcher[0].strip() if launcher else "",
        "debuggable": bool(re.search(r"^application-debuggable\s*$", badging, re.MULTILINE)),
        "debug_components": [name for name in DEBUG_COMPONENTS
                             if name in manifest or ('"' + name.removeprefix("org.weviar.android") + '"') in manifest],
    }


def check_metadata(actual, application_id, version_code, version_name, abi,
                   min_sdk, target_sdk, debuggable):
    expected = {"application_id": application_id, "version_code": version_code,
                "version_name": version_name, "abis": [abi], "min_sdk": min_sdk,
                "target_sdk": target_sdk, "debuggable": debuggable}
    for key, value in expected.items():
        require(actual[key] == value, f"{key}: expected {value!r}, got {actual[key]!r}.")
    if not debuggable:
        require(not actual["debug_components"], "Release APK still contains Debug manifest components.")
        require(re.search(r"\blabel='[^']*[^'\s][^']*'", actual["launcher"]) and
                re.search(r"\bicon='res/[^']+'", actual["launcher"]),
                "Release APK needs a launcher label and icon.")


def signer_digest(output, expected):
    digests = re.findall(r"^Signer #\d+ certificate SHA-256 digest:\s*([0-9a-fA-F]+)\s*$",
                         output, re.MULTILINE)
    require(len(digests) == 1, "Expected exactly one verified APK signer.")
    expected = expected.replace(":", "").lower()
    require(re.fullmatch(r"[0-9a-f]{64}", expected), "Expected signer must be a SHA-256 certificate digest.")
    require(digests[0].lower() == expected, "APK signer differs from the expected certificate.")
    return digests[0].lower()


def run_sdk(executable, *arguments):
    completed = subprocess.run([str(executable), *map(str, arguments)], capture_output=True,
                               text=True, encoding="utf-8", errors="replace", timeout=60)
    require(completed.returncode == 0,
            f"{Path(executable).name} failed ({completed.returncode}): {completed.stderr.strip()}")
    return completed.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apk", required=True, type=Path)
    parser.add_argument("--aapt", required=True, type=Path)
    parser.add_argument("--apksigner", required=True, type=Path)
    parser.add_argument("--application-id", required=True)
    parser.add_argument("--version-code", required=True, type=int)
    parser.add_argument("--version-name", required=True)
    parser.add_argument("--abi", required=True, choices=ABI_MACHINE)
    parser.add_argument("--signer-sha256", required=True)
    parser.add_argument("--min-sdk", type=int, default=30)
    parser.add_argument("--target-sdk", type=int, default=36)
    parser.add_argument("--debuggable", choices=("true", "false"), default="false")
    parser.add_argument("--page-size", type=int, choices=(4096, 16384), default=16384)
    args = parser.parse_args()
    try:
        badging = run_sdk(args.aapt, "dump", "badging", args.apk)
        manifest = run_sdk(args.aapt, "dump", "xmltree", args.apk, "AndroidManifest.xml")
        metadata = apk_metadata(badging, manifest)
        check_metadata(metadata, args.application_id, args.version_code, args.version_name,
                       args.abi, args.min_sdk, args.target_sdk, args.debuggable == "true")
        signature = run_sdk(args.apksigner, "verify", "--verbose", "--print-certs", args.apk)
        signer = signer_digest(signature, args.signer_sha256)
        libraries = native_payloads(args.apk, args.abi, args.page_size)
        digest = hashlib.sha256()
        with args.apk.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        print(json.dumps({"ok": True, "apk": str(args.apk), "sha256": digest.hexdigest(),
                          "metadata": metadata, "signer_sha256": signer,
                          "page_size": args.page_size, "native_libraries": libraries},
                         ensure_ascii=False, indent=2))
        return 0
    except (OSError, ValueError, struct.error, zipfile.BadZipFile, subprocess.TimeoutExpired) as error:
        print(json.dumps({"ok": False, "error": str(error)}, ensure_ascii=False), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
