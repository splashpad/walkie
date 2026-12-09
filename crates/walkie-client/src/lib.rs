use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

slint::include_modules!();
mod participants;
type RoomState = Arc<Mutex<participants::Participants>>;
#[cfg(target_os = "android")]
mod android;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Session {
    server: String,
    token: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    id: String,
    channel: String,
    body: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Member {
    id: String,
    name: String,
    role: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Message {
    id: i64,
    channel_id: String,
    member_id: String,
    name: String,
    body: String,
    created_at: u64,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Channel {
    id: String,
    name: String,
    kind: String,
}
fn legacy_channels() -> Vec<Channel> {
    [
        ("general", "General", "text"),
        ("gaming", "Gaming", "text"),
        ("voice", "Voice", "voice"),
    ]
    .into_iter()
    .map(|(id, name, kind)| Channel {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
    })
    .collect()
}
fn reconcile_channel(channels: &[Channel], current: &mut String) {
    if !channels.iter().any(|c| c.id == *current) {
        *current = channels.first().map(|c| c.id.clone()).unwrap_or_default();
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    #[serde(rename = "self")]
    me: Member,
    members: Vec<Member>,
    messages: Vec<Message>,
    #[serde(default = "legacy_channels")]
    channels: Vec<Channel>,
}

enum Command {
    Join(String, String, String),
    Send(String, String),
    Channel(String),
    Logout,
    Invite,
    Revoke(String),
    Voice(bool),
    RefreshVoice,
    RestorePending,
    DiscardPending,
    VoiceEvent(u64, walkie_voice::VoiceStatus),
}
fn update(ui: &slint::Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = ui.upgrade_in_event_loop(f);
}
fn status(ui: &slint::Weak<AppWindow>, s: impl Into<String>) {
    let s = s.into();
    update(ui, move |w| w.set_status(s.into()));
}
fn render(ui: &slint::Weak<AppWindow>, state: &State, channel: &mut String) {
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
    let count = state.members.len();
    let members = state
        .members
        .iter()
        .map(|m| format!("{} · {}", m.id, m.name))
        .collect::<Vec<_>>()
        .join("\n");
    let messages: Vec<ChatMessage> = state
        .messages
        .iter()
        .filter(|m| m.channel_id == *channel)
        .map(|m| ChatMessage {
            author: m.name.clone().into(),
            body: m.body.clone().into(),
            mine: m.member_id == me.id,
            time: format!(
                "{:02}:{:02} UTC",
                m.created_at / 3600 % 24,
                m.created_at / 60 % 60
            )
            .into(),
        })
        .collect();
    update(ui, move |w| {
        w.set_channel(selected.id.into());
        w.set_channel_name(selected.name.into());
        w.set_channel_kind(selected.kind.into());
        w.set_channels(ModelRc::new(VecModel::from(channels)));
        w.set_self_name(me.name.into());
        w.set_is_parent(me.role == "admin");
        w.set_member_list(members.into());
        w.set_members_label(format!("{} people", count).into());
        w.set_messages(ModelRc::new(VecModel::from(messages)));
    });
}
fn api(
    client: &reqwest::blocking::Client,
    session: &Session,
    path: &str,
    data: Option<Value>,
) -> Result<Value, String> {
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
        .map_err(|_| "Can't reach your server. Check your connection.".to_owned())?;
    let code = response.status();
    let body: Value = response
        .json()
        .map_err(|_| "The server sent an unexpected response.".to_owned())?;
    if !code.is_success() {
        return Err(body["error"]
            .as_str()
            .unwrap_or("Server request failed")
            .to_owned());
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
fn save(path: &PathBuf, value: &impl Serialize) -> Result<(), String> {
    use std::io::Write;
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
    std::fs::rename(temp, path).map_err(|_| "Could not save device state".into())
}
fn load<T: serde::de::DeserializeOwned + Default>(path: &PathBuf) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default()
}

pub fn run(data_dir: PathBuf) {
    if std::fs::create_dir_all(&data_dir).is_err() {
        return;
    }
    let app = AppWindow::new().expect("Walkie UI");
    let (tx, rx) = mpsc::channel();
    let mic = Arc::new(AtomicBool::new(false));
    let t = tx.clone();
    app.on_join(move |s, n, i| {
        let _ = t.send(Command::Join(s.into(), n.into(), i.into()));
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
    let channel_mic = mic.clone();
    app.on_select_channel(move |channel| {
        if let Some(w) = ui.upgrade() {
            if w.get_channel() != channel {
                channel_mic.store(false, Ordering::Relaxed);
                stop_audio();
                shutdown_voice();
                w.set_in_voice(false);
                w.set_mic_on(false);
            }
            w.set_channel(channel.clone());
        }
        let _ = t.send(Command::Channel(channel.into()));
    });
    let t = tx.clone();
    app.on_sign_out(move || {
        stop_audio();
        shutdown_voice();
        let _ = t.send(Command::Logout);
    });
    let t = tx.clone();
    app.on_make_invite(move || {
        let _ = t.send(Command::Invite);
    });
    let t = tx.clone();
    app.on_revoke(move |id| {
        let _ = t.send(Command::Revoke(id.into()));
    });
    let t = tx.clone();
    let ui = app.as_weak();
    app.on_toggle_voice(move || {
        if let Some(w) = ui.upgrade() {
            let join = !w.get_in_voice();
            if !join {
                stop_audio();
                shutdown_voice();
                w.set_in_voice(false);
                w.set_mic_on(false);
            }
            let _ = t.send(Command::Voice(join));
        }
    });
    let mute = mic.clone();
    let ui = app.as_weak();
    app.on_toggle_mic(move || {
        if let Some(w) = ui.upgrade() {
            if w.get_in_voice() {
                let enabled = !mute.load(Ordering::Relaxed);
                mute.store(enabled, Ordering::Relaxed);
                w.set_mic_on(enabled);
            }
        }
    });
    let room = RoomState::default();
    let timer = slint::Timer::default();
    let tick_room = room.clone();
    let tick_mic = mic.clone();
    let tick_ui = app.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            if let Some(w) = tick_ui.upgrade() {
                let room = tick_room.lock().unwrap();
                let mic = tick_mic.load(Ordering::Relaxed);
                if let Some(handle) = &room.handle {
                    handle.set_muted(!mic);
                }
                let rows = if w.get_in_voice() {
                    room.rows(mic)
                } else {
                    vec![]
                };
                w.set_participants(ModelRc::new(VecModel::from(rows)));
            }
        },
    );
    let ui = app.as_weak();
    std::thread::spawn(move || worker(data_dir, ui, rx, tx, mic, room));
    app.run().expect("Walkie event loop");
}
fn shutdown_voice() {
    #[cfg(target_os = "android")]
    android::shutdown_voice();
}
fn stop_audio() {
    #[cfg(target_os = "android")]
    android::stop_audio();
}
fn start_audio() -> bool {
    #[cfg(target_os = "android")]
    {
        android::start_audio()
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}
fn install_voice(handle: Option<walkie_voice::VoiceHandle>, mic: Arc<AtomicBool>) {
    #[cfg(target_os = "android")]
    android::install_voice(handle, mic);
    #[cfg(not(target_os = "android"))]
    let _ = (handle, mic);
}
fn play_pcm(peer: String, samples: Vec<i16>) {
    #[cfg(target_os = "android")]
    android::play_pcm(peer, samples);
    #[cfg(not(target_os = "android"))]
    let _ = (peer, samples);
}
fn worker(
    dir: PathBuf,
    ui: slint::Weak<AppWindow>,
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
    let mut pending: Option<Pending> = load(&pending_path);
    let mut session: Session = load(&session_path);
    let mut state: State = load(&cache_path);
    if session.token.is_empty() {
        state = State::default();
        pending = None;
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
    let mut voice: Option<walkie_voice::VoiceHandle> = None;
    let mut generation = 0u64;
    let mut voice_started = Instant::now();
    if !session.token.is_empty() {
        let server = session.server.clone();
        update(&ui, move |w| {
            w.set_connected(true);
            w.set_server_url(server.into());
            w.set_status("Reconnecting… showing saved messages".into());
        });
        render(&ui, &state, &mut channel);
    }
    loop {
        {
            let mut live = room.lock().unwrap();
            live.members = state.members.clone();
            live.me = state.me.clone();
        }
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(Command::Join(server, name, invite)) => {
                update(&ui, |w| w.set_busy(true));
                let result = (|| {
                    let server = valid_server(&server)?;
                    if name.trim().is_empty() || name.chars().count() > 32 {
                        return Err("Choose a nickname up to 32 characters.".into());
                    }
                    let parent = Session {
                        server: server.clone(),
                        token: invite.trim().to_owned(),
                    };
                    let (new_session, new_state) =
                        if let Ok(value) = api(&client, &parent, "/api/state", None) {
                            (parent, value)
                        } else {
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
                                .map_err(|_| "Missing member")?;
                            let joined = Session {
                                server,
                                token: joined["token"].as_str().ok_or("Missing session")?.into(),
                            };
                            // Adopt the consumed invitation immediately, even if the next fetch fails.
                            session = joined.clone();
                            state = State {
                                me: member,
                                ..State::default()
                            };
                            update(&ui, |w| {
                                w.set_connected(true);
                                w.set_invite("".into());
                            });
                            render(&ui, &state, &mut channel);
                            save(&session_path, &joined)?;
                            let value = api(&client, &joined, "/api/state", None)?;
                            (joined, value)
                        };
                    let new_state: State =
                        serde_json::from_value(new_state).map_err(|_| "Unexpected server state")?;
                    save(&session_path, &new_session)?;
                    session = new_session;
                    state = new_state;
                    let _ = save(&cache_path, &state);
                    update(&ui, |w| {
                        w.set_connected(true);
                        w.set_invite("".into());
                        w.set_status("".into());
                    });
                    render(&ui, &state, &mut channel);
                    Ok::<(), String>(())
                })();
                if let Err(e) = result {
                    status(&ui, e);
                }
                update(&ui, |w| w.set_busy(false));
            }
            Ok(Command::Send(ch, body)) => {
                let result = (|| {
                    if body.trim().is_empty() || body.chars().count() > 2000 {
                        return Err("Messages can be 1–2,000 characters.".into());
                    }
                    if let Some(p) = pending.as_ref() {
                        if p.channel != ch || p.body != body.trim() {
                            return Err(
                                "Retry your unsent message before sending a different one.".into(),
                            );
                        }
                    } else {
                        pending = Some(Pending {
                            id: uuid::Uuid::new_v4().to_string(),
                            channel: ch,
                            body: body.trim().into(),
                        });
                    }
                    save(&pending_path, &pending)?;
                    let p = pending.as_ref().unwrap();
                    let payload = json!({"channel_id":p.channel,"body":p.body,"client_id":p.id});
                    api(&client, &session, "/api/messages", Some(payload.clone()))
                        .or_else(|_| api(&client, &session, "/api/messages", Some(payload)))?;
                    save(&pending_path, &Option::<Pending>::None)?;
                    pending = None;
                    Ok::<(), String>(())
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
                            w.set_status(format!("Not sent: {e}").into());
                        });
                    }
                }
            }
            Ok(Command::RestorePending) => {
                if let Some(p) = pending.as_ref() {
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
            Ok(Command::DiscardPending) => match save(&pending_path, &Option::<Pending>::None) {
                Ok(()) => {
                    pending = None;
                    update(&ui, |w| {
                        w.set_has_pending(false);
                        w.set_draft("".into());
                        w.set_status(
                            "Retry cleared. Any message already delivered stays in history.".into(),
                        );
                    });
                }
                Err(e) => status(&ui, e),
            },
            Ok(Command::Channel(ch)) => {
                if ch != channel {
                    generation += 1;
                    room.lock().unwrap().reset(generation);
                    if let Some(handle) = voice.take() {
                        handle.shutdown();
                    }
                    mic.store(false, Ordering::Relaxed);
                    stop_audio();
                    install_voice(None, mic.clone());
                    update(&ui, |w| {
                        w.set_in_voice(false);
                        w.set_mic_on(false);
                        w.set_voice_status("Microphone starts muted.".into());
                    });
                }
                channel = ch;
                render(&ui, &state, &mut channel);
            }
            Ok(Command::Logout) => {
                generation += 1;
                room.lock().unwrap().reset(generation);
                if let Some(v) = voice.take() {
                    v.shutdown();
                }
                mic.store(false, Ordering::Relaxed);
                stop_audio();
                install_voice(None, mic.clone());
                // Atomically erase credentials before reporting a successful sign-out.
                if let Err(e) = save(&session_path, &Session::default()) {
                    status(
                        &ui,
                        format!("Couldn't clear this device: {e}. Try sign out again."),
                    );
                    continue;
                }
                session = Session::default();
                state = State::default();
                pending = None;
                let _ = save(&cache_path, &state);
                let _ = save(&pending_path, &pending);
                update(&ui, |w| {
                    w.set_busy(false);
                    w.set_has_pending(false);
                    w.set_draft("".into());
                    w.set_connected(false);
                    w.set_settings(false);
                    w.set_messages(ModelRc::default());
                    w.set_new_invite("".into());
                    w.set_in_voice(false);
                    w.set_mic_on(false);
                    w.set_status("Signed out.".into());
                });
            }
            Ok(Command::Invite) => {
                match api(&client, &session, "/api/admin/invites", Some(json!({}))) {
                    Ok(value) => {
                        let invite = value["invite"].as_str().unwrap_or_default().to_owned();
                        update(&ui, move |w| {
                            w.set_new_invite(invite.into());
                            w.set_status(
                                "One use only. Share privately with someone you know.".into(),
                            );
                        });
                    }
                    Err(e) => status(&ui, e),
                }
            }
            Ok(Command::Revoke(id)) => {
                match api(
                    &client,
                    &session,
                    "/api/admin/revoke",
                    Some(json!({"member_id":id.trim()})),
                ) {
                    Ok(_) => {
                        status(
                            &ui,
                            "Member removed. Existing voice access expires within 5 minutes.",
                        );
                        last_poll = Instant::now() - Duration::from_secs(10);
                    }
                    Err(e) => status(&ui, e),
                }
            }
            Ok(command @ (Command::Voice(_) | Command::RefreshVoice)) => {
                let refresh = matches!(command, Command::RefreshVoice);
                let join = !matches!(command, Command::Voice(false));
                if join && !refresh && voice.is_some() {
                    continue;
                }
                if refresh && voice.is_none() {
                    continue;
                }
                generation += 1;
                room.lock().unwrap().reset(generation);
                if let Some(handle) = voice.take() {
                    handle.shutdown();
                    stop_audio();
                    install_voice(None, mic.clone());
                    mic.store(false, Ordering::Relaxed);
                    update(&ui, |w| {
                        w.set_in_voice(false);
                        w.set_mic_on(false);
                        w.set_voice_status("Voice disconnected.".into());
                    });
                }
                if !join {
                    continue;
                }
                if !state
                    .channels
                    .iter()
                    .any(|c| c.id == channel && c.kind == "voice")
                {
                    status(&ui, "Choose an available voice room first.");
                    continue;
                }
                {
                    #[cfg(not(feature = "p2p-poc"))]
                    let result = api(
                        &client,
                        &session,
                        "/api/voice/join",
                        Some(json!({"channel_id":channel})),
                    );
                    #[cfg(feature = "p2p-poc")]
                    let result: Result<serde_json::Value, String> = Ok(json!({}));
                    match result {
                        Ok(_grant) => {
                            if !start_audio() {
                                update(&ui, |w| {
                                    w.set_voice_status(
                                        "Allow microphone access, then tap Join voice again."
                                            .into(),
                                    )
                                });
                                continue;
                            }
                            mic.store(false, Ordering::Relaxed);
                            #[cfg(not(feature = "p2p-poc"))]
                            let config = walkie_voice::VoiceConfig {
                                relay_url: _grant["relay_url"].as_str().unwrap_or_default().into(),
                                token: _grant["token"].as_str().unwrap_or_default().into(),
                                identity: _grant["identity"].as_str().unwrap_or_default().into(),
                            };
                            #[cfg(feature = "p2p-poc")]
                            let config = walkie_voice::p2p_room::RoomConfig {
                                server: session.server.clone(),
                                token: session.token.clone(),
                                channel_id: channel.clone(),
                            };
                            #[cfg(feature = "p2p-poc")]
                            use walkie_voice::p2p_room::spawn as spawn_voice;
                            #[cfg(not(feature = "p2p-poc"))]
                            use walkie_voice::spawn as spawn_voice;
                            let sender = tx.clone();
                            let current = generation;
                            let pcm_room = room.clone();
                            let event_room = room.clone();
                            match spawn_voice(
                                config,
                                move |peer, samples| {
                                    pcm_room.lock().unwrap().audio(current, &peer, &samples);
                                    play_pcm(peer, samples);
                                },
                                move |event| {
                                    event_room.lock().unwrap().event(current, &event);
                                    if !matches!(event, walkie_voice::VoiceStatus::PeerMuted(_, _))
                                    {
                                        let _ = sender.send(Command::VoiceEvent(current, event));
                                    }
                                },
                            ) {
                                Ok(handle) => {
                                    room.lock().unwrap().handle = Some(handle.clone());
                                    install_voice(Some(handle.clone()), mic.clone());
                                    voice = Some(handle);
                                    voice_started = Instant::now();
                                    update(&ui, |w| {
                                        w.set_in_voice(true);
                                        w.set_mic_on(false);
                                        w.set_voice_status("Connecting…".into());
                                    });
                                }
                                Err(_) => {
                                    stop_audio();
                                    update(&ui, |w| {
                                        w.set_voice_status("Couldn't start voice. Check your server configuration.".into())
                                    });
                                }
                            }
                        }
                        Err(e) => update(&ui, move |w| w.set_voice_status(e.into())),
                    }
                }
            }
            Ok(Command::VoiceEvent(id, event)) => {
                if id != generation {
                    continue;
                }
                use walkie_voice::VoiceStatus::*;
                let msg = match event {
                    Connecting => "Connecting…".into(),
                    Connected => {
                        if cfg!(feature = "p2p-poc") {
                            "P2P room joined — waiting for direct peers".into()
                        } else {
                            "Connected".into()
                        }
                    }
                    PeerJoined(_) => {
                        if cfg!(feature = "p2p-poc") {
                            "Direct peer connected".into()
                        } else {
                            "Someone joined.".into()
                        }
                    }
                    PeerLeft(_) => "Someone left.".into(),
                    PeerMuted(_, _) => continue,
                    Error(e) => e,
                    Disconnected => {
                        if let Some(handle) = voice.take() {
                            handle.shutdown();
                        }
                        stop_audio();
                        install_voice(None, mic.clone());
                        mic.store(false, Ordering::Relaxed);
                        update(&ui, |w| {
                            w.set_in_voice(false);
                            w.set_mic_on(false);
                        });
                        "Voice disconnected. Tap Join voice to reconnect.".into()
                    }
                };
                update(&ui, move |w| w.set_voice_status(msg.into()));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(v) = voice {
                    v.shutdown();
                }
                stop_audio();
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if voice.is_some() && voice_started.elapsed() > Duration::from_secs(240) {
            // Rotate the room grant before expiry; never retain revoked access forever.
            let _ = tx.send(Command::RefreshVoice);
            voice_started = Instant::now();
        }
        if !session.token.is_empty() && last_poll.elapsed() >= Duration::from_secs(2) {
            last_poll = Instant::now();
            match api(&client, &session, "/api/state", None) {
                Ok(value) => {
                    if let Ok(next) = serde_json::from_value::<State>(value) {
                        if voice.is_some()
                            && !next
                                .channels
                                .iter()
                                .any(|c| c.id == channel && c.kind == "voice")
                        {
                            generation += 1;
                            room.lock().unwrap().reset(generation);
                            if let Some(handle) = voice.take() {
                                handle.shutdown();
                            }
                            mic.store(false, Ordering::Relaxed);
                            stop_audio();
                            install_voice(None, mic.clone());
                            update(&ui, |w| {
                                w.set_in_voice(false);
                                w.set_mic_on(false);
                                w.set_voice_status("This room is no longer available.".into());
                                w.set_status("Channels updated.".into());
                            });
                        }
                        state = next;
                        let _ = save(&cache_path, &state);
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
                    if e == "Invalid or revoked token" || e == "Authentication required" {
                        generation += 1;
                        room.lock().unwrap().reset(generation);
                        if let Some(v) = voice.take() {
                            v.shutdown();
                        }
                        stop_audio();
                        install_voice(None, mic.clone());
                        mic.store(false, Ordering::Relaxed);
                        session = Session::default();
                        state = State::default();
                        pending = None;
                        let _ = save(&session_path, &session);
                        let _ = save(&cache_path, &state);
                        let _ = save(&pending_path, &pending);
                        update(&ui, |w| {
                            w.set_connected(false);
                            w.set_has_pending(false);
                            w.set_draft("".into());
                            w.set_in_voice(false);
                            w.set_mic_on(false);
                            w.set_settings(false);
                            w.set_messages(ModelRc::default());
                            w.set_status(
                                "Your access changed. Ask your grown-up for a new invite.".into(),
                            );
                        });
                    } else {
                        status(&ui, format!("Offline · {e}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn legacy_cache_upgrades_but_empty_server_channels_stay_empty() {
        let old =
            json!({"self":{"id":"x","name":"Kid","role":"member"},"members":[],"messages":[]});
        let state: State = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(state.channels.len(), 3);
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
}
