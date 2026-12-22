# Testing checklist

Use a private network / VPN and a self-hosted server with trusted HTTPS. Run tests against isolated data on a development machine, not a live family server.

## Android smoke test

1. Install the ARM64 APK. Keep the VPN connected if using the private
   server. The server field is editable; no account or server secret is baked
   into the APK.
2. Enter a nickname and a single-use invitation. An invalid/used invitation must
   fail, not silently create an account. The owner may use their admin token in
   the invite field for parent management.
3. Send text in general and gaming; check it from a second account/device. Rapid
   taps must not duplicate the message. Force-stop/reopen and verify the account
   and cached messages return.
4. Disconnect the network. Sending must retain the draft and show failure. The
   same pending message retains its idempotency key through retries/restarts.
   Restore unsent recovers its original text; Discard retry drops the retry, not
   a message that may already have reached the server.
5. Join voice; grant microphone permission when prompted, then join again.
   Microphone must start muted. Turn it on and confirm a second participant can
   hear you; check both directions with headphones.
6. Switch apps and lock the phone. Confirm playback continues and the current
   mic setting persists. Leave from the notification and rejoin muted.
7. Parent: create an invite, use it once, and remove a disposable member. That
   member must lose API access. Peer voice must disconnect on the next failed membership poll; other peers
   must remove it from their rosters. Test active audio, not just the UI.
8. Sign out, force-stop/reopen, and verify the app stays signed out.

## Background voice on physical devices

Use two controlled accounts on separate phones with headphones. Record Android
version, device, network, permissions and battery settings. Cover API 26–30,
31–32 and 33+ where available, including a device running Android 15 or later.
Verify actual audio with the other participant throughout.

- **Permissions and startup.** On a fresh install, deny microphone access and
  confirm no recording, room or service starts. Grant it and rejoin muted.
  On Android 13+, verify microphone permission is requested on first join and
  notification permission is requested once separately after service start.
  Denying notifications must
  neither cancel the join nor repeat the prompt. Granting them during a call
  should expose current controls. Test a join delayed until after Home, failed
  or delayed promotion beyond five seconds, cancellation during startup and
  unavailable audio hardware. Check distinct errors and no orphan service.
- **Background and lock.** Repeat muted and live. Press Home, open a game that
  takes audio focus, lock for several minutes and return through the notification.
  Check uninterrupted listening, expected transmission, a single task and room,
  current mic label, participants and speaking indicators. Repeat after rotation
  and rapid app switches. Check idle battery use and a 30-minute call separately.
- **Privacy and controls.** With private content hidden, confirm the secure
  lockscreen shows generic text without the room name. On API 31+, verify
  locked Unmute requires authentication. Use Mute, Unmute and Leave while
  backgrounded. Repeat the same action twice and replay old actions after
  rejoining. Check the mic indicator, peer audio, current notification and UI.
  Rename the room remotely and verify its new title without a reconnect.
- **Audio changes.** Connect and remove wired, USB and Bluetooth headsets.
  Check fallback to speaker and release of Walkie's routing after leaving.
  Interrupt capture with a phone call or system mic restriction. On API 29+
  verify system silencing is reported separately and preserves mute. Force
  recording or playback failure and confirm teardown and a fresh muted join.
- **Network and authorization.** Switch Wi-Fi to cellular and back while locked.
  Interrupt signaling briefly and confirm media suspends until a fresh roster.
  Suspend beyond the 30-second lease and verify no stale media on wake or
  automatic rejoin. Revoke the member or archive the active room remotely.
  Also archive it locally as a parent and verify immediate capture shutdown.
- **Teardown and recovery.** Test Leave during a slow state request, channel
  switch, sign-out including a credential write failure, swipe from Recents,
  Activity destruction, service loss and process death. Verify recording,
  playback, notification, foreground service and CPU/Wi-Fi locks disappear.
  Inspect `adb shell dumpsys activity services io.splashpad.walkie`,
  `adb shell dumpsys audio`, `adb shell dumpsys power` and `adb shell dumpsys wifi`.
  Reopen and rejoin. Check for stale frames, late UI or credential changes,
  duplicate rooms, crashes and main-thread stalls. A cold notification action
  must never recreate a call.

## Current limits

- Server-managed text and voice channels; all approved members share active channels.
- Latest 100 messages cached; no history pagination, reactions, attachments,
  push notifications, video or screen sharing yet.
- Member count means registered members, not currently-online presence.
- Native PCM voice uses more bandwidth than Opus (about256kbps per active speaker
  before overhead). Device acoustic echo cancellation is attempted when available;
  headphones are preferred until real-device audio is validated.
- Membership refresh preserves the connection and microphone state.
- Text and media are transport encrypted, not end-to-end encrypted against the
  server operator. These checks are not a security certification.

## Verification layers

Server integration tests use real HTTP and persistent SQLite. Rust tests cover
direct QUIC pairing, peer identity/room rejection, mute, expiry, cancellation,
concurrent mesh and frame handling. The three-client probe tests authenticated
HTTP discovery plus actual direct media. These are not a substitute for Android
launch and physical microphone/speaker validation.
APK handoff notes must distinguish emulator tests from physical-phone audio tests.

## Keyboard and small-screen layout

- Use an emulator/device with a real software keyboard (ATD images may omit one).
- Focus the chat composer, type a draft, and confirm the complete field and Send
  button stay above the keyboard. Dismiss/reopen it and verify the draft remains.
- Test each onboarding field and the parent member-ID field; the forms must scroll
  to keep the focused input reachable on a short screen and in landscape.
- Swipe the channel strip to both ends. Check full top/bottom rounded corners and
  no vertical drift or scrollbar gutter.

### Keyboard implementation

The client pins Slint 1.19.1. Older versions have known Android input/inset
issues: [upstream issue 11810](https://github.com/slint-ui/slint/issues/11810)
and [caret visibility fix 14707](https://github.com/slint-ui/slint/pull/14707).
The 1.19.1 Android backend also dispatches insets outside keyboard animations and
attaches its animation callback to the input view, not the decor root (which can
prevent IME rendering on some Android variants).

The root Flickable gives every input a scrollable ancestor for Slint's automatic
focus/caret visibility handling. Keyboard geometry also reduces the main layout's
height so the chat composer stays above the keyboard without moving the header in
the normal case. Sign-in and parent forms have their own scroll areas. See the
[Slint mobile layout guidance](https://docs.slint.dev/latest/docs/slint/guide/platforms/mobile/general/).

## Channels and participant UI

- Create, rename, reorder, archive and restore text/voice channels in the dashboard.
  Confirm clients update, history is retained, and selection falls back when needed.
- Confirm the channel strip swipes horizontally without a visible scrollbar.
- Join a custom voice room with two controlled accounts. Check initials, names,
  initial mute state, speaking indicators, departure and reconnect behavior.
- Archive an active voice room; confirm capture stops and the selection changes.
- Verify browser login/logout, cookie flags, Origin/CSRF rejection, invitation
  expiry, session expiry and request throttling using the automated server tests.
- Use synthetic names/messages and example hostnames in documentation captures.

Record the commit, commands and observed results for each release. Distinguish
source checks, emulator checks and physical-device acceptance; an older test run
is not evidence that a new APK passed. See the [release checklist](releasing.md).
