use crate::{AudioStartStatus, Command, Lifetime, WorkerUi, FOREGROUND};
use jni::{
    objects::{GlobalRef, JClass, JObject, JShortArray, JValue},
    sys::{jboolean, jint, jlong},
    JavaVM,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use walkie_voice::{VoiceHandle, VoiceStatus};

// Keep in sync with WalkieVoiceEngine. Java owns STARTING until installation.
const PHASE_CONNECTING: i32 = 1;
const PHASE_CONNECTED: i32 = 2;
const PHASE_INTERRUPTED: i32 = 3;

struct Host {
    lifetime: Lifetime,
    vm: JavaVM,
    activity: GlobalRef,
}
struct ActiveVoice {
    ui: WorkerUi,
    join_gen: u64,
    phase: i32,
    session_id: u64,
    room_name: String,
    handle: Option<VoiceHandle>,
    mic: Arc<AtomicBool>,
}

static HOST: Mutex<Option<Arc<Host>>> = Mutex::new(None);
static VOICE: Mutex<Option<ActiveVoice>> = Mutex::new(None);
static COMMAND_TX: Mutex<Option<(u64, mpsc::Sender<Command>)>> = Mutex::new(None);

#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("Walkie"),
    );
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.expect("Android VM");
    let (activity, path) = {
        let mut env = vm.attach_current_thread().expect("JNI attach");
        let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
        let global = env.new_global_ref(&activity).expect("activity reference");
        env.with_local_frame(16, |env| -> jni::errors::Result<_> {
            let file = env
                .call_method(&activity, "getFilesDir", "()Ljava/io/File;", &[])?
                .l()?;
            let path = env
                .call_method(file, "getAbsolutePath", "()Ljava/lang/String;", &[])?
                .l()?;
            let path = jni::objects::JString::from(path);
            let string: String = env.get_string(&path)?.into();
            Ok((global, std::path::PathBuf::from(string)))
        })
        .expect("Walkie files directory")
    };
    let lifetime = Lifetime::new();
    let previous = HOST.lock().unwrap().replace(Arc::new(Host {
        lifetime: lifetime.clone(),
        vm,
        activity,
    }));
    if let Some(old) = previous {
        finish(&old);
    }
    slint::android::init(app).expect("Android UI backend");
    crate::run_with_lifetime(path, lifetime);
}

fn host(id: u64) -> Option<Arc<Host>> {
    HOST.lock()
        .unwrap()
        .as_ref()
        .filter(|h| h.lifetime.id == id && !h.lifetime.stopped())
        .cloned()
}

// Attaching, calling Java and dropping the last GlobalRef can all enter the VM.
// Never perform any of them under a shared state lock.
fn with_activity<T>(
    id: u64,
    call: impl FnOnce(&mut jni::JNIEnv, &JObject) -> jni::errors::Result<T>,
) -> Option<T> {
    let host = host(id)?;
    let mut env = host.vm.attach_current_thread().ok()?;
    if host.lifetime.stopped() {
        return None;
    }
    let result = env.with_local_frame(16, |env| call(env, host.activity.as_obj()));
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result.ok()
}

pub fn register_worker(lifetime: &Lifetime, tx: mpsc::Sender<Command>) {
    let mut slot = COMMAND_TX.lock().unwrap();
    if !lifetime.stopped() && slot.as_ref().is_none_or(|(id, _)| *id <= lifetime.id) {
        *slot = Some((lifetime.id, tx));
    }
}

fn send(id: Option<u64>, command: Command) {
    if let Some((_, tx)) = COMMAND_TX
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(current, _)| id.is_none_or(|id| id == *current))
    {
        let _ = tx.send(command);
    }
}

pub fn clear_host(lifetime_id: u64) {
    let removed = HOST
        .lock()
        .unwrap()
        .take_if(|host| host.lifetime.id == lifetime_id);
    COMMAND_TX
        .lock()
        .unwrap()
        .take_if(|(id, _)| *id == lifetime_id);
    drop(removed);
}

fn finish(host: &Host) {
    host.lifetime.stop();
    remove_voice(Some(host.lifetime.id), 0);
    send(Some(host.lifetime.id), Command::Shutdown);
    clear_host(host.lifetime.id);
}

pub fn start_audio(lifetime_id: u64, session_id: u64, room_name: &str) -> AudioStartStatus {
    let result = with_activity(lifetime_id, |env, activity| {
        let name = env.new_string(room_name)?;
        env.call_method(
            activity,
            "startAudio",
            "(JLjava/lang/String;)I",
            &[
                JValue::Long(session_id as jlong),
                JValue::Object(name.as_ref()),
            ],
        )?
        .i()
    });
    AudioStartStatus::from_code(result.unwrap_or(4))
}

pub fn stop_audio(lifetime_id: u64, session_id: u64) {
    with_activity(lifetime_id, |env, activity| {
        env.call_method(
            activity,
            "stopAudio",
            "(J)V",
            &[JValue::Long(session_id as jlong)],
        )?
        .v()
    });
}

pub fn cancel_voice(lifetime_id: u64) {
    remove_voice(Some(lifetime_id), 0);
    stop_audio(lifetime_id, 0);
}

// Leave is already actionable during service promotion. Register its owner
// before entering Java so it can cancel even a blocked device setup.
pub fn prepare_voice(
    ui: &WorkerUi,
    join_gen: u64,
    session_id: u64,
    room_name: &str,
    mic: Arc<AtomicBool>,
) -> bool {
    let mut slot = VOICE.lock().unwrap();
    if !ui.lifetime.owns_join(join_gen) || slot.is_some() {
        return false;
    }
    *slot = Some(ActiveVoice {
        ui: ui.clone(),
        join_gen,
        phase: PHASE_CONNECTING,
        session_id,
        room_name: room_name.into(),
        handle: None,
        mic,
    });
    true
}

pub fn install_voice(lifetime_id: u64, session_id: u64, handle: VoiceHandle) -> bool {
    let running = with_activity(lifetime_id, |env, activity| {
        env.call_method(
            activity,
            "isAudioRunning",
            "(J)Z",
            &[JValue::Long(session_id as jlong)],
        )?
        .z()
    });
    if running != Some(true) {
        return false;
    }
    {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot.as_mut().filter(|v| {
            v.session_id == session_id
                && v.ui.lifetime.id == lifetime_id
                && v.ui.lifetime.owns_join(v.join_gen)
        }) else {
            return false;
        };
        v.handle = Some(handle);
    }
    refresh_voice_notification(session_id);
    true
}

fn remove_voice(lifetime_id: Option<u64>, session_id: u64) {
    let removed = {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot.as_ref() else {
            return;
        };
        if lifetime_id.is_some_and(|id| id != v.ui.lifetime.id)
            || (session_id != 0 && session_id != v.session_id)
        {
            return;
        }
        // The next join in this Activity reuses the mic atomic.
        v.mic.store(false, Ordering::Release);
        slot.take()
    };
    if let Some(v) = removed {
        if let Some(handle) = v.handle {
            handle.shutdown();
        }
        v.ui.lifetime.finish_join(v.join_gen);
        let lifetime = v.ui.lifetime.clone();
        let ended = v.join_gen + 1;
        crate::update(&v.ui, move |w| {
            if lifetime.join_generation.load(Ordering::Acquire) == ended {
                w.set_joining_voice(false);
                w.set_in_voice(false);
                w.set_mic_on(false);
                w.set_participants(slint::ModelRc::default());
                w.set_voice_status("Voice disconnected.".into());
            }
        });
    }
}

pub fn shutdown_voice(session_id: u64) {
    if session_id != 0 {
        remove_voice(None, session_id);
    }
}

pub fn voice_status(session_id: u64, event: &VoiceStatus) {
    let phase = match event {
        VoiceStatus::Connected | VoiceStatus::PeerJoined(_) => PHASE_CONNECTED,
        VoiceStatus::Interrupted => PHASE_INTERRUPTED,
        _ => return,
    };
    {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot.as_mut().filter(|v| v.session_id == session_id) else {
            return;
        };
        if v.phase == phase || (phase == PHASE_INTERRUPTED && v.phase == PHASE_CONNECTING) {
            return;
        }
        v.phase = phase;
    }
    refresh_voice_notification(session_id);
}

// Snapshot without holding VOICE across JNI. Repeat if a concurrent change
// was published first, including a phase transition during installation.
fn refresh_voice_notification(session_id: u64) {
    let snapshot = || {
        let slot = VOICE.lock().unwrap();
        let v = slot
            .as_ref()
            .filter(|v| v.session_id == session_id && v.handle.is_some())?;
        Some((
            v.ui.lifetime.id,
            v.room_name.clone(),
            !v.mic.load(Ordering::Acquire),
            v.phase,
        ))
    };
    while let Some((id, name, muted, phase)) = snapshot() {
        let published = with_activity(id, |env, activity| {
            let room = env.new_string(&name)?;
            env.call_method(
                activity,
                "updateVoiceNotification",
                "(JLjava/lang/String;ZI)V",
                &[
                    JValue::Long(session_id as jlong),
                    JValue::Object(room.as_ref()),
                    JValue::Bool(muted.into()),
                    JValue::Int(phase),
                ],
            )?
            .v()
        });
        if published.is_none() || snapshot() == Some((id, name, muted, phase)) {
            break;
        }
    }
}

fn sync_voice_ui() {
    let Some((ui, sid, generation)) = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .map(|v| (v.ui.clone(), v.session_id, v.join_gen))
    else {
        return;
    };
    crate::update(&ui, move |w| {
        let Some(enabled) = VOICE
            .lock()
            .unwrap()
            .as_ref()
            .filter(|v| {
                v.session_id == sid && v.handle.is_some() && v.ui.lifetime.owns_join(generation)
            })
            .map(|v| v.mic.load(Ordering::Acquire))
        else {
            return;
        };
        w.set_joining_voice(false);
        w.set_in_voice(true);
        w.set_mic_on(enabled);
    });
}

pub fn set_mic_muted(session_id: u64, muted: bool) -> Option<(u64, bool)> {
    let sid = {
        let slot = VOICE.lock().unwrap();
        let v = slot
            .as_ref()
            .filter(|v| session_id == v.session_id && v.ui.lifetime.owns_join(v.join_gen))?;
        let handle = v.handle.as_ref()?;
        v.mic.store(!muted, Ordering::Release);
        handle.set_muted(muted);
        v.session_id
    };
    sync_voice_ui();
    refresh_voice_notification(sid);
    Some((sid, !muted))
}

pub fn update_voice_room_name(lifetime_id: u64, session_id: u64, room_name: &str) {
    {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot
            .as_mut()
            .filter(|v| v.ui.lifetime.id == lifetime_id && v.session_id == session_id)
        else {
            return;
        };
        v.room_name = room_name.into();
    }
    refresh_voice_notification(session_id);
}

pub fn copy_to_clipboard(lifetime_id: u64, text: &str) -> bool {
    with_activity(lifetime_id, |env, activity| {
        let value = env.new_string(text)?;
        env.call_method(
            activity,
            "copyToClipboard",
            "(Ljava/lang/String;)Z",
            &[JValue::Object(value.as_ref())],
        )?
        .z()
    })
    .unwrap_or(false)
}

pub fn play_pcm(session_id: u64, peer: String, samples: Vec<i16>) {
    let id = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|v| v.session_id == session_id)
        .map(|v| v.ui.lifetime.id);
    let Some(id) = id else {
        return;
    };
    with_activity(id, |env, activity| {
        let array = env.new_short_array(samples.len() as i32)?;
        env.set_short_array_region(&array, 0, &samples)?;
        let peer = env.new_string(peer)?;
        env.call_method(
            activity,
            "receivePcm",
            "(JLjava/lang/String;[S)V",
            &[
                JValue::Long(session_id as jlong),
                JValue::Object(peer.as_ref()),
                JValue::Object(array.as_ref()),
            ],
        )?
        .v()
    });
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onPcm(
    env: jni::JNIEnv,
    _class: JClass,
    session_id: jlong,
    array: JShortArray,
    count: jint,
) {
    if count != 320 {
        return;
    }
    let mut samples = vec![0i16; 320];
    if env.get_short_array_region(&array, 0, &mut samples).is_err() {
        return;
    }
    if let Some(handle) = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|v| v.session_id == session_id as u64 && v.mic.load(Ordering::Acquire))
        .and_then(|v| v.handle.as_ref())
    {
        let _ = handle.send_pcm(samples);
    }
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onNetworkChanged(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    if let Some(handle) = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|v| v.handle.as_ref())
    {
        handle.notify_network_change();
    }
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onSetMicMuted(
    _env: jni::JNIEnv,
    _class: JClass,
    sid: jlong,
    muted: jboolean,
) {
    set_mic_muted(sid as u64, muted != 0);
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onLeaveVoice(
    _env: jni::JNIEnv,
    _class: JClass,
    sid: jlong,
) {
    shutdown_voice(sid as u64);
    send(None, Command::LeaveVoice(sid as u64));
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onAudioLost(
    _env: jni::JNIEnv,
    _class: JClass,
    sid: jlong,
) {
    shutdown_voice(sid as u64);
    send(None, Command::AudioLost(sid as u64));
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_isVoiceSessionValid(
    _env: jni::JNIEnv,
    _class: JClass,
    sid: jlong,
) -> jboolean {
    let valid = sid > 0
        && VOICE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|v| v.session_id == sid as u64 && v.ui.lifetime.owns_join(v.join_gen));
    jboolean::from(valid)
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onActivityResumed(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    FOREGROUND.store(true, Ordering::Relaxed);
    sync_voice_ui();
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onActivityPaused(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    FOREGROUND.store(false, Ordering::Relaxed);
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onActivityDestroyed(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    let current = HOST.lock().unwrap().clone();
    if let Some(host) = current {
        finish(&host);
    }
}
