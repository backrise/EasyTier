#!/usr/bin/env bash
#
# Builds the standalone Android `easytier-sshd` executable so it can be pushed
# to a device and started without root, without VpnService and without a
# service manager:
#
#   ./script/build-android-sshd.sh
#   adb push target/android-sshd/arm64-v8a/easytier-sshd /data/local/tmp/
#   adb shell chmod 755 /data/local/tmp/easytier-sshd
#   adb shell /data/local/tmp/easytier-sshd --network-name mynet --ssh-password secret
#
# The node runs TUN-less (`no_tun` + `use_smoltcp` are forced by the binary), so
# it needs no VpnService permission; the virtual network lives entirely inside
# the process.

set -Eeuo pipefail

readonly script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
readonly repository_root=$(cd -- "${script_dir}/.." && pwd)
cd "$repository_root"

readonly abi="${1:-arm64-v8a}"

case "$abi" in
    arm64-v8a) rust_target=aarch64-linux-android ;;
    armeabi-v7a) rust_target=armv7-linux-androideabi ;;
    x86_64) rust_target=x86_64-linux-android ;;
    *)
        echo "unsupported Android ABI: ${abi} (use arm64-v8a, armeabi-v7a or x86_64)" >&2
        exit 1
        ;;
esac

readonly cargo_cmd=(cargo +stable)

if ! "${cargo_cmd[@]}" --version >/dev/null; then
    echo "stable Rust toolchain with cargo is required" >&2
    exit 1
fi

# The NDK provides the linker and the C toolchain the cross build needs. Accept
# the same variables the Android build system exports.
ndk_root="${ANDROID_NDK_ROOT:-${ANDROID_NDK_HOME:-${NDK_HOME:-}}}"
if [[ -z "$ndk_root" ]]; then
    for candidate in \
        "${ANDROID_HOME:-}/ndk/"* \
        "${ANDROID_SDK_ROOT:-}/ndk/"* \
        "$HOME/Android/Sdk/ndk/"* \
        "$HOME/Library/Android/sdk/ndk/"*; do
        [[ -d "$candidate" ]] && ndk_root="$candidate"
    done
fi
if [[ -z "$ndk_root" || ! -d "$ndk_root" ]]; then
    echo "Android NDK not found; set ANDROID_NDK_HOME (or ANDROID_HOME)" >&2
    exit 1
fi

readonly api_level=24
readonly host_tag_os=$(uname -s)
case "$host_tag_os" in
    Linux) ndk_host=linux-x86_64 ;;
    Darwin) ndk_host=darwin-x86_64 ;;
    MINGW* | MSYS* | CYGWIN*) ndk_host=windows-x86_64 ;;
    *)
        echo "unsupported build host: ${host_tag_os}" >&2
        exit 1
        ;;
esac
readonly toolchain="${ndk_root}/toolchains/llvm/prebuilt/${ndk_host}"
if [[ ! -d "$toolchain" ]]; then
    echo "NDK toolchain not found at ${toolchain}" >&2
    exit 1
fi

exe_suffix=""
ar_suffix=""
if [[ "$ndk_host" == windows-x86_64 ]]; then
    exe_suffix=".cmd"
    ar_suffix=".exe"
fi

case "$rust_target" in
    aarch64-linux-android) clang_prefix=aarch64-linux-android ;;
    armv7-linux-androideabi) clang_prefix=armv7a-linux-androideabi ;;
    x86_64-linux-android) clang_prefix=x86_64-linux-android ;;
esac
readonly clang="${toolchain}/bin/${clang_prefix}${api_level}-clang${exe_suffix}"

if ! rustup target list --toolchain stable --installed | grep -qx "$rust_target"; then
    echo "installing Rust target ${rust_target}"
    rustup target add --toolchain stable "$rust_target"
fi

export PATH="${toolchain}/bin:${PATH}"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$clang"
export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER="$clang"
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$clang"
export CC_aarch64_linux_android="$clang"
export CC_armv7_linux_androideabi="$clang"
export CC_x86_64_linux_android="$clang"
export AR_aarch64_linux_android="llvm-ar${ar_suffix}"
export AR_armv7_linux_androideabi="llvm-ar${ar_suffix}"
export AR_x86_64_linux_android="llvm-ar${ar_suffix}"

# `sshd` already enables `internal-service` (the virtual TCP stack the SSH
# listener lives on) and the crypto backend. Nothing else is needed: this
# binary is a plain node, not the desktop app.
readonly features="sshd"

echo "building easytier-sshd for ${abi} (${rust_target}, API ${api_level})"
"${cargo_cmd[@]}" build \
    -p easytier \
    --release \
    --no-default-features \
    --features "$features" \
    --target "$rust_target" \
    --bin easytier-sshd

readonly source_binary="target/${rust_target}/release/easytier-sshd"
readonly output_dir="target/android-sshd/${abi}"
mkdir -p "$output_dir"
cp "$source_binary" "${output_dir}/easytier-sshd"

echo
echo "built: ${output_dir}/easytier-sshd"
ls -lh "${output_dir}/easytier-sshd"
echo
echo "push it to a device with:"
echo "  adb push ${output_dir}/easytier-sshd /data/local/tmp/"
echo "  adb shell chmod 755 /data/local/tmp/easytier-sshd"
echo "  adb shell /data/local/tmp/easytier-sshd --network-name mynet --ssh-password secret"
