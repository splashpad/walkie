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

Voice is foreground-only, direct peer QUIC with server-trusted identity discovery.
Four sessions per room; PCM rather than Opus. Roster polling is every two seconds
with a four-second HTTP timeout; the first failure tears down media. Crashed
presence expires after 30 seconds. No media fallback exists. General NAT traversal
and real-phone microphone/playback, lifecycle, and battery acceptance remain
pending. See [voice architecture and acceptance](voice.md).
