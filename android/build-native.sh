#!/usr/bin/env sh
set -eu

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
manifest="$repo_dir/crates/weviar-core/Cargo.toml"
ndk_dir=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
if [ -z "$ndk_dir" ]; then
    echo 'Set ANDROID_NDK_HOME to an installed Linux Android NDK.' >&2
    exit 2
fi
ndk_dir=$(CDPATH= cd -- "$ndk_dir" && pwd -P)
compiler_dir="$ndk_dir/toolchains/llvm/prebuilt/linux-x86_64/bin"
abi=${WEVIAR_ANDROID_ABI:-x86_64}
case "$abi" in
    x86_64)
        target=x86_64-linux-android
        compiler="$compiler_dir/x86_64-linux-android30-clang"
        export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$compiler"
        export CC_x86_64_linux_android="$compiler"
        export AR_x86_64_linux_android="$compiler_dir/llvm-ar"
        ;;
    arm64-v8a)
        target=aarch64-linux-android
        compiler="$compiler_dir/aarch64-linux-android30-clang"
        export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$compiler"
        export CC_aarch64_linux_android="$compiler"
        export AR_aarch64_linux_android="$compiler_dir/llvm-ar"
        ;;
    *) echo 'WEVIAR_ANDROID_ABI must be x86_64 or arm64-v8a.' >&2; exit 2 ;;
esac
if [ ! -x "$compiler" ]; then
    echo "The selected NDK lacks the Linux $abi API 30 compiler." >&2
    exit 2
fi

cargo_bin=${CARGO:-cargo}
case "$cargo_bin" in
    /*) ;;
    */*) cargo_bin="$(pwd -P)/$cargo_bin" ;;
esac
profile=${WEVIAR_ANDROID_PROFILE:-release}
case "$profile" in
    release) artifact_profile=release ;;
    dev) artifact_profile=debug ;;
    *) echo 'WEVIAR_ANDROID_PROFILE must be release or dev.' >&2; exit 2 ;;
esac
output_dir=${WEVIAR_ANDROID_OUT:-"$repo_dir/android/app/build/generated/weviarCore"}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$repo_dir/android/build/cargo"}
# Keep private source/cache directories out of Rust panic locations in the APK.
# Encoded flags preserve a remap path containing spaces as one rustc argument.
cargo_home=${CARGO_HOME:-"$HOME/.cargo"}
mkdir -p "$cargo_home" "$CARGO_TARGET_DIR" "$output_dir"
cargo_home=$(CDPATH= cd -- "$cargo_home" && pwd -P)
cargo_target_dir=$(CDPATH= cd -- "$CARGO_TARGET_DIR" && pwd -P)
output_dir=$(CDPATH= cd -- "$output_dir" && pwd -P)
export CARGO_HOME="$cargo_home" CARGO_TARGET_DIR="$cargo_target_dir"
flag_separator=$(printf '\037')
if [ "${CARGO_ENCODED_RUSTFLAGS+x}" = x ]; then
    native_rustflags=$CARGO_ENCODED_RUSTFLAGS
else
    native_rustflags=$(
        # Cargo splits RUSTFLAGS on whitespace; do not expand wildcard tokens.
        set -f
        separator=
        for flag in ${RUSTFLAGS-}; do
            printf '%s%s' "$separator" "$flag"
            separator=$flag_separator
        done
    )
fi
if [ -n "$native_rustflags" ]; then
    native_rustflags="${native_rustflags}${flag_separator}"
fi
native_rustflags="${native_rustflags}--remap-path-prefix=$repo_dir=/weviar/source${flag_separator}--remap-path-prefix=$cargo_home=/weviar/cargo${flag_separator}--remap-path-prefix=$cargo_target_dir=/weviar/target"
# Scope these flags to the target build; host bindgen keeps the caller's flags.
# UniFFI 0.31 reads ELF's regular symbol table to generate the Kotlin API.
CARGO_ENCODED_RUSTFLAGS="$native_rustflags" CARGO_PROFILE_RELEASE_STRIP=debuginfo "$cargo_bin" build --locked --manifest-path "$manifest" --features ffi \
    --profile "$profile" --target "$target"
library="$CARGO_TARGET_DIR/$target/$artifact_profile/libweviar_core.so"
mkdir -p "$output_dir/kotlin" "$output_dir/jniLibs/$abi"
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
cp "$library" "$output_dir/jniLibs/$abi/libweviar_core.so"
echo "Android native artifacts: $output_dir"
