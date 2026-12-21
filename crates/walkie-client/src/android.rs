use crate::{AudioStartStatus, Command, Lifetime, FOREGROUND};
use jni::{
    objects::{GlobalRef, JClass, JObject, JShortArray, JValue},
    sys::{jboolean, jint, jlong},
    JavaVM,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use walkie_voice::VoiceHandle;
struct Host {
    lifetime_id: u64,
    shutdown_flag: Arc<AtomicBool>,
    vm: JavaVM,
    activity: GlobalRef,
}
struct ActiveVoice {
    lifetime_id: u64,
    session_id: u64,
    room_name: String,
    handle: VoiceHandle,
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
        let file = env
            .call_method(&activity, "getFilesDir", "()Ljava/io/File;", &[])
            .unwrap()
            .l()
            .unwrap();
        let path = env
            .call_method(file, "getAbsolutePath", "()Ljava/lang/String;", &[])
            .unwrap()
            .l()
            .unwrap();
        let path = jni::objects::JString::from(path);
        let string: String = env.get_string(&path).unwrap().into();
        (global, std::path::PathBuf::from(string))
    };
    let lifetime = Lifetime::new();
    let previous = HOST.lock().unwrap().replace(Arc::new(Host {
        lifetime_id: lifetime.id,
        shutdown_flag: lifetime.shutdown_flag.clone(),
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
        .filter(|h| h.lifetime_id == id && !h.shutdown_flag.load(Ordering::Relaxed))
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
    if host.shutdown_flag.load(Ordering::Relaxed) {
        return None;
    }
    let result = call(&mut env, host.activity.as_obj());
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
        .take_if(|host| host.lifetime_id == lifetime_id);
    COMMAND_TX
        .lock()
        .unwrap()
        .take_if(|(id, _)| *id == lifetime_id);
    drop(removed);
}

fn finish(host: &Host) {
    host.shutdown_flag.store(true, Ordering::Relaxed);
    remove_voice(Some(host.lifetime_id), 0);
    send(Some(host.lifetime_id), Command::Shutdown);
    clear_host(host.lifetime_id);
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

pub fn install_voice(
    lifetime_id: u64,
    session_id: u64,
    room_name: String,
    handle: Option<VoiceHandle>,
    mic: Arc<AtomicBool>,
) -> bool {
    let Some(handle) = handle else {
        remove_voice(Some(lifetime_id), session_id);
        return true;
    };
    let Some(owner) = host(lifetime_id) else {
        handle.shutdown();
        return false;
    };
    {
        let mut slot = VOICE.lock().unwrap();
        if owner.shutdown_flag.load(Ordering::Relaxed) || slot.is_some() {
            handle.shutdown();
            return false;
        }
        *slot = Some(ActiveVoice {
            lifetime_id,
            session_id,
            room_name,
            handle,
            mic,
        });
    }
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
        remove_voice(Some(lifetime_id), session_id);
        return false;
    }
    VOICE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|v| v.session_id == session_id)
}

fn remove_voice(lifetime_id: Option<u64>, session_id: u64) {
    let removed = {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot.as_ref() else {
            return;
        };
        if lifetime_id.is_some_and(|id| id != v.lifetime_id)
            || (session_id != 0 && session_id != v.session_id)
        {
            return;
        }
        // The next join in this Activity reuses the mic atomic.
        v.mic.store(false, Ordering::Relaxed);
        slot.take()
    };
    if let Some(v) = removed {
        v.handle.shutdown();
    }
}

pub fn shutdown_voice(session_id: u64) {
    if session_id != 0 {
        remove_voice(None, session_id);
    }
}

// A concurrent rename/mute can complete its JNI call first. Recheck the
// snapshot after publishing so the last writer always reflects current state.
fn notify(lifetime_id: u64, session_id: u64, mut name: String, mut muted: bool) {
    loop {
        let published = with_activity(lifetime_id, |env, activity| {
            let room = env.new_string(&name)?;
            env.call_method(
                activity,
                "updateVoiceNotification",
                "(JLjava/lang/String;Z)V",
                &[
                    JValue::Long(session_id as jlong),
                    JValue::Object(room.as_ref()),
                    JValue::Bool(muted.into()),
                ],
            )?
            .v()
        });
        if published.is_none() {
            return;
        }
        let slot = VOICE.lock().unwrap();
        let Some(v) = slot.as_ref().filter(|v| v.session_id == session_id) else {
            return;
        };
        let now_muted = !v.mic.load(Ordering::Relaxed);
        if name == v.room_name && muted == now_muted {
            return;
        }
        name = v.room_name.clone();
        muted = now_muted;
    }
}

pub fn set_mic_muted(session_id: Option<u64>, muted: bool) -> Option<(u64, bool)> {
    let (lifetime_id, sid, name) = {
        let slot = VOICE.lock().unwrap();
        let v = slot
            .as_ref()
            .filter(|v| session_id.is_none_or(|id| id == v.session_id))?;
        v.mic.store(!muted, Ordering::Relaxed);
        v.handle.set_muted(muted);
        (v.lifetime_id, v.session_id, v.room_name.clone())
    };
    notify(lifetime_id, sid, name, muted);
    send(Some(lifetime_id), Command::SyncVoiceUi);
    Some((sid, !muted))
}

pub fn update_voice_room_name(lifetime_id: u64, session_id: u64, room_name: &str) {
    let muted = {
        let mut slot = VOICE.lock().unwrap();
        let Some(v) = slot
            .as_mut()
            .filter(|v| v.lifetime_id == lifetime_id && v.session_id == session_id)
        else {
            return;
        };
        v.room_name = room_name.into();
        !v.mic.load(Ordering::Relaxed)
    };
    notify(lifetime_id, session_id, room_name.into(), muted);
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
        .map(|v| v.lifetime_id);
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
    if let Some(v) = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|v| v.session_id == session_id as u64 && v.mic.load(Ordering::Relaxed))
    {
        let _ = v.handle.send_pcm(samples);
    }
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onNetworkChanged(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    if let Some(v) = VOICE.lock().unwrap().as_ref() {
        v.handle.notify_network_change();
    }
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onSetMicMuted(
    _env: jni::JNIEnv,
    _class: JClass,
    sid: jlong,
    muted: jboolean,
) {
    set_mic_muted(Some(sid as u64), muted != 0);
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
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onActivityResumed(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    FOREGROUND.store(true, Ordering::Relaxed);
    send(None, Command::SyncVoiceUi);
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
