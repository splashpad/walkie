use jni::{
    objects::{GlobalRef, JClass, JObject, JShortArray, JValue},
    sys::jint,
    JavaVM,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use walkie_voice::VoiceHandle;
struct Host {
    vm: JavaVM,
    activity: GlobalRef,
}
static HOST: OnceLock<Host> = OnceLock::new();
static VOICE: Mutex<Option<(VoiceHandle, Arc<AtomicBool>)>> = Mutex::new(None);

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
    let _ = HOST.set(Host { vm, activity });
    slint::android::init(app).expect("Android UI backend");
    crate::run(path);
}
pub fn install_voice(handle: Option<VoiceHandle>, mic: Arc<AtomicBool>) {
    let installing = handle.is_some();
    *VOICE.lock().unwrap() = handle.map(|h| (h, mic));
    if installing {
        let active = HOST
            .get()
            .and_then(|host| {
                let mut env = host.vm.attach_current_thread().ok()?;
                let result = env
                    .call_method(host.activity.as_obj(), "isAudioRunning", "()Z", &[])
                    .and_then(|v| v.z());
                if result.is_err() {
                    let _ = env.exception_clear();
                }
                result.ok()
            })
            .unwrap_or(false);
        if !active {
            shutdown_voice();
        }
    }
}
pub fn start_audio() -> bool {
    let Some(host) = HOST.get() else {
        return false;
    };
    let Ok(mut env) = host.vm.attach_current_thread() else {
        return false;
    };
    let result = env
        .call_method(host.activity.as_obj(), "startAudio", "()Z", &[])
        .and_then(|v| v.z());
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result.unwrap_or(false)
}
pub fn shutdown_voice() {
    if let Some((voice, mic)) = VOICE.lock().unwrap().as_ref() {
        mic.store(false, Ordering::Relaxed);
        voice.shutdown();
    }
}
pub fn stop_audio() {
    if let Some(host) = HOST.get() {
        if let Ok(mut env) = host.vm.attach_current_thread() {
            if env
                .call_method(host.activity.as_obj(), "stopAudio", "()V", &[])
                .is_err()
            {
                let _ = env.exception_clear();
            }
        }
    }
}
pub fn copy_to_clipboard(text: &str) -> bool {
    let Some(host) = HOST.get() else {
        return false;
    };
    let Ok(mut env) = host.vm.attach_current_thread() else {
        return false;
    };
    let Ok(value) = env.new_string(text) else {
        return false;
    };
    let result = env
        .call_method(
            host.activity.as_obj(),
            "copyToClipboard",
            "(Ljava/lang/String;)Z",
            &[JValue::Object(value.as_ref())],
        )
        .and_then(|v| v.z());
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result.unwrap_or(false)
}
pub fn play_pcm(peer: String, samples: Vec<i16>) {
    let Some(host) = HOST.get() else {
        return;
    };
    let Ok(mut env) = host.vm.attach_current_thread() else {
        return;
    };
    let Ok(array) = env.new_short_array(samples.len() as i32) else {
        return;
    };
    if env.set_short_array_region(&array, 0, &samples).is_err() {
        return;
    }
    let Ok(peer) = env.new_string(peer) else {
        return;
    };
    if env
        .call_method(
            host.activity.as_obj(),
            "receivePcm",
            "(Ljava/lang/String;[S)V",
            &[
                JValue::Object(peer.as_ref()),
                JValue::Object(array.as_ref()),
            ],
        )
        .is_err()
    {
        let _ = env.exception_clear();
    }
}
#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onPcm(
    env: jni::JNIEnv,
    _class: JClass,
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
    if let Some((voice, mic)) = VOICE.lock().unwrap().as_ref() {
        if mic.load(Ordering::Relaxed) {
            let _ = voice.send_pcm(samples);
        }
    }
}
#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onBackground(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    if let Some((voice, mic)) = VOICE.lock().unwrap().as_ref() {
        mic.store(false, Ordering::Relaxed);
        voice.shutdown();
    }
}

#[no_mangle]
pub extern "system" fn Java_io_splashpad_walkie_WalkieActivity_onNetworkChanged(
    _env: jni::JNIEnv,
    _class: JClass,
) {
    let voice = VOICE
        .lock()
        .unwrap()
        .as_ref()
        .map(|(voice, _)| voice.clone());
    if let Some(voice) = voice {
        voice.notify_network_change();
    }
}
