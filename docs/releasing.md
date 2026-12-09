# Release checklist

> **P2P default:** normal client/APK builds now use direct peer voice; see
> [P2P architecture and acceptance](p2p-poc.md). Relay grants, relay-specific
> audience limits and five-minute relay revocation windows below apply only to
> explicitly selected legacy builds. Phone and cross-network acceptance is pending.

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

Voice is foreground-only and transport-encrypted, not end-to-end encrypted against
the relay operator. Revocation blocks new grants immediately, while existing voice
grants can last up to five minutes. The current participant display can omit a
revoked member during that window; it is not a guarantee of the complete audience.
The 32-peer receive limit is not partitioned by member, so one member's multiple
sessions can consume that capacity. See [architecture](architecture.md) and
[voice transport](voice.md) for other behavior and limits.
