# Android builds

Walkie uses a Rust/Slint native library and a small Android Gradle wrapper. The
initial APK targets ARM64 Android devices with Android 8 or newer.

Build with Docker on an x86-64 Linux machine:

```sh
docker build -t walkie-android -f scripts/Dockerfile.android .
docker run --rm \
  -v "$PWD:/workspace" \
  -v walkie-cargo:/usr/local/cargo/registry \
  -v walkie-gradle:/root/.gradle \
  -v walkie-debug-signing:/root/.android \
  walkie-android
```

Android 1.3.2 (code 13) uses the existing `io.splashpad.walkie` package.
It targets SDK 35, compiles against SDK 36 and supports API 26 and later.
The microphone foreground service and notification controls use framework APIs.
Voice uses end-to-end encrypted peer QUIC with IPv4/IPv6 and automatic fallback
through the authenticated `/iroh/` gateway. Check that
`cargo tree --locked -p walkie-client --target aarch64-linux-android -e features` excludes `walkie-relay` and the iroh relay server feature.
Host tests need Python 3.11+ for isolated signaling and V3 relay tests.
Build the separate gateway image with
`docker build -t walkie-server:test -f Dockerfile.server .`.
See [server setup](server.md) for relay configuration and metadata visibility.

Output: `artifacts/walkie-arm64-debug.apk`. Preserve the `walkie-debug-signing`
volume so test updates retain the same signature. The keystore is never committed.
For isolated verification, omit the signing volume and let Docker discard
the container-local debug keystore. Do not use that APK for upgrade testing.
CI provides downloadable APK artifacts, not production-signed releases; ephemeral
CI signing keys can require uninstalling an earlier CI APK before installation.

For a local SDK/NDK installation, install Rust 1.95, the `aarch64-linux-android`
Rust target, Java 17, SDK platform 36, build-tools 36.0.0, and NDK 30.0.16248370.
Set `ANDROID_HOME`, then run `bash scripts/build-android.sh`.

Checks:

```sh
python3 -m unittest discover -s server -p 'test_*.py'
cargo test --locked --workspace
cargo fmt --check
```

## Headless emulator validation

On x86-64 Linux with `/dev/kvm`, build `scripts/Dockerfile.emulator` as
`walkie-emulator`. Run the build with `-e WALKIE_ANDROID_ABI=x86_64` using this
image for an emulator-compatible APK. This does not change the ARM64 release
artifact. Launch the emulator container with `--device /dev/kvm` and run
`/opt/android-sdk/emulator/emulator -avd walkie-test -no-window -no-audio
-no-boot-anim -gpu swiftshader_indirect -no-snapshot`. Install the x86_64 APK
with `adb install -r artifacts/walkie-x86_64-debug.apk` and launch
`io.splashpad.walkie` via adb.

## Build and deployment separation

Run builds, tests and emulators on a development machine. Deploy built images to
your runtime host; keep SDKs, test fixtures and signing credentials out of the
production service. The commands above produce debug APKs for development, not
a signed store release. See the [release checklist](releasing.md).

CI builds one APK on every PR and uploads it with a SHA-256 manifest. Download
`walkie-arm64-debug` from the **Android APK** workflow on the PR's exact commit.
These are debug-signed artifacts, not store releases. See [voice acceptance](voice.md).
