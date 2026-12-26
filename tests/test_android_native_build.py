"""Exercise native-build flag scoping with fake Cargo; no compiler or SDK runs."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SEPARATOR = "\x1f"
FAKE_CARGO = """#!/bin/sh
set -eu
printf '%s' "${CARGO_ENCODED_RUSTFLAGS-}" > "$WEVIAR_TEST_LOG/$1.encoded"
printf '%s' "${CARGO_ENCODED_RUSTFLAGS+x}" > "$WEVIAR_TEST_LOG/$1.present"
printf '%s' "${RUSTFLAGS-}" > "$WEVIAR_TEST_LOG/$1.plain"
case "$1" in
    build)
        mkdir -p "$CARGO_TARGET_DIR/aarch64-linux-android/release"
        printf 'synthetic library' > "$CARGO_TARGET_DIR/aarch64-linux-android/release/libweviar_core.so"
        ;;
    run)
        while [ "$1" != "--library" ]; do shift; done
        shift
        test -s "$1"
        while [ "$1" != "--out-dir" ]; do shift; done
        shift
        mkdir -p "$1/org/weviar/core"
        printf '// synthetic binding' > "$1/org/weviar/core/weviar_core.kt"
        ;;
    *) exit 2 ;;
esac
"""


def shell_path(path):
    value = path.resolve().as_posix()
    if os.name == "nt":
        return "/" + value[0].lower() + value[2:]
    return value


class AndroidNativeBuildTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.shell = (r"C:\Program Files\Git\bin\bash.exe" if os.name == "nt" else shutil.which("sh"))
        if not cls.shell or not Path(cls.shell).is_file():
            raise unittest.SkipTest("A POSIX shell is required; never substitute WSL.")
        (ROOT / ".cache").mkdir(exist_ok=True)

    def check_flags(self, plain, encoded, relative_out=False, relative_target=False):
        with tempfile.TemporaryDirectory(prefix="native flags ", dir=ROOT / ".cache") as directory:
            base = Path(directory)
            repo, cargo_home, target = [base / name for name in
                                         ("repo with spaces", "cargo with spaces", "target with spaces")]
            (repo / "android").mkdir(parents=True)
            (repo / "crates/weviar-core").mkdir(parents=True)
            script = repo / "android/build-native.sh"
            script.write_bytes((ROOT / "android/build-native.sh").read_bytes())
            ndk = base / "ndk with spaces"
            compiler = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang"
            compiler.parent.mkdir(parents=True)
            compiler.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            compiler.chmod(0o755)
            cargo = base / "fake cargo"
            cargo.write_text(FAKE_CARGO, encoding="utf-8", newline="\n")
            cargo.chmod(0o755)
            logs = base / "logs"
            logs.mkdir()
            env = os.environ.copy()
            env.update(CARGO=shell_path(cargo), CARGO_HOME=shell_path(cargo_home),
                       CARGO_TARGET_DIR=shell_path(target), ANDROID_NDK_HOME=shell_path(ndk),
                       WEVIAR_ANDROID_ABI="arm64-v8a", WEVIAR_ANDROID_PROFILE="release",
                       WEVIAR_ANDROID_OUT=shell_path(base / "output with spaces"),
                       WEVIAR_TEST_LOG=shell_path(logs), RUSTFLAGS=plain)
            if relative_out:
                env["WEVIAR_ANDROID_OUT"] = "../output with spaces"
            if relative_target:
                env.update(CARGO_TARGET_DIR="../target with spaces", CARGO_HOME="../cargo with spaces",
                           CARGO="../fake cargo", ANDROID_NDK_HOME="../ndk with spaces")
            if encoded is None:
                env.pop("CARGO_ENCODED_RUSTFLAGS", None)
                expected = plain.split()
            else:
                env["CARGO_ENCODED_RUSTFLAGS"] = encoded
                expected = encoded.split(SEPARATOR) if encoded else []
            result = subprocess.run([self.shell, shell_path(script)], cwd=repo, env=env,
                                    capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((base / "output with spaces/kotlin/org/weviar/core/weviar_core.kt").is_file())
            flags = (logs / "build.encoded").read_text(encoding="utf-8").split(SEPARATOR)
            remaps = [f"--remap-path-prefix={shell_path(path)}=/weviar/{name}"
                      for path, name in ((repo, "source"), (cargo_home, "cargo"), (target, "target"))]
            self.assertEqual(flags, expected + remaps)
            self.assertEqual((logs / "run.encoded").read_text(encoding="utf-8"), encoded or "")
            self.assertEqual((logs / "run.present").read_text(), "" if encoded is None else "x")
            self.assertEqual((logs / "run.plain").read_text(encoding="utf-8"), plain)

    def test_relative_outputs_and_caches_resolve_before_changing_directory(self):
        for out, target in [(True, False), (False, True), (True, True)]:
            with self.subTest(out=out, target=target):
                self.check_flags("", None, relative_out=out, relative_target=target)

    def test_plain_flags_and_paths_with_spaces(self):
        self.check_flags("--cfg existing\n-C\topt-level=1", None)

    def test_encoded_flags_keep_spaces_and_take_precedence(self):
        self.check_flags("--cfg ignored", '--cfg' + SEPARATOR + 'tag="with space"')

    def test_explicit_empty_encoded_flags_still_override_plain(self):
        self.check_flags("--cfg ignored", "")


if __name__ == "__main__":
    unittest.main()
