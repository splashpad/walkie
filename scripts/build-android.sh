#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

: "${ANDROID_HOME:?Set ANDROID_HOME to an Android SDK installation}"
: "${ANDROID_NDK_HOME:=$ANDROID_HOME/ndk/30.0.16248370}"
case "$(uname -s)" in
  Linux) ndk_host=linux-x86_64 ;;
  Darwin) ndk_host=darwin-x86_64 ;;
  *) echo "Unsupported NDK host" >&2; exit 1 ;;
esac
toolchain="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$ndk_host/bin"
export WALKIE_ANDROID_ABI="${WALKIE_ANDROID_ABI:-arm64-v8a}"
case "$WALKIE_ANDROID_ABI" in
  arm64-v8a) rust_target=aarch64-linux-android; output_arch=arm64 ;;
  x86_64) rust_target=x86_64-linux-android; output_arch=x86_64 ;;
  *) echo "Unsupported Android ABI: $WALKIE_ANDROID_ABI" >&2; exit 1 ;;
esac
target_env="${rust_target//-/_}"
export "CARGO_TARGET_$(echo "$target_env" | tr '[:lower:]' '[:upper:]')_LINKER=$toolchain/${rust_target}26-clang"
export "CC_${target_env}=$toolchain/${rust_target}26-clang"
export "AR_${target_env}=$toolchain/llvm-ar"
export "CXX_${target_env}=$toolchain/${rust_target}26-clang++"
export ANDROID_NDK_HOME

# A persistent /root/.android Docker volume keeps debug updates installable
# without uninstalling the previous build (and losing its session).
features=()
artifact_suffix=""
if [[ "${WALKIE_P2P_POC:-0}" == "1" ]]; then
    features=(--features p2p-poc)
    artifact_suffix="-p2p"
fi
cargo build --locked --release --lib -p walkie-client --target "$rust_target" "${features[@]}"
mkdir -p "android/jniLibs/$WALKIE_ANDROID_ABI" artifacts
cp "${CARGO_TARGET_DIR:-target}/$rust_target/release/libwalkie.so" "android/jniLibs/$WALKIE_ANDROID_ABI/"
(cd android && bash ./gradlew --no-daemon assembleDebug)
cp android/app/build/outputs/apk/debug/app-debug.apk "artifacts/walkie-$output_arch$artifact_suffix-debug.apk"
echo "APK: artifacts/walkie-$output_arch$artifact_suffix-debug.apk"
