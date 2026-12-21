# Release checklist

Version metadata is preparation, not a published release. Tag and publish only
after verifying the exact distributable and its upgrade path.

## Build and acceptance

- Set Android `versionName` and increase `versionCode`; keep the application ID
  stable. Internal Rust crate versions are independent of the Android version.
- Run the server and workspace tests from [build instructions](build.md).
- Complete the [Android and dashboard checklist](testing.md), including two
  physical phones for microphone/playback, backgrounding and reconnect behavior.
- Inspect the distributable APK's package, version, debuggable flag and signing
  certificate. Preserve signer continuity for in-place updates without data loss.
  The current build script and CI produce **debug APKs**, not release-signed APKs.
- Back up the server database with SQLite's backup API and validate the upgrade
  using an isolated copy before deploying. Do not commit databases or backups.
- Record exact artifacts, checksums, test results and any remaining limitations
  in the release notes. Do not infer passing tests from older builds.

## Before making a repository public

- Review tracked files, screenshots, Git history, tags, release notes and attached
  artifacts for private hostnames, personal data, credentials and local paths.
  Removing a value from the current tree does not remove previous versions.
- Decide whether to sanitize existing history or publish a clean source snapshot.
  History rewriting and deleting historical releases are separate, explicit actions.
- Rotate any credentials found in history; deleting them is not revocation.
- Verify the license, build instructions and example configuration are sufficient
  for an independent operator. Keep deployment-specific notes outside the repo.
- Change visibility and publish the release only after this review is complete.

## Documented limitations

Version 1.3.2 (code 13) keeps joined rooms active in the background through
a microphone foreground service. The four-session room limit is unchanged.
Run the [background voice checks](testing.md#background-voice-on-physical-devices)
on the exact APK, including lockscreen privacy, task removal and recovery.
Verify direct IPv4/IPv6 paths and forced fallback via the authenticated
`/iroh/` WebSocket. Audio remains end-to-end encrypted between QUIC peers.
The server assigns identities and the relay sees traffic metadata. Verify
1.3.0 coexistence, Wi-Fi to cellular handoff, revocation, lease expiry and
reconnect during a sustained call. Confirm the existing data volume is writable
by UID 1000 before upgrading. Physical microphone, playback, background
persistence, notification, routing and battery tests remain pending.
See [voice acceptance](voice.md).
