use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

slint::include_modules!();
mod admin;
mod participants;
type RoomState = Arc<Mutex<participants::Participants>>;
#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
use android as platform;

#[cfg(not(target_os = "android"))]
mod platform {
    use super::*;
    pub fn start_audio(_: u64, _: u64, _: &str) -> AudioStartStatus {
        AudioStartStatus::from_code(4)
    }
    pub fn stop_audio(_: u64, _: u64) {}
    pub fn cancel_voice(_: u64) {}
    pub fn shutdown_voice(_: u64) {}
    pub fn prepare_voice(_: &WorkerUi, _: u64, _: u64, _: &str, _: Arc<AtomicBool>) -> bool {
        true
    }
    pub fn install_voice(_: u64, _: u64, _: walkie_voice::VoiceHandle) -> bool {
        false
    }
    pub fn voice_status(_: u64, _: &walkie_voice::VoiceStatus) {}
    pub fn play_pcm(_: u64, _: String, _: Vec<i16>) {}
    pub fn update_voice_room_name(_: u64, _: u64, _: &str) {}
    pub fn set_mic_muted(_: u64, _: bool) -> Option<(u64, bool)> {
        None
    }
    pub fn copy_to_clipboard(_: u64, text: &str) -> bool {
        !text.is_empty()
    }
}

static VOICE_LIFECYCLE: OnceLock<walkie_voice::p2p_room::RoomLifecycle> = OnceLock::new();
static NEXT_LIFETIME_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_VOICE_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static FOREGROUND: AtomicBool = AtomicBool::new(!cfg!(target_os = "android"));

fn next_voice_session_id() -> u64 {
    NEXT_VOICE_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}
fn is_foreground() -> bool {
    FOREGROUND.load(Ordering::Relaxed)
}

#[derive(Clone)]
struct Lifetime {
    id: u64,
    shutdown_flag: Arc<AtomicBool>,
    // Odd generations own one pending or installed join. Even means idle.
    join_generation: Arc<AtomicU64>,
}
impl Lifetime {
    fn new() -> Self {
        Self {
            id: NEXT_LIFETIME_ID.fetch_add(1, Ordering::Relaxed),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            join_generation: Arc::default(),
        }
    }
    fn stopped(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }
    fn stop(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.cancel_join();
    }
    fn request_join(&self) -> Option<u64> {
        if self.stopped() {
            return None;
        }
        self.join_generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n % 2 == 0).then_some(n + 1)
            })
            .ok()
            .map(|n| n + 1)
    }
    fn cancel_join(&self) {
        self.join_generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n + 2 - n % 2))
            .unwrap();
    }
    fn finish_join(&self, generation: u64) {
        let _ = self.join_generation.compare_exchange(
            generation,
            generation + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    fn owns_join(&self, generation: u64) -> bool {
        !self.stopped()
            && generation % 2 == 1
            && self.join_generation.load(Ordering::Acquire) == generation
    }
    fn can_join(&self, generation: u64, requested: &str, current: &str) -> bool {
        requested == current && self.owns_join(generation)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AudioStartStatus {
    Ok,
    PermissionRequested,
    PermissionDeniedPermanently,
    NotForeground,
    FgsDenied,
    AudioFailed,
    Cancelled,
}
impl AudioStartStatus {
    fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::PermissionRequested,
            2 => Self::NotForeground,
            3 => Self::FgsDenied,
            5 => Self::Cancelled,
            6 => Self::PermissionDeniedPermanently,
            _ => Self::AudioFailed,
        }
    }
    fn error(self) -> Option<&'static str> {
        Some(match self {
            Self::Ok => return None,
            Self::PermissionRequested => "Allow microphone access, then tap Join voice again.",
            Self::PermissionDeniedPermanently => "Microphone access is disabled. Enable Microphone for Walkie in Android Settings, then tap Join voice again.",
            Self::NotForeground => "Open Walkie and tap Join voice again.",
            Self::FgsDenied => {
                "Android couldn't start the voice service. Reopen Walkie and try again."
            }
            Self::AudioFailed => {
                "Couldn't start the microphone or speaker. Check your audio devices and try again."
            }
            Self::Cancelled => "Voice join cancelled.",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub status: Option<u16>,
    pub message: String,
}

impl ApiError {
    pub(crate) fn client(message: impl Into<String>) -> Self {
        Self {
            status: None,
            message: message.into(),
        }
    }

    pub(crate) fn with_status(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            message: message.into(),
        }
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::with_status(403, message)
    }

    pub(crate) fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }

    pub(crate) fn is_forbidden(&self) -> bool {
        self.status == Some(403)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Session {
    pub server: String,
    pub token: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    id: String,
    channel: String,
    body: String,
    #[serde(default)]
    owner: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Member {
    pub id: String,
    pub name: String,
    pub role: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Message {
    pub id: i64,
    pub channel_id: String,
    pub member_id: String,
    pub name: String,
    pub body: String,
    pub created_at: u64,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Channel {
    pub id: String,
    pub name: String,
    pub kind: String,
}
fn reconcile_channel(channels: &[Channel], current: &mut String) {
    if !channels.iter().any(|c| c.id == *current) {
        *current = channels.first().map(|c| c.id.clone()).unwrap_or_default();
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct State {
    #[serde(rename = "self")]
    pub me: Member,
    pub members: Vec<Member>,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub owner: String,
}

// Deterministic non-secret account tag binding persisted cache/outbox files
// to the owning session without storing raw bearer tokens in those files.
fn account_owner(session: &Session) -> String {
    if session.token.is_empty() {
        return String::new();
    }
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for byte in session
        .server
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(session.token.as_bytes())
    {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

fn load_account_state(session: &Session, path: &PathBuf) -> State {
    let expected = account_owner(session);
    if expected.is_empty() {
        return State::default();
    }
    let cached: State = load(path);
    if cached.owner == expected {
        cached
    } else {
        State::default()
    }
}

fn inspect_pending(path: &PathBuf) -> Result<Option<Pending>, String> {
    let _guard = FILE_IO.lock().unwrap();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Could not inspect existing unsent draft.".to_owned()),
    };
    match serde_json::from_slice::<Option<Pending>>(&bytes) {
        Ok(None) => return Ok(None),
        Ok(Some(pending)) if !pending.owner.is_empty() => return Ok(Some(pending)),
        Ok(Some(_)) | Err(_) => {}
    }
    let quarantine = path.with_file_name(format!("outgoing.legacy.{}.json", uuid::Uuid::new_v4()));
    std::fs::rename(path, &quarantine)
        .map(|_| None)
        .map_err(|_| "Could not preserve previous unsent draft.".to_owned())
}

fn load_account_pending(session: &Session, path: &PathBuf) -> Result<Option<Pending>, String> {
    let expected = account_owner(session);
    Ok(inspect_pending(path)?.filter(|draft| draft.owner == expected))
}

#[derive(Default)]
struct MicPress(std::cell::Cell<Option<(u64, bool)>>);

impl MicPress {
    fn begin(&self, session: u64, displayed_on: bool) {
        self.0.set(Some((session, displayed_on)));
    }

    fn finish(&self, session: u64) -> Option<bool> {
        self.0
            .take()
            .filter(|(sid, _)| *sid == session)
            .map(|(_, mute)| mute)
    }
}

enum Command {
    Join(u64, String, String, String),
    ParentSignIn(u64, String, String),
    Send(String, String),
    Channel(String),
    Logout(u64),
    LoadAdminState,
    Invite,
    RevokeInvite(String),
    CreateChannel(String, String),
    UpdateChannel(String, String, String),
    SetChannelArchived(String, bool),
    Revoke(String),
    DeleteMessage(String),
    FilterAdminMessages(String),
    JoinVoice {
        join_gen: u64,
        channel_id: String,
    },
    RestorePending,
    DiscardPending,
    VoiceEvent(u64, walkie_voice::VoiceStatus),
    LeaveVoice(u64),
    #[cfg(target_os = "android")]
    AudioLost(u64),
    Shutdown,
}
#[derive(Clone)]
struct WorkerUi {
    window: slint::Weak<AppWindow>,
    lifetime: Lifetime,
}
fn update(ui: &WorkerUi, f: impl FnOnce(AppWindow) + Send + 'static) {
    if ui.lifetime.stopped() {
        return;
    }
    let lifetime = ui.lifetime.clone();
    let _ = ui.window.upgrade_in_event_loop(move |w| {
        if !lifetime.stopped() {
            f(w);
        }
    });
}
const MESSAGE_GROUP_WINDOW_SECS: u64 = 300;

fn format_clock_12h(hour: u8, minute: u8) -> String {
    let (h12, period) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    format!("{h12}:{minute:02} {period}")
}

fn format_utc_time(unix_secs: u64) -> String {
    format!(
        "{:02}:{:02} UTC",
        unix_secs / 3600 % 24,
        unix_secs / 60 % 60
    )
}

#[cfg(unix)]
fn local_hour_minute(unix_secs: u64) -> Option<(u8, u8)> {
    let secs = libc::time_t::try_from(unix_secs).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    let hour = u8::try_from(tm.tm_hour).ok().filter(|&h| h < 24)?;
    let minute = u8::try_from(tm.tm_min).ok().filter(|&m| m < 60)?;
    Some((hour, minute))
}

#[cfg(not(unix))]
fn local_hour_minute(_unix_secs: u64) -> Option<(u8, u8)> {
    None
}

fn format_message_time(unix_secs: u64) -> String {
    match local_hour_minute(unix_secs) {
        Some((hour, minute)) => format_clock_12h(hour, minute),
        None => format_utc_time(unix_secs),
    }
}

fn format_members_label(count: usize) -> String {
    if count == 1 {
        "1 member".into()
    } else {
        format!("{count} members")
    }
}

fn build_member_rows(members: &[Member], my_id: &str) -> Vec<MemberRow> {
    members
        .iter()
        .map(|m| MemberRow {
            id: m.id.clone().into(),
            name: m.name.clone().into(),
            initials: participants::initials(&m.name).into(),
            is_admin: m.role == "admin",
            is_self: m.id == my_id,
        })
        .collect()
}

fn build_chat_messages(messages: &[Message], channel: &str, my_id: &str) -> Vec<ChatMessage> {
    let mut result = Vec::new();
    let mut prev: Option<(&str, u64)> = None;
    for m in messages.iter().filter(|m| m.channel_id == channel) {
        let grouped = prev.is_some_and(|(prev_member, prev_ts)| {
            prev_member == m.member_id
                && m.created_at.saturating_sub(prev_ts) <= MESSAGE_GROUP_WINDOW_SECS
        });
        prev = Some((m.member_id.as_str(), m.created_at));
        result.push(ChatMessage {
            id: m.id.to_string().into(),
            author: m.name.clone().into(),
            initials: participants::initials(&m.name).into(),
            body: m.body.clone().into(),
            time: format_message_time(m.created_at).into(),
            mine: m.member_id == my_id,
            grouped,
        });
    }
    result
}

fn status(ui: &WorkerUi, s: impl Into<String>) {
    let s = s.into();
    update(ui, move |w| w.set_status(s.into()));
}
fn admin_notice(ui: &WorkerUi, s: impl Into<String>, is_error: bool) {
    let s = s.into();
    update(ui, move |w| {
        w.set_admin_status(s.into());
        w.set_admin_status_error(is_error);
    });
}
fn render(ui: &WorkerUi, state: &State, channel: &mut String) {
    reconcile_channel(&state.channels, channel);
    let selected = state
        .channels
        .iter()
        .find(|c| c.id == *channel)
        .cloned()
        .unwrap_or_default();
    let channels: Vec<ChatChannel> = state
        .channels
        .iter()
        .map(|c| ChatChannel {
            id: c.id.clone().into(),
            name: c.name.clone().into(),
            kind: c.kind.clone().into(),
        })
        .collect();
    let me = state.me.clone();
    let is_parent = admin::is_admin(&me);
    let members_label = format_members_label(state.members.len());
    let members = build_member_rows(&state.members, &me.id);
    let messages = build_chat_messages(&state.messages, channel, &me.id);
    update(ui, move |w| {
        w.set_channel(selected.id.into());
        w.set_channel_name(selected.name.into());
        w.set_channel_kind(selected.kind.into());
        w.set_channels(ModelRc::new(VecModel::from(channels)));
        w.set_self_name(me.name.into());
        w.set_is_parent(is_parent);
        if !is_parent {
            w.set_admin_open(false);
        }
        w.set_members(ModelRc::new(VecModel::from(members)));
        w.set_members_label(members_label.into());
        w.set_messages(ModelRc::new(VecModel::from(messages)));
    });
}
fn render_admin(ui: &WorkerUi, admin_state: &admin::AdminState, filter_channel: &mut String) {
    if !filter_channel.is_empty() && !admin_state.channels.iter().any(|c| c.id == *filter_channel) {
        filter_channel.clear();
    }
    let now = admin::current_unix_secs();
    let (active_channels, archived_channels) =
        admin::build_admin_channel_rows(&admin_state.channels);
    let channel_filters = admin::build_admin_channel_filters(&admin_state.channels);
    let (approved_members, revoked_members) = admin::build_admin_member_rows(&admin_state.members);
    let invites = admin::build_admin_invite_rows(&admin_state.invites, now);
    let messages = admin::build_admin_message_rows(
        &admin_state.messages,
        &admin_state.channels,
        filter_channel,
    );
    let active_channel_count = active_channels.len() as i32;
    let approved_member_count = approved_members.len() as i32;
    let available_invite_count = admin::available_invite_count(&admin_state.invites, now) as i32;
    let selected_filter = filter_channel.clone();
    update(ui, move |w| {
        w.set_admin_active_channels(ModelRc::new(VecModel::from(active_channels)));
        w.set_admin_archived_channels(ModelRc::new(VecModel::from(archived_channels)));
        w.set_admin_channel_filters(ModelRc::new(VecModel::from(channel_filters)));
        w.set_admin_approved_members(ModelRc::new(VecModel::from(approved_members)));
        w.set_admin_revoked_members(ModelRc::new(VecModel::from(revoked_members)));
        w.set_admin_invites(ModelRc::new(VecModel::from(invites)));
        w.set_admin_messages(ModelRc::new(VecModel::from(messages)));
        w.set_admin_message_channel(selected_filter.into());
        w.set_admin_active_channel_count(active_channel_count);
        w.set_admin_approved_member_count(approved_member_count);
        w.set_admin_available_invite_count(available_invite_count);
    });
}
pub(crate) fn api(
    client: &reqwest::blocking::Client,
    session: &Session,
    path: &str,
    data: Option<Value>,
) -> Result<Value, ApiError> {
    let url = format!("{}{}", session.server.trim_end_matches('/'), path);
    let mut req = if let Some(data) = data {
        client.post(url).json(&data)
    } else {
        client.get(url)
    };
    if !session.token.is_empty() {
        req = req.bearer_auth(&session.token);
    }
    let response = req
        .send()
        .map_err(|_| ApiError::client("Can't reach your server. Check your connection."))?;
    let code = response.status();
    let body: Value = response.json().map_err(|_| {
        ApiError::with_status(code.as_u16(), "The server sent an unexpected response.")
    })?;
    if !code.is_success() {
        return Err(ApiError::with_status(
            code.as_u16(),
            body["error"]
                .as_str()
                .unwrap_or("Server request failed")
                .to_owned(),
        ));
    }
    Ok(body)
}
fn valid_server(value: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(value.trim()).map_err(|_| "Enter a complete HTTPS server URL.")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("Use an HTTPS server address without a path or login details.".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
// Track enrollment attempts separately from committed credentials and explicit
// sign-outs. A failed retry on a recreated Activity must not discard an older
// in-flight enrollment whose single-use invite the server already consumed,
// while a committed replacement sign-in or explicit sign-out always wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogoutStatus {
    None,
    Pending,
    Failed,
    Committed,
}
struct CredentialState {
    next_op: u64,
    committed_epoch: u64,
    logout_epoch: u64,
    logout_status: LogoutStatus,
    // Retains a consumed-invite session in memory if initial disk save failed,
    // allowing persistence retries without resubmitting a single-use invite.
    pending_persist: Option<(u64, Session)>,
}
static CREDENTIAL_STATE: Mutex<CredentialState> = Mutex::new(CredentialState {
    next_op: 0,
    committed_epoch: 0,
    logout_epoch: 0,
    logout_status: LogoutStatus::None,
    pending_persist: None,
});
fn begin_enrollment() -> u64 {
    let mut state = CREDENTIAL_STATE.lock().unwrap();
    state.next_op += 1;
    state.next_op
}
fn enrollment_valid(op: u64) -> bool {
    let state = CREDENTIAL_STATE.lock().unwrap();
    op > state.logout_epoch && op > state.committed_epoch
}
fn credential_snapshot() -> (u64, LogoutStatus) {
    let state = CREDENTIAL_STATE.lock().unwrap();
    (state.committed_epoch, state.logout_status)
}
fn session_still_active(lifetime: &Lifetime, expected_epoch: u64) -> bool {
    if lifetime.stopped() {
        return false;
    }
    let (epoch, logout_status) = credential_snapshot();
    epoch == expected_epoch && logout_status == LogoutStatus::None
}
fn device_save_pending(epoch: u64) -> bool {
    let state = CREDENTIAL_STATE.lock().unwrap();
    state.logout_status == LogoutStatus::None
        && state
            .pending_persist
            .as_ref()
            .is_some_and(|(op, _)| *op == epoch)
}

fn retry_pending_credential_save(session_path: &PathBuf) -> Option<Result<(), String>> {
    let mut state = CREDENTIAL_STATE.lock().unwrap();
    let (op, pending_session) = state.pending_persist.clone()?;
    if state.committed_epoch != op || state.logout_status != LogoutStatus::None {
        state.pending_persist = None;
        return None;
    }
    match write_state(None, session_path, &pending_session) {
        Ok(()) => {
            // Preserve any account-owned cache/outbox created since enrollment;
            // foreign-owner files are already rejected by load_account_*().
            state.pending_persist = None;
            Some(Ok(()))
        }
        Err(e) => Some(Err(e)),
    }
}
// Read session, committed epoch and logout state atomically so a replacement
// Activity can neither resurrect a pending/failed sign-out nor miss a commit.
fn load_credentials(path: &PathBuf) -> (Session, u64, LogoutStatus) {
    let state = CREDENTIAL_STATE.lock().unwrap();
    if state.logout_status != LogoutStatus::None {
        return (
            Session::default(),
            state.committed_epoch,
            state.logout_status,
        );
    }
    if let Some((op, pending)) = state.pending_persist.as_ref() {
        if *op == state.committed_epoch {
            return (pending.clone(), state.committed_epoch, LogoutStatus::None);
        }
    }
    (load(path), state.committed_epoch, LogoutStatus::None)
}
#[derive(Debug, PartialEq, Eq)]
enum EnrollmentCommit {
    Persisted,
    NeedsPersist(String),
}
fn commit_enrollment(
    op: u64,
    session_path: &PathBuf,
    cache_path: &PathBuf,
    pending_path: &PathBuf,
    session: &Session,
) -> Result<EnrollmentCommit, String> {
    let mut state = CREDENTIAL_STATE.lock().unwrap();
    if op <= state.logout_epoch || op <= state.committed_epoch {
        return Err("Sign-in superseded.".into());
    }
    match write_state(None, session_path, session) {
        Ok(()) => {
            state.committed_epoch = op;
            state.logout_status = LogoutStatus::None;
            state.pending_persist = None;
            // Clear any prior account's cache/outbox atomically with the new credentials.
            let _ = write_state(None, cache_path, &State::default());
            let _ = write_state(None, pending_path, &Option::<Pending>::None);
            Ok(EnrollmentCommit::Persisted)
        }
        Err(e) => {
            // Never clear failed/pending logout protection if an earlier account's
            // credentials could still be sitting on disk.
            if matches!(
                state.logout_status,
                LogoutStatus::Pending | LogoutStatus::Failed
            ) {
                state.logout_status = LogoutStatus::Failed;
                return Err(format!(
                    "Previous session could not be cleared from disk ({e}). Retry sign out first."
                ));
            }
            // Preserve the issued bearer token in memory so persistence can be retried
            // without losing a consumed single-use invitation.
            state.committed_epoch = op;
            state.logout_status = LogoutStatus::None;
            state.pending_persist = Some((op, session.clone()));
            Ok(EnrollmentCommit::NeedsPersist(e))
        }
    }
}
fn begin_logout() -> u64 {
    let mut state = CREDENTIAL_STATE.lock().unwrap();
    state.next_op += 1;
    let op = state.next_op;
    state.logout_epoch = op;
    state.committed_epoch = op;
    state.logout_status = LogoutStatus::Pending;
    state.pending_persist = None;
    op
}
fn commit_logout_durable(
    op: u64,
    session_path: &PathBuf,
    cache_path: &PathBuf,
    pending_path: &PathBuf,
) -> Result<bool, String> {
    let mut state = CREDENTIAL_STATE.lock().unwrap();
    if state.committed_epoch > op {
        return Ok(false);
    }
    if state.logout_epoch == op && state.logout_status == LogoutStatus::Committed {
        return Ok(true);
    }
    if let Err(err) = write_state(None, session_path, &Session::default()) {
        state.logout_status = LogoutStatus::Failed;
        return Err(err);
    }
    state.logout_status = LogoutStatus::Committed;
    let _ = write_state(None, cache_path, &State::default());
    let _ = write_state(None, pending_path, &Option::<Pending>::None);
    Ok(true)
}
#[derive(Debug, PartialEq, Eq)]
enum AccountSaveError {
    StaleSession,
    Io(String),
}
impl AccountSaveError {
    fn into_message(self) -> String {
        match self {
            Self::StaleSession => "Session changed.".into(),
            Self::Io(message) => message,
        }
    }
}
// Fence account-scoped cache and outbox writes against the owning credential
// epoch so an in-flight poll or queued Send cannot repopulate erased files.
fn save_account_data(
    lifetime: &Lifetime,
    expected_epoch: u64,
    path: &PathBuf,
    value: &impl Serialize,
) -> Result<(), AccountSaveError> {
    let state = CREDENTIAL_STATE.lock().unwrap();
    if state.committed_epoch != expected_epoch || state.logout_status != LogoutStatus::None {
        return Err(AccountSaveError::StaleSession);
    }
    write_state(Some(lifetime), path, value).map_err(AccountSaveError::Io)
}
// The credential commit is independent of the Activity. Only subsequent
// UI and cache updates are scoped to the Activity that made the request.
fn complete_enrollment(
    lifetime: &Lifetime,
    op: u64,
    session_path: &PathBuf,
    cache_path: &PathBuf,
    pending_path: &PathBuf,
    session: &Session,
) -> Result<(bool, EnrollmentCommit), ApiError> {
    let commit = commit_enrollment(op, session_path, cache_path, pending_path, session)
        .map_err(ApiError::client)?;
    Ok((!lifetime.stopped(), commit))
}

static FILE_IO: Mutex<()> = Mutex::new(());
fn write_state(
    lifetime: Option<&Lifetime>,
    path: &PathBuf,
    value: &impl Serialize,
) -> Result<(), String> {
    use std::io::Write;
    let _guard = FILE_IO.lock().unwrap();
    if lifetime.is_some_and(Lifetime::stopped) {
        return Err("Walkie closed".into());
    }
    let temp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(value).map_err(|_| "Could not save device state")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|_| "Could not save device state")?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "Could not save device state")?;
    if lifetime.is_some_and(Lifetime::stopped) {
        let _ = std::fs::remove_file(temp);
        return Err("Walkie closed".into());
    }
    std::fs::rename(temp, path).map_err(|_| "Could not save device state".into())
}
fn load<T: serde::de::DeserializeOwned + Default>(path: &PathBuf) -> T {
    let _guard = FILE_IO.lock().unwrap();
    std::fs::read(path)
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default()
}

fn cancel_voice(lifetime: &Lifetime, w: &AppWindow) {
    lifetime.cancel_join();
    platform::cancel_voice(lifetime.id);
    w.set_joining_voice(false);
    w.set_in_voice(false);
    w.set_mic_on(false);
    w.set_participants(ModelRc::default());
    w.set_voice_status(MUTED_START.into());
}

pub fn run(data_dir: PathBuf) {
    run_with_lifetime(data_dir, Lifetime::new());
}
fn run_with_lifetime(data_dir: PathBuf, lifetime: Lifetime) {
    let lifetime_id = lifetime.id;
    if std::fs::create_dir_all(&data_dir).is_err() {
        return;
    }
    let app = AppWindow::new().expect("Walkie UI");
    let (tx, rx) = mpsc::channel();
    #[cfg(target_os = "android")]
    android::register_worker(&lifetime, tx.clone());
    let mic = Arc::new(AtomicBool::new(false));
    let t = tx.clone();
    app.on_join(move |s, n, i| {
        let _ = t.send(Command::Join(
            begin_enrollment(),
            s.into(),
            n.into(),
            i.into(),
        ));
    });
    let t = tx.clone();
    app.on_parent_sign_in(move |s, token| {
        let _ = t.send(Command::ParentSignIn(
            begin_enrollment(),
            s.into(),
            token.into(),
        ));
    });
    let t = tx.clone();
    let ui = app.as_weak();
    app.on_send(move |body| {
        if let Some(w) = ui.upgrade() {
            if !w.get_busy() {
                w.set_busy(true);
                let _ = t.send(Command::Send(w.get_channel().into(), body.into()));
            }
        }
    });
    let t = tx.clone();
    app.on_restore_pending(move || {
        let _ = t.send(Command::RestorePending);
    });
    let t = tx.clone();
    app.on_discard_pending(move || {
        let _ = t.send(Command::DiscardPending);
    });
    let t = tx.clone();
    let ui = app.as_weak();
    let selection = lifetime.clone();
    app.on_select_channel(move |channel| {
        if let Some(w) = ui.upgrade() {
            if w.get_channel() != channel {
                cancel_voice(&selection, &w);
            }
            w.set_channel(channel.clone());
        }
        let _ = t.send(Command::Channel(channel.into()));
    });
    let t = tx.clone();
    let logout = lifetime.clone();
    let logout_dir = data_dir.clone();
    let ui = app.as_weak();
    app.on_sign_out(move || {
        if let Some(w) = ui.upgrade() {
            cancel_voice(&logout, &w);
        }
        let op = begin_logout();
        let dir = logout_dir.clone();
        // Erase credentials on a dedicated thread so Activity destruction behind
        // a blocked HTTP request can never silently drop sign-out.
        std::thread::spawn(move || {
            let _ = commit_logout_durable(
                op,
                &dir.join("session.json"),
                &dir.join("cache.json"),
                &dir.join("outgoing.json"),
            );
        });
        let _ = t.send(Command::Logout(op));
    });
    let t = tx.clone();
    let ui = app.as_weak();
    app.on_open_admin(move || {
        if let Some(w) = ui.upgrade() {
            if w.get_is_parent() {
                w.set_settings(false);
                w.set_admin_open(true);
                w.set_admin_status("".into());
                w.set_admin_status_error(false);
                let _ = t.send(Command::LoadAdminState);
            }
        }
    });
    let t = tx.clone();
    app.on_refresh_admin(move || {
        let _ = t.send(Command::LoadAdminState);
    });
    let t = tx.clone();
    app.on_make_invite(move || {
        let _ = t.send(Command::Invite);
    });
    let ui = app.as_weak();
    app.on_copy_invite(move |text| {
        let copied = platform::copy_to_clipboard(lifetime_id, text.as_str());
        if let Some(w) = ui.upgrade() {
            w.set_admin_status(
                if copied {
                    "Invite phrase copied."
                } else {
                    "Invite phrase selected to copy."
                }
                .into(),
            );
            w.set_admin_status_error(false);
        }
    });
    let t = tx.clone();
    app.on_revoke_invite(move |id| {
        let _ = t.send(Command::RevokeInvite(id.into()));
    });
    let t = tx.clone();
    app.on_create_channel(move |name, kind| {
        let _ = t.send(Command::CreateChannel(name.into(), kind.into()));
    });
    let t = tx.clone();
    app.on_update_channel(move |id, name, position| {
        let _ = t.send(Command::UpdateChannel(
            id.into(),
            name.into(),
            position.into(),
        ));
    });
    let t = tx.clone();
    app.on_set_channel_archived(move |id, archived| {
        let _ = t.send(Command::SetChannelArchived(id.into(), archived));
    });
    let ui = app.as_weak();
    app.on_step_channel_position(move |delta| {
        if let Some(w) = ui.upgrade() {
            let next =
                admin::step_channel_position(w.get_editing_channel_position().as_str(), delta);
            w.set_editing_channel_position(next.into());
        }
    });
    let t = tx.clone();
    app.on_revoke(move |id| {
        let _ = t.send(Command::Revoke(id.into()));
    });
    let t = tx.clone();
    app.on_delete_message(move |id| {
        let _ = t.send(Command::DeleteMessage(id.into()));
    });
    let t = tx.clone();
    app.on_select_admin_message_channel(move |channel_id| {
        let _ = t.send(Command::FilterAdminMessages(channel_id.into()));
    });
    let t = tx.clone();
    let ui = app.as_weak();
    let room = RoomState::default();
    let voice_room = room.clone();
    let joins = lifetime.clone();
    app.on_toggle_voice(move || {
        if let Some(w) = ui.upgrade() {
            if w.get_in_voice() || w.get_joining_voice() {
                let sid = voice_room.lock().unwrap().generation;
                cancel_voice(&joins, &w);
                let _ = t.send(Command::LeaveVoice(sid));
            } else if let Some(join_gen) = joins.request_join() {
                w.set_joining_voice(true);
                w.set_voice_status("Starting voice…".into());
                let _ = t.send(Command::JoinVoice {
                    join_gen,
                    channel_id: w.get_channel().into(),
                });
            }
        }
    });
    // Notification updates can redraw the button between pointer down and click.
    let press = std::rc::Rc::new(MicPress::default());
    let start = press.clone();
    let start_room = room.clone();
    app.on_press_mic(move |displayed_on| {
        start.begin(start_room.lock().unwrap().generation, displayed_on);
    });
    let mic_room = room.clone();
    let ui = app.as_weak();
    app.on_toggle_mic(move || {
        let sid = mic_room.lock().unwrap().generation;
        if let (Some(w), Some(mute)) = (ui.upgrade(), press.finish(sid)) {
            if w.get_in_voice() {
                if let Some((_, enabled)) = platform::set_mic_muted(sid, mute) {
                    w.set_mic_on(enabled);
                }
            }
        }
    });
    let timer = slint::Timer::default();
    let tick_room = room.clone();
    let tick_mic = mic.clone();
    let tick_ui = app.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            if let Some(w) = tick_ui.upgrade() {
                if !is_foreground() || !w.get_in_voice() {
                    return;
                }
                let enabled = tick_mic.load(Ordering::Acquire);
                w.set_mic_on(enabled);
                let rows = tick_room.lock().unwrap().rows(enabled);
                w.set_participants(ModelRc::new(VecModel::from(rows)));
            }
        },
    );
    let ui = WorkerUi {
        window: app.as_weak(),
        lifetime: lifetime.clone(),
    };
    let worker_tx = tx.clone();
    std::thread::spawn(move || worker(data_dir, ui, rx, worker_tx, mic, room));
    let result = app.run();
    lifetime.cancel_join();
    platform::cancel_voice(lifetime_id);
    lifetime.stop();
    let _ = tx.send(Command::Shutdown);
    #[cfg(target_os = "android")]
    android::clear_host(lifetime_id);
    result.expect("Walkie event loop");
}

const MUTED_START: &str = "Microphone starts muted.";
const ROOM_GONE: &str = "This room is no longer available.";

struct WorkerVoice {
    join_gen: u64,
    voice_session_id: u64,
    voice_status_text: String,
    handle: Option<walkie_voice::VoiceHandle>,
    mic: Arc<AtomicBool>,
    room: RoomState,
}

impl WorkerVoice {
    fn new(mic: Arc<AtomicBool>, room: RoomState) -> Self {
        Self {
            voice_session_id: 0,
            join_gen: 0,
            voice_status_text: MUTED_START.into(),
            handle: None,
            mic,
            room,
        }
    }

    fn begin(&mut self) -> u64 {
        let sid = next_voice_session_id();
        self.voice_session_id = sid;
        self.room.lock().unwrap().reset(sid);
        self.mic.store(false, Ordering::Relaxed);
        sid
    }

    fn matches(&self, sid: u64) -> bool {
        sid != 0 && sid == self.voice_session_id
    }

    fn sync(&self, ui: &WorkerUi) {
        let sid = self.voice_session_id;
        let lifetime = ui.lifetime.clone();
        let generation = lifetime.join_generation.load(Ordering::Acquire);
        if (sid != 0 && generation != self.join_gen) || (sid == 0 && generation % 2 == 1) {
            return;
        }
        let status = self.voice_status_text.clone();
        let mic = self.mic.clone();
        let room = self.room.clone();
        update(ui, move |w| {
            if lifetime.join_generation.load(Ordering::Acquire) != generation
                || room.lock().unwrap().generation != sid
            {
                return;
            }
            let joined = sid != 0;
            w.set_joining_voice(false);
            w.set_in_voice(joined);
            w.set_mic_on(joined && mic.load(Ordering::Relaxed));
            w.set_voice_status(status.into());
            if !joined {
                w.set_participants(ModelRc::default());
            }
        });
    }

    fn reset(&mut self, message: &str) -> u64 {
        let sid = std::mem::take(&mut self.voice_session_id);
        self.room.lock().unwrap().reset(0);
        self.mic.store(false, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
        self.voice_status_text = message.into();
        sid
    }
}

fn teardown_voice(ui: &WorkerUi, voice: &mut WorkerVoice, message: &str) {
    if voice.join_gen != 0 {
        ui.lifetime.finish_join(std::mem::take(&mut voice.join_gen));
    }
    let sid = voice.reset(message);
    if sid != 0 {
        platform::shutdown_voice(sid);
        platform::stop_audio(ui.lifetime.id, sid);
    }
    voice.sync(ui);
}

fn voice_name<'a>(state: &'a State, channel: &str) -> Option<&'a str> {
    state
        .channels
        .iter()
        .find(|c| c.id == channel && c.kind == "voice")
        .map(|c| c.name.as_str())
}

fn clear_admin_ui(w: &AppWindow) {
    w.set_admin_open(false);
    w.set_admin_busy(false);
    w.set_admin_status("".into());
    w.set_admin_status_error(false);
    w.set_new_invite("".into());
    w.set_new_invite_expiry("".into());
    w.set_editing_channel_id("".into());
    w.set_editing_channel_name("".into());
    w.set_editing_channel_position("".into());
    w.set_editing_channel_kind("".into());
    w.set_confirm_kind("".into());
    w.set_confirm_target_id("".into());
    w.set_admin_active_channels(ModelRc::default());
    w.set_admin_archived_channels(ModelRc::default());
    w.set_admin_channel_filters(ModelRc::default());
    w.set_admin_approved_members(ModelRc::default());
    w.set_admin_revoked_members(ModelRc::default());
    w.set_admin_invites(ModelRc::default());
    w.set_admin_messages(ModelRc::default());
    w.set_admin_message_channel("".into());
    w.set_admin_active_channel_count(0);
    w.set_admin_approved_member_count(0);
    w.set_admin_available_invite_count(0);
}
fn worker(
    dir: PathBuf,
    ui: WorkerUi,
    rx: mpsc::Receiver<Command>,
    tx: mpsc::Sender<Command>,
    mic: Arc<AtomicBool>,
    room: RoomState,
) {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("HTTPS client");
    let session_path = dir.join("session.json");
    let cache_path = dir.join("cache.json");
    let pending_path = dir.join("outgoing.json");
    let (mut session, mut seen_credential_epoch, mut seen_logout_status) =
        load_credentials(&session_path);
    let mut pending: Option<Pending> =
        load_account_pending(&session, &pending_path).unwrap_or_default();
    let mut state: State = load_account_state(&session, &cache_path);
    let mut admin_state = admin::AdminState::default();
    let mut admin_message_channel = String::new();
    if seen_logout_status == LogoutStatus::Failed {
        update(&ui, |w| {
            w.set_logout_failed(true);
            w.set_status("Couldn't clear this device. Try sign out again.".into());
        });
    }
    let mut channel = "general".to_string();
    if let Some(p) = pending.as_ref() {
        channel = p.channel.clone();
        let body = p.body.clone();
        let ch = p.channel.clone();
        update(&ui, move |w| {
            w.set_draft(body.into());
            w.set_channel(ch.into());
            w.set_has_pending(true);
        });
    }
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let lifetime_id = ui.lifetime.id;
    let mut voice = WorkerVoice::new(mic.clone(), room.clone());
    let voice_lifecycle = VOICE_LIFECYCLE.get_or_init(Default::default);
    if !session.token.is_empty() {
        let server = session.server.clone();
        update(&ui, move |w| {
            w.set_connected(true);
            w.set_server_url(server.into());
            w.set_status("Reconnecting… showing saved messages".into());
        });
        render(&ui, &state, &mut channel);
    }
    voice.sync(&ui);
    let mut warning_visible = false;
    loop {
        if ui.lifetime.stopped() {
            teardown_voice(&ui, &mut voice, MUTED_START);
            break;
        }
        let (snap_epoch, snap_logout) = credential_snapshot();
        if (snap_epoch != seen_credential_epoch || snap_logout != seen_logout_status)
            && snap_logout != LogoutStatus::Pending
        {
            let (reloaded, current_epoch, logout_status) = load_credentials(&session_path);
            if logout_status == LogoutStatus::Committed {
                let had_session = !session.token.is_empty();
                let had_failure = seen_logout_status == LogoutStatus::Failed;
                seen_credential_epoch = current_epoch;
                seen_logout_status = logout_status;
                if had_session || had_failure {
                    teardown_voice(&ui, &mut voice, MUTED_START);
                    session = Session::default();
                    state = State::default();
                    admin_state = admin::AdminState::default();
                    admin_message_channel.clear();
                    pending = None;
                    update(&ui, |w| {
                        w.set_busy(false);
                        w.set_has_pending(false);
                        w.set_draft("".into());
                        w.set_parent_token("".into());
                        w.set_invite("".into());
                        w.set_connected(false);
                        w.set_logout_failed(false);
                        w.set_is_parent(false);
                        w.set_settings(false);
                        clear_admin_ui(&w);
                        w.set_members(ModelRc::default());
                        w.set_members_label("".into());
                        w.set_messages(ModelRc::default());
                        w.set_in_voice(false);
                        w.set_mic_on(false);
                        w.set_status("Signed out.".into());
                    });
                }
            } else if logout_status == LogoutStatus::Failed {
                seen_credential_epoch = current_epoch;
                seen_logout_status = logout_status;
                teardown_voice(&ui, &mut voice, MUTED_START);
                session = Session::default();
                state = State::default();
                admin_state = admin::AdminState::default();
                admin_message_channel.clear();
                pending = None;
                // Clear local session/admin state immediately while keeping sign-out
                // retry reachable on both connected and disconnected UIs.
                update(&ui, |w| {
                    w.set_busy(false);
                    w.set_has_pending(false);
                    w.set_draft("".into());
                    w.set_parent_token("".into());
                    w.set_invite("".into());
                    w.set_is_parent(false);
                    clear_admin_ui(&w);
                    w.set_members(ModelRc::default());
                    w.set_members_label("".into());
                    w.set_messages(ModelRc::default());
                    w.set_in_voice(false);
                    w.set_mic_on(false);
                    w.set_logout_failed(true);
                    w.set_status("Couldn't clear this device. Try sign out again.".into());
                });
            } else if logout_status == LogoutStatus::None {
                seen_credential_epoch = current_epoch;
                seen_logout_status = logout_status;
                if !reloaded.token.is_empty() && reloaded.token != session.token {
                    session = reloaded;
                    state = State::default();
                    pending = None;
                    last_poll = Instant::now() - Duration::from_secs(10);
                    let server = session.server.clone();
                    update(&ui, move |w| {
                        w.set_connected(true);
                        w.set_logout_failed(false);
                        w.set_server_url(server.into());
                        w.set_busy(false);
                        w.set_invite("".into());
                        w.set_parent_token("".into());
                        w.set_status("".into());
                    });
                }
            }
        }
        {
            let mut live = room.lock().unwrap();
            live.members = state.members.clone();
            live.me = state.me.clone();
        }
        let saving = device_save_pending(seen_credential_epoch);
        if saving != warning_visible {
            warning_visible = saving;
            update(&ui, move |w| w.set_save_pending(saving));
        }
        let command = rx.recv_timeout(Duration::from_millis(150));
        // If a logout started while idle/blocked, do not execute queued authenticated
        // commands for the retiring session; let Logout or reconciliation run first.
        let (cmd_epoch, cmd_logout) = credential_snapshot();
        let session_stale = cmd_epoch != seen_credential_epoch || cmd_logout != LogoutStatus::None;
        match command {
            _ if ui.lifetime.stopped() => {
                teardown_voice(&ui, &mut voice, MUTED_START);
                break;
            }
            Ok(Command::Join(op, ..) | Command::ParentSignIn(op, ..)) if !enrollment_valid(op) => {
                continue
            }
            Ok(Command::JoinVoice { join_gen, .. })
                if session_stale || session.token.is_empty() =>
            {
                ui.lifetime.finish_join(join_gen);
                voice.sync(&ui);
                continue;
            }
            Ok(
                Command::Send(..)
                | Command::RestorePending
                | Command::DiscardPending
                | Command::LoadAdminState
                | Command::Invite
                | Command::RevokeInvite(..)
                | Command::CreateChannel(..)
                | Command::UpdateChannel(..)
                | Command::SetChannelArchived(..)
                | Command::Revoke(..)
                | Command::DeleteMessage(..)
                | Command::FilterAdminMessages(..),
            ) if session_stale || session.token.is_empty() => {
                update(&ui, |w| {
                    w.set_busy(false);
                    w.set_admin_busy(false);
                });
                continue;
            }
            Ok(Command::Join(epoch, server, name, invite)) => {
                update(&ui, |w| w.set_busy(true));
                let result = (|| -> Result<(), ApiError> {
                    if matches!(
                        credential_snapshot().1,
                        LogoutStatus::Pending | LogoutStatus::Failed
                    ) {
                        return Err(ApiError::client(
                            "Finish clearing the previous session first (tap Retry sign out).",
                        ));
                    }
                    let server = valid_server(&server).map_err(ApiError::client)?;
                    if name.trim().is_empty() || name.chars().count() > 32 {
                        return Err(ApiError::client("Choose a nickname up to 32 characters."));
                    }
                    if invite.trim().is_empty() {
                        return Err(ApiError::client("Enter your four-word invite phrase."));
                    }
                    let empty = Session {
                        server: server.clone(),
                        token: String::new(),
                    };
                    let joined = api(
                        &client,
                        &empty,
                        "/api/join",
                        Some(json!({"name":name.trim(),"invite":invite.trim()})),
                    )?;
                    let member: Member = serde_json::from_value(joined["member"].clone())
                        .map_err(|_| ApiError::client("Missing member"))?;
                    let new_session = Session {
                        server: server.clone(),
                        token: joined["token"]
                            .as_str()
                            .ok_or_else(|| ApiError::client("Missing session"))?
                            .into(),
                    };
                    let (still_alive, commit) = complete_enrollment(
                        &ui.lifetime,
                        epoch,
                        &session_path,
                        &cache_path,
                        &pending_path,
                        &new_session,
                    )?;
                    if !still_alive {
                        return Ok(());
                    }
                    seen_credential_epoch = epoch;
                    seen_logout_status = LogoutStatus::None;
                    // Adopt the consumed invitation immediately, even if disk save or state fetch fails.
                    session = new_session.clone();
                    pending = None;
                    state = State {
                        me: member,
                        owner: account_owner(&session),
                        ..State::default()
                    };
                    let server_display = server.clone();
                    let persist_notice = match commit {
                        EnrollmentCommit::Persisted => None,
                        EnrollmentCommit::NeedsPersist(e) => {
                            Some(format!("Signed in, retrying device save: {e}"))
                        }
                    };
                    let initial_notice = persist_notice.clone();
                    update(&ui, move |w| {
                        w.set_connected(true);
                        w.set_logout_failed(false);
                        w.set_server_url(server_display.into());
                        w.set_invite("".into());
                        w.set_parent_token("".into());
                        if let Some(msg) = initial_notice {
                            w.set_status(msg.into());
                        }
                    });
                    render(&ui, &state, &mut channel);
                    let value = api(&client, &new_session, "/api/state", None)?;
                    let mut new_state: State = serde_json::from_value(value)
                        .map_err(|_| ApiError::client("Unexpected server state"))?;
                    new_state.owner = account_owner(&session);
                    state = new_state;
                    admin_state = admin::AdminState::default();
                    let _ =
                        save_account_data(&ui.lifetime, seen_credential_epoch, &cache_path, &state);
                    let final_status = persist_notice.unwrap_or_default();
                    update(&ui, move |w| {
                        w.set_connected(true);
                        w.set_invite("".into());
                        w.set_parent_token("".into());
                        w.set_status(final_status.into());
                    });
                    render(&ui, &state, &mut channel);
                    Ok(())
                })();
                if let Err(e) = result {
                    status(&ui, e.message);
                }
                update(&ui, |w| w.set_busy(false));
            }
            Ok(Command::ParentSignIn(epoch, server, token)) => {
                update(&ui, |w| w.set_busy(true));
                let result = (|| -> Result<(), ApiError> {
                    if matches!(
                        credential_snapshot().1,
                        LogoutStatus::Pending | LogoutStatus::Failed
                    ) {
                        return Err(ApiError::client(
                            "Finish clearing the previous session first (tap Retry sign out).",
                        ));
                    }
                    let (new_session, new_state) = admin::sign_in_parent(&client, &server, &token)?;
                    let (still_alive, commit) = complete_enrollment(
                        &ui.lifetime,
                        epoch,
                        &session_path,
                        &cache_path,
                        &pending_path,
                        &new_session,
                    )?;
                    if !still_alive {
                        return Ok(());
                    }
                    let final_status = match commit {
                        EnrollmentCommit::Persisted => String::new(),
                        EnrollmentCommit::NeedsPersist(e) => {
                            format!("Signed in, retrying device save: {e}")
                        }
                    };
                    seen_credential_epoch = epoch;
                    seen_logout_status = LogoutStatus::None;
                    session = new_session;
                    pending = None;
                    let mut owned_state = new_state;
                    owned_state.owner = account_owner(&session);
                    state = owned_state;
                    admin_state =
                        admin::fetch_admin_state(&client, &session, &state.me).unwrap_or_default();
                    admin_message_channel.clear();
                    let _ =
                        save_account_data(&ui.lifetime, seen_credential_epoch, &cache_path, &state);
                    let server_display = session.server.clone();
                    update(&ui, move |w| {
                        w.set_connected(true);
                        w.set_logout_failed(false);
                        w.set_server_url(server_display.into());
                        w.set_parent_token("".into());
                        w.set_invite("".into());
                        w.set_status(final_status.into());
                        w.set_admin_status("".into());
                        w.set_admin_status_error(false);
                    });
                    render(&ui, &state, &mut channel);
                    render_admin(&ui, &admin_state, &mut admin_message_channel);
                    Ok(())
                })();
                if let Err(e) = result {
                    status(&ui, e.message);
                }
                update(&ui, |w| w.set_busy(false));
            }
            Ok(Command::Send(ch, body)) => {
                let result = (|| {
                    if session_stale || session.token.is_empty() {
                        return Err(ApiError::client("Signed out."));
                    }
                    if body.trim().is_empty() || body.chars().count() > 2000 {
                        return Err(ApiError::client("Messages can be 1–2,000 characters."));
                    }
                    // Quarantine any unowned legacy draft BEFORE inspecting or creating
                    // pending state so a quarantine failure never enables Discard retry over it.
                    let stored =
                        load_account_pending(&session, &pending_path).map_err(ApiError::client)?;
                    if pending.is_none() {
                        pending = stored;
                    }
                    if let Some(p) = pending.as_ref() {
                        if p.channel != ch || p.body != body.trim() {
                            return Err(ApiError::client(
                                "Retry your unsent message before sending a different one.",
                            ));
                        }
                    } else {
                        pending = Some(Pending {
                            id: uuid::Uuid::new_v4().to_string(),
                            channel: ch,
                            body: body.trim().into(),
                            owner: account_owner(&session),
                        });
                    }
                    save_account_data(&ui.lifetime, seen_credential_epoch, &pending_path, &pending)
                        .map_err(|e| ApiError::client(e.into_message()))?;
                    let p = pending.as_ref().unwrap();
                    let payload = json!({"channel_id":p.channel,"body":p.body,"client_id":p.id});
                    api(&client, &session, "/api/messages", Some(payload.clone())).or_else(
                        |_| {
                            if !session_still_active(&ui.lifetime, seen_credential_epoch) {
                                return Err(ApiError::client("Signed out."));
                            }
                            api(&client, &session, "/api/messages", Some(payload))
                        },
                    )?;
                    save_account_data(
                        &ui.lifetime,
                        seen_credential_epoch,
                        &pending_path,
                        &Option::<Pending>::None,
                    )
                    .map_err(|e| ApiError::client(e.into_message()))?;
                    pending = None;
                    Ok::<(), ApiError>(())
                })();
                match result {
                    Ok(()) => {
                        update(&ui, move |w| {
                            if w.get_draft().as_str() == body {
                                w.set_draft("".into());
                            }
                            w.set_busy(false);
                            w.set_has_pending(false);
                        });
                        last_poll = Instant::now() - Duration::from_secs(10);
                    }
                    Err(e) => {
                        let has_pending = pending.is_some();
                        update(&ui, move |w| {
                            w.set_busy(false);
                            w.set_has_pending(has_pending);
                            w.set_status(format!("Not sent: {}", e.message).into());
                        });
                    }
                }
            }
            Ok(Command::RestorePending) => {
                if let Some(p) = pending.as_ref() {
                    if channel != p.channel {
                        teardown_voice(&ui, &mut voice, MUTED_START);
                    }
                    channel = p.channel.clone();
                    let ch = channel.clone();
                    let body = p.body.clone();
                    update(&ui, move |w| {
                        w.set_channel(ch.into());
                        w.set_draft(body.into());
                    });
                    render(&ui, &state, &mut channel);
                }
            }
            Ok(Command::DiscardPending) => {
                if pending.is_none() {
                    continue;
                }
                if let Err(e) = inspect_pending(&pending_path) {
                    status(&ui, e);
                    continue;
                }
                match save_account_data(
                    &ui.lifetime,
                    seen_credential_epoch,
                    &pending_path,
                    &Option::<Pending>::None,
                ) {
                    Ok(()) => {
                        pending = None;
                        update(&ui, |w| {
                            w.set_has_pending(false);
                            w.set_draft("".into());
                            w.set_status(
                                "Retry cleared. Any message already delivered stays in history."
                                    .into(),
                            );
                        });
                    }
                    Err(e) => status(&ui, e.into_message()),
                }
            }
            Ok(Command::Channel(ch)) => {
                if ch != channel {
                    teardown_voice(&ui, &mut voice, MUTED_START);
                }
                channel = ch;
                render(&ui, &state, &mut channel);
            }
            Ok(Command::Logout(op)) => {
                teardown_voice(&ui, &mut voice, MUTED_START);
                // Atomically erase credentials before reporting a successful sign-out.
                match commit_logout_durable(op, &session_path, &cache_path, &pending_path) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(e) => {
                        // Record Failed at `op` (never snapshot a concurrent Committed from the
                        // dedicated logout thread as already handled) and revoke local session/admin state.
                        seen_credential_epoch = op;
                        seen_logout_status = LogoutStatus::Failed;
                        session = Session::default();
                        state = State::default();
                        admin_state = admin::AdminState::default();
                        admin_message_channel.clear();
                        pending = None;
                        let msg = format!("Couldn't clear this device: {e}. Try sign out again.");
                        update(&ui, move |w| {
                            w.set_busy(false);
                            w.set_has_pending(false);
                            w.set_draft("".into());
                            w.set_parent_token("".into());
                            w.set_invite("".into());
                            w.set_is_parent(false);
                            clear_admin_ui(&w);
                            w.set_members(ModelRc::default());
                            w.set_members_label("".into());
                            w.set_messages(ModelRc::default());
                            w.set_in_voice(false);
                            w.set_mic_on(false);
                            w.set_logout_failed(true);
                            w.set_status(msg.into());
                        });
                        continue;
                    }
                }
                seen_credential_epoch = op;
                seen_logout_status = LogoutStatus::Committed;
                session = Session::default();
                state = State::default();
                admin_state = admin::AdminState::default();
                admin_message_channel.clear();
                pending = None;
                update(&ui, |w| {
                    w.set_busy(false);
                    w.set_has_pending(false);
                    w.set_draft("".into());
                    w.set_parent_token("".into());
                    w.set_invite("".into());
                    w.set_connected(false);
                    w.set_logout_failed(false);
                    w.set_is_parent(false);
                    w.set_settings(false);
                    clear_admin_ui(&w);
                    w.set_members(ModelRc::default());
                    w.set_members_label("".into());
                    w.set_messages(ModelRc::default());
                    w.set_in_voice(false);
                    w.set_mic_on(false);
                    w.set_status("Signed out.".into());
                });
            }
            Ok(Command::LoadAdminState) => {
                update(&ui, |w| w.set_admin_busy(true));
                match admin::fetch_admin_state(&client, &session, &state.me) {
                    Ok(next_admin) => {
                        admin_state = next_admin;
                        render_admin(&ui, &admin_state, &mut admin_message_channel);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::Invite) => {
                update(&ui, |w| w.set_admin_busy(true));
                match admin::create_invite(&client, &session, &state.me) {
                    Ok(created) => {
                        let expiry = admin::format_invite_expiry(Some(created.expires_at));
                        let phrase = created.invite;
                        update(&ui, move |w| {
                            w.set_new_invite(phrase.into());
                            w.set_new_invite_expiry(expiry.into());
                        });
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        admin_notice(&ui, "Invitation ready. Share it privately.", false);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::RevokeInvite(id)) => {
                update(&ui, |w| w.set_admin_busy(true));
                let result = id
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| ApiError::client("Invalid invitation ID."))
                    .and_then(|invite_id| {
                        admin::revoke_invite(&client, &session, &state.me, invite_id)
                    });
                match result {
                    Ok(()) => {
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        admin_notice(&ui, "Invitation revoked.", false);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::CreateChannel(name, kind)) => {
                update(&ui, |w| w.set_admin_busy(true));
                match admin::create_channel(&client, &session, &state.me, &name, &kind) {
                    Ok(_) => {
                        update(&ui, |w| w.set_new_channel_name("".into()));
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        last_poll = Instant::now() - Duration::from_secs(10);
                        admin_notice(&ui, "Channel created.", false);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::UpdateChannel(id, name, position_raw)) => {
                update(&ui, |w| w.set_admin_busy(true));
                let result = admin::parse_channel_position(&position_raw).and_then(|position| {
                    admin::update_channel(
                        &client,
                        &session,
                        &state.me,
                        &id,
                        Some(&name),
                        Some(position),
                        None,
                    )
                });
                match result {
                    Ok(()) => {
                        update(&ui, |w| {
                            w.set_editing_channel_id("".into());
                            w.set_editing_channel_name("".into());
                            w.set_editing_channel_position("".into());
                            w.set_editing_channel_kind("".into());
                        });
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        last_poll = Instant::now() - Duration::from_secs(10);
                        admin_notice(&ui, "Channel saved.", false);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::SetChannelArchived(id, archived)) => {
                update(&ui, |w| w.set_admin_busy(true));
                match admin::update_channel(
                    &client,
                    &session,
                    &state.me,
                    &id,
                    None,
                    None,
                    Some(archived),
                ) {
                    Ok(()) => {
                        if archived && id == channel && voice.handle.is_some() {
                            teardown_voice(&ui, &mut voice, ROOM_GONE);
                        }
                        let target = id.clone();
                        update(&ui, move |w| {
                            if w.get_editing_channel_id().as_str() == target {
                                w.set_editing_channel_id("".into());
                            }
                        });
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        last_poll = Instant::now() - Duration::from_secs(10);
                        admin_notice(
                            &ui,
                            if archived {
                                "Channel archived."
                            } else {
                                "Channel restored."
                            },
                            false,
                        );
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::Revoke(id)) => {
                update(&ui, |w| w.set_admin_busy(true));
                match admin::revoke_member(&client, &session, &state.me, &id) {
                    Ok(()) => {
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                            render_admin(&ui, &admin_state, &mut admin_message_channel);
                        }
                        admin_notice(
                            &ui,
                            "Member access removed. Voice ends on the next membership check.",
                            false,
                        );
                        last_poll = Instant::now() - Duration::from_secs(10);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::DeleteMessage(id)) => {
                update(&ui, |w| w.set_admin_busy(true));
                let result = id
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| ApiError::client("Invalid message ID."))
                    .and_then(|message_id| {
                        admin::delete_message(&client, &session, &state.me, message_id)
                            .map(|()| message_id)
                    });
                match result {
                    Ok(deleted_id) => {
                        state.messages.retain(|m| m.id != deleted_id);
                        admin_state.messages.retain(|m| m.id != deleted_id);
                        let _ = save_account_data(
                            &ui.lifetime,
                            seen_credential_epoch,
                            &cache_path,
                            &state,
                        );
                        render(&ui, &state, &mut channel);
                        if let Ok(next_admin) =
                            admin::fetch_admin_state(&client, &session, &state.me)
                        {
                            admin_state = next_admin;
                        }
                        render_admin(&ui, &admin_state, &mut admin_message_channel);
                        admin_notice(&ui, "Message removed.", false);
                        status(&ui, "Message removed.");
                        last_poll = Instant::now() - Duration::from_secs(10);
                    }
                    Err(e) => {
                        handle_admin_error(
                            &e,
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                        );
                    }
                }
                update(&ui, |w| w.set_admin_busy(false));
            }
            Ok(Command::FilterAdminMessages(channel_id)) => {
                admin_message_channel = channel_id;
                render_admin(&ui, &admin_state, &mut admin_message_channel);
            }
            Ok(Command::LeaveVoice(sid)) => {
                if voice.matches(sid) {
                    teardown_voice(&ui, &mut voice, "Voice disconnected.");
                }
            }
            #[cfg(target_os = "android")]
            Ok(Command::AudioLost(sid)) => {
                if voice.matches(sid) {
                    teardown_voice(
                        &ui,
                        &mut voice,
                        "Audio interrupted. Tap Join voice to reconnect.",
                    );
                }
            }
            Ok(Command::JoinVoice {
                join_gen,
                channel_id,
            }) => {
                let valid = || ui.lifetime.can_join(join_gen, &channel_id, &channel);
                if session_stale || session.token.is_empty() || !valid() {
                    ui.lifetime.finish_join(join_gen);
                    voice.sync(&ui);
                    continue;
                }
                // An immediate notification Leave can beat its worker command.
                if voice.handle.is_some() {
                    teardown_voice(&ui, &mut voice, MUTED_START);
                }
                voice.join_gen = join_gen;
                let Some(name) = voice_name(&state, &channel) else {
                    teardown_voice(&ui, &mut voice, "Choose an available voice room first.");
                    continue;
                };
                let sid = voice.begin();
                if !platform::prepare_voice(&ui, join_gen, sid, name, mic.clone()) || !valid() {
                    teardown_voice(&ui, &mut voice, MUTED_START);
                    continue;
                }
                let started = platform::start_audio(lifetime_id, sid, name);
                if !valid() {
                    teardown_voice(&ui, &mut voice, MUTED_START);
                    continue;
                }
                if let Some(error) = started.error() {
                    teardown_voice(&ui, &mut voice, error);
                    continue;
                }
                let config = walkie_voice::p2p_room::RoomConfig {
                    lifecycle: voice_lifecycle.clone(),
                    server: session.server.clone(),
                    token: session.token.clone(),
                    channel_id: channel.clone(),
                };
                use walkie_voice::p2p_room::spawn as spawn_voice;
                let sender = tx.clone();
                let pcm_room = room.clone();
                let event_room = room.clone();
                let lifetime = ui.lifetime.clone();
                match spawn_voice(
                    config,
                    move |peer, samples| {
                        if pcm_room.lock().unwrap().audio(sid, &peer, &samples) {
                            platform::play_pcm(sid, peer, samples);
                        }
                    },
                    move |event| {
                        if lifetime.stopped() {
                            return;
                        }
                        if matches!(event, walkie_voice::VoiceStatus::Disconnected) {
                            platform::shutdown_voice(sid);
                            lifetime.finish_join(join_gen);
                            platform::stop_audio(lifetime_id, sid);
                        } else {
                            platform::voice_status(sid, &event);
                        }
                        event_room.lock().unwrap().event(sid, &event);
                        if !matches!(event, walkie_voice::VoiceStatus::PeerMuted(_, _)) {
                            let _ = sender.send(Command::VoiceEvent(sid, event));
                        }
                    },
                ) {
                    Ok(handle) => {
                        if !valid()
                            || !platform::install_voice(lifetime_id, sid, handle.clone())
                            || !valid()
                        {
                            handle.shutdown();
                            teardown_voice(
                                &ui,
                                &mut voice,
                                "Voice stopped before joining. Tap Join voice to retry.",
                            );
                            continue;
                        }
                        {
                            let mut live = room.lock().unwrap();
                            if live.generation == sid {
                                live.handle = Some(handle.clone());
                            }
                        }
                        voice.handle = Some(handle);
                        voice.voice_status_text = "Connecting…".into();
                        voice.sync(&ui);
                    }
                    Err(_) => teardown_voice(
                        &ui,
                        &mut voice,
                        "Couldn't start voice. Check your server configuration.",
                    ),
                }
            }
            Ok(Command::VoiceEvent(id, event)) => {
                if !voice.matches(id) {
                    continue;
                }
                use walkie_voice::VoiceStatus::*;
                voice.voice_status_text = match event {
                    Connecting => "Connecting…".into(),
                    Connected => "Room joined — waiting for peers".into(),
                    Interrupted => "Voice interrupted. Reconnecting…".into(),
                    PeerJoined(_) => "Voice connected".into(),
                    PeerLeft(_) => "Someone left.".into(),
                    PeerMuted(_, _) => continue,
                    Error(e) => e,
                    Disconnected => {
                        teardown_voice(
                            &ui,
                            &mut voice,
                            "Voice disconnected. Tap Join voice to reconnect.",
                        );
                        continue;
                    }
                };
                voice.sync(&ui);
            }
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                teardown_voice(&ui, &mut voice, MUTED_START);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if ui.lifetime.stopped() {
            continue;
        }
        let (poll_epoch, poll_logout) = credential_snapshot();
        if !session.token.is_empty()
            && poll_epoch == seen_credential_epoch
            && poll_logout == LogoutStatus::None
            && last_poll.elapsed() >= Duration::from_secs(2)
        {
            last_poll = Instant::now();
            if let Some(Ok(())) = retry_pending_credential_save(&session_path) {
                update(&ui, |w| {
                    if w.get_status().starts_with("Signed in, retrying") {
                        w.set_status("".into());
                    }
                });
            }
            match api(&client, &session, "/api/state", None) {
                Ok(value) => {
                    if let Ok(mut next) = serde_json::from_value::<State>(value) {
                        next.owner = account_owner(&session);
                        if voice.handle.is_some() {
                            match voice_name(&next, &channel) {
                                None => {
                                    teardown_voice(&ui, &mut voice, ROOM_GONE);
                                    status(&ui, "Channels updated.");
                                }
                                Some(name) if Some(name) != voice_name(&state, &channel) => {
                                    platform::update_voice_room_name(
                                        lifetime_id,
                                        voice.voice_session_id,
                                        name,
                                    );
                                }
                                _ => {}
                            }
                        }
                        // Only discard stale-session responses; ordinary disk I/O cache
                        // failures must not freeze live UI updates.
                        if matches!(
                            save_account_data(
                                &ui.lifetime,
                                seen_credential_epoch,
                                &cache_path,
                                &next,
                            ),
                            Err(AccountSaveError::StaleSession)
                        ) {
                            continue;
                        }
                        state = next;
                        render(&ui, &state, &mut channel);
                        update(&ui, |w| {
                            let current = w.get_status();
                            if current.starts_with("Reconnecting") || current.starts_with("Offline")
                            {
                                w.set_status("".into());
                            }
                        });
                    }
                }
                Err(e) => {
                    if e.is_unauthorized() {
                        force_sign_out(
                            &ui,
                            &mut session,
                            &mut state,
                            &mut admin_state,
                            &mut admin_message_channel,
                            &mut pending,
                            &mut voice,
                            &session_path,
                            &cache_path,
                            &pending_path,
                            "Your access changed. Sign in again to continue.",
                        );
                    } else {
                        status(&ui, format!("Offline · {}", e.message));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn force_sign_out(
    ui: &WorkerUi,
    session: &mut Session,
    state: &mut State,
    admin_state: &mut admin::AdminState,
    admin_message_channel: &mut String,
    pending: &mut Option<Pending>,
    voice: &mut WorkerVoice,
    session_path: &PathBuf,
    cache_path: &PathBuf,
    pending_path: &PathBuf,
    reason: &str,
) {
    teardown_voice(ui, voice, MUTED_START);
    *session = Session::default();
    *state = State::default();
    *admin_state = admin::AdminState::default();
    admin_message_channel.clear();
    *pending = None;
    {
        let mut cred = CREDENTIAL_STATE.lock().unwrap();
        if !ui.lifetime.stopped() {
            cred.next_op += 1;
            let op = cred.next_op;
            cred.logout_epoch = op;
            cred.committed_epoch = op;
            cred.pending_persist = None;
            if write_state(None, session_path, session).is_ok() {
                cred.logout_status = LogoutStatus::Committed;
                let _ = write_state(None, cache_path, state);
                let _ = write_state(None, pending_path, pending);
            } else {
                cred.logout_status = LogoutStatus::Failed;
            }
        }
    }
    let reason = reason.to_owned();
    update(ui, move |w| {
        w.set_connected(false);
        w.set_is_parent(false);
        w.set_busy(false);
        w.set_has_pending(false);
        w.set_draft("".into());
        w.set_parent_token("".into());
        w.set_invite("".into());
        w.set_in_voice(false);
        w.set_mic_on(false);
        w.set_settings(false);
        clear_admin_ui(&w);
        w.set_members(ModelRc::default());
        w.set_members_label("".into());
        w.set_messages(ModelRc::default());
        w.set_status(reason.into());
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_admin_error(
    error: &ApiError,
    ui: &WorkerUi,
    session: &mut Session,
    state: &mut State,
    admin_state: &mut admin::AdminState,
    admin_message_channel: &mut String,
    pending: &mut Option<Pending>,
    voice: &mut WorkerVoice,
    session_path: &PathBuf,
    cache_path: &PathBuf,
    pending_path: &PathBuf,
) {
    if error.is_unauthorized() {
        force_sign_out(
            ui,
            session,
            state,
            admin_state,
            admin_message_channel,
            pending,
            voice,
            session_path,
            cache_path,
            pending_path,
            "Parent session expired or token rotated. Sign in again.",
        );
    } else if error.is_forbidden() {
        *admin_state = admin::AdminState::default();
        admin_message_channel.clear();
        let message = error.message.clone();
        update(ui, move |w| {
            clear_admin_ui(&w);
            w.set_is_parent(false);
            w.set_status(message.into());
        });
    } else {
        admin_notice(ui, error.message.clone(), true);
        status(ui, error.message.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mic_click_preserves_press_intent_across_notification_mute() {
        let press = MicPress::default();
        let mut enabled = true;
        press.begin(7, enabled);
        enabled = false; // notification mute and UI refresh
        assert!(!enabled);
        enabled = !press.finish(7).unwrap();
        assert!(!enabled);
        assert_eq!(press.finish(7), None);
        press.begin(7, false);
        assert_eq!(press.finish(8), None);
    }

    #[test]
    fn voice_reset_mutes_and_rejects_stale_commands_across_rejoins_and_lifetimes() {
        let mic = Arc::new(AtomicBool::new(true));
        let room = RoomState::default();
        let mut voice = WorkerVoice::new(mic.clone(), room.clone());
        assert!(!voice.matches(0));
        let first = voice.begin();
        assert!(voice.matches(first));
        assert!(!mic.load(Ordering::Relaxed));
        mic.store(true, Ordering::Relaxed);
        assert_eq!(voice.reset(ROOM_GONE), first);
        assert_eq!(voice.voice_status_text, ROOM_GONE);
        assert!(!mic.load(Ordering::Relaxed));
        assert!(!voice.matches(first));
        assert!(!room.lock().unwrap().audio(first, "peer", &[1; 320]));
        let second = voice.begin();
        assert!(second > first);
        assert!(!voice.matches(first));
        assert!(voice.matches(second));
        let mut replacement = WorkerVoice::new(Arc::default(), RoomState::default());
        assert!(replacement.begin() > second);
        assert!(!replacement.matches(second));
    }

    #[test]
    fn queued_join_is_bound_to_channel_generation_and_activity() {
        let lifetime = Lifetime::new();
        let (tx, rx) = mpsc::channel();
        let first = lifetime.request_join().unwrap();
        tx.send(Command::JoinVoice {
            join_gen: first,
            channel_id: "games".into(),
        })
        .unwrap();
        assert!(lifetime.request_join().is_none());
        assert!(!lifetime.can_join(first, "games", "other"));
        lifetime.cancel_join();
        let next = lifetime.request_join().unwrap();
        let Command::JoinVoice {
            join_gen,
            channel_id,
        } = rx.recv().unwrap()
        else {
            panic!()
        };
        assert!(!lifetime.can_join(join_gen, &channel_id, "games"));
        lifetime.finish_join(first);
        assert!(lifetime.can_join(next, "games", "games"));
        lifetime.stop();
        assert!(!lifetime.can_join(next, "games", "games"));
    }

    #[test]
    fn enrollment_survives_activity_shutdown_and_failed_retry_while_logout_and_commit_win() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("session.json");
        let cache = dir.join("cache.json");
        let pending_file = dir.join("outgoing.json");
        let lifetime = Lifetime::new();
        let enrollment = begin_enrollment();
        // A recreated Activity retries and fails (403 on consumed invite) without committing.
        let failed_retry = begin_enrollment();
        assert!(failed_retry > enrollment);
        let old = Session {
            server: "https://example.org".into(),
            token: "consumed".into(),
        };
        let (tx, rx) = mpsc::channel();
        let worker_lifetime = lifetime.clone();
        let path = file.clone();
        let cache_for_worker = cache.clone();
        let pending_for_worker = pending_file.clone();
        let worker = std::thread::spawn(move || {
            let response = rx.recv().unwrap();
            complete_enrollment(
                &worker_lifetime,
                enrollment,
                &path,
                &cache_for_worker,
                &pending_for_worker,
                &response,
            )
        });
        lifetime.stop();
        tx.send(old.clone()).unwrap();
        assert!(!worker.join().unwrap().unwrap().0);
        assert_eq!(load::<Session>(&file).token, old.token);

        // Account A writes valid serialized cache & pending files bound to Account A.
        let active_lifetime = Lifetime::new();
        let state_a = State {
            me: Member {
                id: "m_a".into(),
                name: "Account A".into(),
                role: "member".into(),
            },
            messages: vec![Message {
                id: 1,
                channel_id: "general".into(),
                member_id: "m_a".into(),
                name: "Account A".into(),
                body: "Private A message".into(),
                created_at: 100,
            }],
            owner: account_owner(&old),
            ..State::default()
        };
        let pending_a = Some(Pending {
            id: "p1".into(),
            channel: "general".into(),
            body: "Private A draft".into(),
            owner: account_owner(&old),
        });
        assert!(save_account_data(&active_lifetime, enrollment, &cache, &state_a).is_ok());
        assert!(save_account_data(&active_lifetime, enrollment, &pending_file, &pending_a).is_ok());
        assert_eq!(load_account_state(&old, &cache).messages.len(), 1);
        assert_eq!(
            load_account_pending(&old, &pending_file)
                .unwrap()
                .unwrap()
                .body,
            "Private A draft"
        );
        // Ordinary I/O failure is distinguished from StaleSession.
        let unwritable_cache = dir.join("missing-dir").join("cache.json");
        assert!(matches!(
            save_account_data(&active_lifetime, enrollment, &unwritable_cache, &state_a),
            Err(AccountSaveError::Io(_))
        ));

        // Pending logout blocks replacement Activity from resurrecting old on-disk token
        // even before the dedicated logout thread finishes erasing session.json, and
        // rejects stale account writes with StaleSession.
        let logout = begin_logout();
        assert_eq!(
            save_account_data(&active_lifetime, enrollment, &cache, &state_a),
            Err(AccountSaveError::StaleSession)
        );
        let (during_logout, logout_seen, during_status) = load_credentials(&file);
        assert!(during_logout.token.is_empty());
        assert_eq!(logout_seen, logout);
        assert_eq!(during_status, LogoutStatus::Pending);

        // Failed erasure transitions Pending -> Failed at the SAME epoch so a worker
        // that loaded during Pending detects the status change and surfaces retry UI.
        let bad_path = dir.join("missing-dir").join("session.json");
        assert!(commit_logout_durable(logout, &bad_path, &cache, &pending_file).is_err());
        let (after_fail, fail_epoch, fail_status) = load_credentials(&file);
        assert!(after_fail.token.is_empty());
        assert_eq!(fail_epoch, logout_seen);
        assert_eq!(fail_status, LogoutStatus::Failed);
        assert_ne!(fail_status, during_status);
        assert_eq!(load::<Session>(&file).token, old.token);

        // Even if Account A's cache & pending files survive logout + Account B enrollment
        // (simulating cleanup I/O failure), Account B rejects mismatched data on load.
        let account_b = Session {
            server: old.server.clone(),
            token: "account-b-token".into(),
        };
        assert!(load_account_state(&account_b, &cache).messages.is_empty());
        assert!(load_account_pending(&account_b, &pending_file)
            .unwrap()
            .is_none());

        // Retrying logout against the writable path transitions to Committed and clears files.
        assert!(commit_logout_durable(logout, &file, &cache, &pending_file).unwrap());
        assert_eq!(load_credentials(&file).2, LogoutStatus::Committed);

        // Active session allows message retry; logout or lifetime stop immediately blocks retry.
        assert!(!session_still_active(&active_lifetime, enrollment));
        let fresh_op = begin_enrollment();
        assert_eq!(
            commit_enrollment(fresh_op, &file, &cache, &pending_file, &old).unwrap(),
            EnrollmentCommit::Persisted
        );
        assert!(session_still_active(&active_lifetime, fresh_op));
        let retry_logout = begin_logout();
        assert!(!session_still_active(&active_lifetime, fresh_op));
        assert!(commit_logout_durable(retry_logout, &file, &cache, &pending_file).unwrap());

        // Legacy 1.3.1 unowned outgoing.json is quarantined to a collision-safe file
        // instead of being attributed to the current account or overwritten on send.
        let legacy_path = dir.join("outgoing.json");
        for legacy_id in ["legacy-id-1", "legacy-id-2"] {
            let legacy_pending = Some(Pending {
                id: legacy_id.into(),
                channel: "general".into(),
                body: "Unsent 1.3.1 draft".into(),
                owner: String::new(),
            });
            write_state(None, &legacy_path, &legacy_pending).unwrap();
            assert!(load_account_pending(&account_b, &legacy_path)
                .unwrap()
                .is_none());
        }
        let quarantined_ids: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("outgoing.legacy."))
            })
            .filter_map(|p| load::<Option<Pending>>(&p).map(|d| d.id))
            .collect();
        assert!(quarantined_ids.contains(&"legacy-id-1".to_string()));
        assert!(quarantined_ids.contains(&"legacy-id-2".to_string()));

        // Failed logout + failed replacement write MUST preserve LogoutStatus::Failed
        // so the previous account's on-disk token is never exposed as cleared.
        let blocked_logout = begin_logout();
        assert!(commit_logout_durable(blocked_logout, &bad_path, &cache, &pending_file).is_err());
        let blocked_replace = begin_enrollment();
        assert!(commit_enrollment(
            blocked_replace,
            &bad_path,
            &cache,
            &pending_file,
            &account_b
        )
        .is_err());
        assert_eq!(load_credentials(&file).2, LogoutStatus::Failed);
        // Once disk is writable, logout commits cleanly.
        assert!(commit_logout_durable(blocked_logout, &file, &cache, &pending_file).unwrap());
        assert_eq!(load_credentials(&file).2, LogoutStatus::Committed);

        // Consumed-invite enrollment facing a disk write failure (after clean logout)
        // preserves the token in memory, and retrying persistence preserves newer
        // account-owned pending drafts created after enrollment.
        let recoverable_op = begin_enrollment();
        assert!(matches!(
            commit_enrollment(recoverable_op, &bad_path, &cache, &pending_file, &old).unwrap(),
            EnrollmentCommit::NeedsPersist(_)
        ));
        let (in_mem, in_mem_epoch, in_mem_status) = load_credentials(&file);
        assert_eq!(in_mem.token, old.token);
        assert_eq!(in_mem_epoch, recoverable_op);
        assert_eq!(in_mem_status, LogoutStatus::None);
        assert!(device_save_pending(in_mem_epoch));
        assert!(matches!(
            retry_pending_credential_save(&bad_path),
            Some(Err(_))
        ));
        assert!(device_save_pending(in_mem_epoch));
        let new_draft = Some(Pending {
            id: "post-enroll-draft".into(),
            channel: "general".into(),
            body: "Keep me on retry".into(),
            owner: account_owner(&old),
        });
        assert!(
            save_account_data(&active_lifetime, recoverable_op, &pending_file, &new_draft).is_ok()
        );
        assert_eq!(retry_pending_credential_save(&file), Some(Ok(())));
        assert!(!device_save_pending(in_mem_epoch));
        assert_eq!(load::<Session>(&file).token, old.token);
        assert_eq!(
            load_account_pending(&old, &pending_file)
                .unwrap()
                .unwrap()
                .id,
            "post-enroll-draft"
        );
        // Unreadable outgoing.json path propagates error from quarantine instead of treating as absent.
        let dir_as_file = dir.join("not-a-file");
        std::fs::create_dir(&dir_as_file).unwrap();
        assert!(load_account_pending(&old, &dir_as_file).is_err());

        let clear_after_recover = begin_logout();
        assert!(commit_logout_durable(clear_after_recover, &file, &cache, &pending_file).unwrap());
        assert_eq!(load_credentials(&file).2, LogoutStatus::Committed);
        assert!(load::<Session>(&file).token.is_empty());
        assert!(load::<Option<Pending>>(&pending_file).is_none());
        assert!(
            complete_enrollment(&lifetime, enrollment, &file, &cache, &pending_file, &old).is_err()
        );
        assert!(load::<Session>(&file).token.is_empty());

        // A newer committed enrollment supersedes an earlier uncompleted logout
        // and clears any stale account cache/outbox atomically.
        let uncompleted_logout = begin_logout();
        let late_join = begin_enrollment();
        assert!(late_join > uncompleted_logout);
        commit_enrollment(late_join, &file, &cache, &pending_file, &old).unwrap();
        assert!(!commit_logout_durable(uncompleted_logout, &file, &cache, &pending_file).unwrap());
        let (restored, epoch_after, status_after) = load_credentials(&file);
        assert_eq!(restored.token, old.token);
        assert_eq!(epoch_after, late_join);
        assert_eq!(status_after, LogoutStatus::None);

        // A newer committed enrollment still supersedes an older in-flight attempt.
        let pending = begin_enrollment();
        let newer = begin_enrollment();
        commit_enrollment(
            newer,
            &file,
            &cache,
            &pending_file,
            &Session {
                token: "parent".into(),
                ..old.clone()
            },
        )
        .unwrap();
        assert!(
            complete_enrollment(&lifetime, pending, &file, &cache, &pending_file, &old).is_err()
        );
        assert_eq!(load::<Session>(&file).token, "parent");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn post_registration_validity_catches_cancel_before_java_start() {
        let lifetime = Lifetime::new();
        let join_gen = lifetime.request_join().unwrap();
        assert!(lifetime.owns_join(join_gen));
        // Simulates cancel occurring between Rust `valid()` and Java `startAudio()` registration.
        lifetime.cancel_join();
        assert!(!lifetime.owns_join(join_gen));
    }

    #[test]
    fn stopped_worker_cannot_overwrite_replacement_credentials() {
        let previous = Lifetime::new();
        let current = Lifetime::new();
        assert!(current.id > previous.id);
        let file = std::env::temp_dir().join(format!("walkie-{}.json", uuid::Uuid::new_v4()));
        previous.shutdown_flag.store(true, Ordering::Relaxed);
        write_state(Some(&current), &file, &"current").unwrap();
        assert!(write_state(Some(&previous), &file, &"stale").is_err());
        assert_eq!(load::<String>(&file), "current");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn android_start_results_distinguish_permission_from_other_failures() {
        use AudioStartStatus::*;
        let codes = [
            Ok,
            PermissionRequested,
            NotForeground,
            FgsDenied,
            AudioFailed,
            Cancelled,
            PermissionDeniedPermanently,
        ];
        for (code, expected) in codes.into_iter().enumerate() {
            let result = AudioStartStatus::from_code(code as i32);
            assert_eq!(result, expected);
            let error = result.error();
            assert_eq!(error.is_none(), code == 0);
            assert_eq!(
                error.is_some_and(|message| message.contains("Allow microphone")),
                code == 1
            );
        }
    }

    #[test]
    fn voice_name_tracks_renames_and_rejects_missing_or_text_channels() {
        let mut state = State::default();
        state.channels.push(Channel {
            id: "v".into(),
            name: "Room".into(),
            kind: "voice".into(),
        });
        assert_eq!(voice_name(&state, "v"), Some("Room"));
        state.channels[0].name = "Games".into();
        assert_eq!(voice_name(&state, "v"), Some("Games"));
        state.channels[0].kind = "text".into();
        assert_eq!(voice_name(&state, "v"), None);
        state.channels.clear();
        assert_eq!(voice_name(&state, "v"), None);
    }

    #[test]
    fn dynamic_channel_selection_survives_rename_and_recovers_from_archive() {
        let channels = vec![
            Channel {
                id: "c_one".into(),
                name: "Renamed".into(),
                kind: "text".into(),
            },
            Channel {
                id: "c_two".into(),
                name: "Voice room".into(),
                kind: "voice".into(),
            },
        ];
        let mut current = "c_two".to_string();
        reconcile_channel(&channels, &mut current);
        assert_eq!(current, "c_two");
        reconcile_channel(&channels[..1], &mut current);
        assert_eq!(current, "c_one");
        reconcile_channel(&[], &mut current);
        assert_eq!(current, "");
    }
    #[test]
    fn missing_or_empty_channels_do_not_invent_rooms() {
        let old =
            json!({"self":{"id":"x","name":"Kid","role":"member"},"members":[],"messages":[]});
        let state: State = serde_json::from_value(old.clone()).unwrap();
        assert!(state.channels.is_empty());
        let mut empty = old;
        empty["channels"] = json!([]);
        let state: State = serde_json::from_value(empty).unwrap();
        assert!(state.channels.is_empty());
    }
    #[test]
    fn requires_clean_https_origin() {
        assert!(valid_server("https://walkie.example.com").is_ok());
        for url in [
            "http://host",
            "https://a@host",
            "https://host/path",
            "https://host?token=x",
        ] {
            assert!(valid_server(url).is_err());
        }
    }
    #[test]
    fn formats_12h_clock_and_utc_fallback() {
        assert_eq!(format_clock_12h(0, 0), "12:00 AM");
        assert_eq!(format_clock_12h(0, 8), "12:08 AM");
        assert_eq!(format_clock_12h(9, 5), "9:05 AM");
        assert_eq!(format_clock_12h(12, 0), "12:00 PM");
        assert_eq!(format_clock_12h(13, 8), "1:08 PM");
        assert_eq!(format_clock_12h(23, 59), "11:59 PM");
        assert_eq!(format_utc_time(4_080), "01:08 UTC");
        // Out-of-range timestamps safely fall back to UTC without panicking.
        assert_eq!(format_message_time(u64::MAX), format_utc_time(u64::MAX));
        let rendered = format_message_time(1_700_000_000);
        assert!(
            rendered.ends_with(" AM") || rendered.ends_with(" PM") || rendered.ends_with(" UTC"),
            "unexpected timestamp format: {rendered}"
        );
    }
    #[test]
    fn groups_consecutive_messages_from_same_author() {
        let msgs = vec![
            Message {
                id: 1,
                channel_id: "general".into(),
                member_id: "m1".into(),
                name: "Alex".into(),
                body: "Anyone up for a game?".into(),
                created_at: 1_000,
            },
            Message {
                id: 2,
                channel_id: "general".into(),
                member_id: "m2".into(),
                name: "Parent".into(),
                body: "I'll join you in voice.".into(),
                created_at: 1_010,
            },
            Message {
                id: 3,
                channel_id: "general".into(),
                member_id: "m2".into(),
                name: "Parent".into(),
                body: "Grab your headphones!".into(),
                created_at: 1_040,
            },
            Message {
                id: 4,
                channel_id: "general".into(),
                member_id: "m2".into(),
                name: "Parent".into(),
                body: "Still around?".into(),
                created_at: 2_000,
            },
            Message {
                id: 5,
                channel_id: "other".into(),
                member_id: "m2".into(),
                name: "Parent".into(),
                body: "Ignored channel".into(),
                created_at: 2_005,
            },
        ];
        let rows = build_chat_messages(&msgs, "general", "m1");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].id.as_str(), "1");
        assert!(rows[0].mine && !rows[0].grouped);
        assert_eq!(rows[0].initials.as_str(), "A");
        assert!(!rows[1].mine && !rows[1].grouped);
        assert_eq!(rows[1].initials.as_str(), "P");
        assert!(!rows[2].mine && rows[2].grouped);
        assert!(!rows[3].mine && !rows[3].grouped);
    }
    #[test]
    fn builds_member_rows_and_pluralized_count_label() {
        assert_eq!(format_members_label(0), "0 members");
        assert_eq!(format_members_label(1), "1 member");
        assert_eq!(format_members_label(2), "2 members");
        let members = vec![
            Member {
                id: "p1".into(),
                name: "Parent Admin".into(),
                role: "admin".into(),
            },
            Member {
                id: "k1".into(),
                name: "Alex".into(),
                role: "member".into(),
            },
        ];
        let rows = build_member_rows(&members, "p1");
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_admin && rows[0].is_self);
        assert_eq!(rows[0].initials.as_str(), "PA");
        assert!(!rows[1].is_admin && !rows[1].is_self);
        assert_eq!(rows[1].initials.as_str(), "A");
    }
}
