#!/usr/bin/env sh
set -eu

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
manifest="$repo_dir/crates/weviar-core/Cargo.toml"
ndk_dir=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
if [ -z "$ndk_dir" ]; then
    echo 'Set ANDROID_NDK_HOME to an installed Linux Android NDK.' >&2
    exit 2
fi
compiler_dir="$ndk_dir/toolchains/llvm/prebuilt/linux-x86_64/bin"
if [ ! -x "$compiler_dir/x86_64-linux-android30-clang" ]; then
    echo 'The selected NDK lacks the Linux x86_64 API 30 compiler.' >&2
    exit 2
fi

cargo_bin=${CARGO:-cargo}
profile=${WEVIAR_ANDROID_PROFILE:-release}
case "$profile" in
    release) artifact_profile=release ;;
    dev) artifact_profile=debug ;;
    *) echo 'WEVIAR_ANDROID_PROFILE must be release or dev.' >&2; exit 2 ;;
esac
output_dir=${WEVIAR_ANDROID_OUT:-"$repo_dir/android/app/build/generated/weviarCore"}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$repo_dir/android/build/cargo"}
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$compiler_dir/x86_64-linux-android30-clang"
export CC_x86_64_linux_android="$compiler_dir/x86_64-linux-android30-clang"
export AR_x86_64_linux_android="$compiler_dir/llvm-ar"

# UniFFI 0.31 reads ELF's regular symbol table to generate the Kotlin API.
CARGO_PROFILE_RELEASE_STRIP=debuginfo "$cargo_bin" build --locked --manifest-path "$manifest" --features ffi \
    --profile "$profile" --target x86_64-linux-android
library="$CARGO_TARGET_DIR/x86_64-linux-android/$artifact_profile/libweviar_core.so"
mkdir -p "$output_dir/kotlin" "$output_dir/jniLibs/x86_64"
bindings_file="$output_dir/kotlin/org/weviar/core/weviar_core.kt"
rm -f "$bindings_file"
(
    cd "$repo_dir/crates/weviar-core"
    "$cargo_bin" run --locked --manifest-path "$manifest" --features bindings \
        --bin weviar-bindgen -- generate --library "$library" --language kotlin \
        --config "$repo_dir/crates/weviar-core/uniffi.toml" --out-dir "$output_dir/kotlin"
)
if [ ! -s "$bindings_file" ]; then
    echo 'UniFFI produced no Kotlin bindings.' >&2
    exit 1
fi
cp "$library" "$output_dir/jniLibs/x86_64/libweviar_core.so"
echo "Android native artifacts: $output_dir"
