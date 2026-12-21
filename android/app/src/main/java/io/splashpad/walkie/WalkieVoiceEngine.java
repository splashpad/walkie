package io.splashpad.walkie;

import android.Manifest;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.media.*;
import android.media.audiofx.AcousticEchoCanceler;
import android.net.*;
import android.net.wifi.WifiManager;
import android.os.*;
import android.util.Log;
import java.lang.ref.WeakReference;
import java.util.*;
import java.util.concurrent.*;
import java.util.concurrent.atomic.AtomicBoolean;

/** Process-wide owner of one explicitly joined voice room. */
public final class WalkieVoiceEngine {
    public static final int START_OK = 0;
    public static final int START_PERMISSION_REQUESTED = 1;
    public static final int START_NOT_FOREGROUND = 2;
    public static final int START_FGS_DENIED = 3;
    public static final int START_AUDIO_FAILED = 4;
    public static final int START_CANCELLED = 5;
    private static final int REQ_MIC = 10, REQ_NOTIFICATIONS = 11;
    private static final String TAG = "Walkie";
    private static WalkieVoiceEngine instance;

    static synchronized WalkieVoiceEngine get(Context context) {
        if (instance == null) instance = new WalkieVoiceEngine(context.getApplicationContext());
        return instance;
    }

    private final Context appContext;
    private final Handler main = new Handler(Looper.getMainLooper());
    // Device setup, route changes and release run in submission order. A new join
    // cannot acquire audio mode until the previous session has released it.
    private final ExecutorService devices = Executors.newSingleThreadExecutor(
            r -> new Thread(r, "walkie-devices"));

    private enum State { IDLE, STARTING, ACTIVE, STOPPING }
    private State state = State.IDLE;
    private AudioSession current;
    private WeakReference<WalkieActivity> activity = new WeakReference<>(null);
    private boolean foreground;
    // WalkieActivity loads libwalkie before attaching. A service created from
    // a stale PendingIntent in a fresh process has no native room or UI.
    private volatile boolean nativeReady;

    private WalkieVoiceEngine(Context context) { appContext = context; }

    synchronized void attachActivity(WalkieActivity owner) {
        if (current != null && activity.get() != owner) stopLocked(current);
        activity = new WeakReference<>(owner);
        nativeReady = true;
        foreground = false;
    }

    boolean setForeground(WalkieActivity owner, boolean visible) {
        synchronized (this) {
            if (activity.get() != owner) return false;
            foreground = visible;
        }
        updateNetwork();
        return true;
    }

    boolean detachActivity(WalkieActivity owner) {
        if (!setForeground(owner, false)) return false;
        activity.clear();
        return true;
    }

    synchronized void stopForActivity(WalkieActivity owner, long sid) {
        if (activity.get() == owner) stopAudio(sid);
    }

    private synchronized boolean visible(WalkieActivity owner) {
        return foreground && activity.get() == owner;
    }

    private boolean missing(String permission) {
        return appContext.checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED;
    }

    private boolean requestPermissions(WalkieActivity owner) {
        boolean mic = missing(Manifest.permission.RECORD_AUDIO);
        boolean notify = false;
        if (Build.VERSION.SDK_INT >= 33 && missing(Manifest.permission.POST_NOTIFICATIONS)) {
            SharedPreferences prefs = appContext.getSharedPreferences("walkie_prefs", Context.MODE_PRIVATE);
            notify = !prefs.getBoolean("asked_notifications", false);
            if (notify) prefs.edit().putBoolean("asked_notifications", true).apply();
        }
        if (mic || notify) {
            String[] permissions = mic && notify
                    ? new String[]{Manifest.permission.RECORD_AUDIO, Manifest.permission.POST_NOTIFICATIONS}
                    : new String[]{mic ? Manifest.permission.RECORD_AUDIO : Manifest.permission.POST_NOTIFICATIONS};
            main.post(() -> {
                if (activity.get() == owner && !owner.isFinishing() && !owner.isDestroyed()) {
                    owner.requestPermissions(permissions, mic ? REQ_MIC : REQ_NOTIFICATIONS);
                }
            });
        }
        return mic;
    }

    // Rust worker only. Never wait for the main looper or device I/O under the monitor.
    int startAudio(WalkieActivity owner, long sid, String room) {
        if (!visible(owner) || Looper.myLooper() == Looper.getMainLooper()) return START_NOT_FOREGROUND;
        if (requestPermissions(owner)) return START_PERMISSION_REQUESTED;
        AudioSession session = new AudioSession(sid, room);
        synchronized (this) {
            // A notification prompt can pause the initiating activity.
            if (activity.get() != owner) return START_CANCELLED;
            if (current != null) stopLocked(current);
            current = session;
            state = State.STARTING;
        }
        main.post(this::updateNetwork);
        try {
            appContext.startForegroundService(new Intent(appContext, WalkieVoiceService.class)
                    .setAction(WalkieVoiceService.ACTION_START)
                    .putExtra(WalkieVoiceService.EXTRA_SESSION_ID, sid));
        } catch (SecurityException | IllegalStateException e) {
            Log.w(TAG, "Microphone service start denied", e);
            return abort(session, START_FGS_DENIED);
        }
        try {
            boolean acknowledged = session.promotion.await(5, TimeUnit.SECONDS);
            Future<?> setup;
            synchronized (this) {
                if (current != session) return START_CANCELLED;
                if (!acknowledged || session.service == null) return abort(session, START_FGS_DENIED);
                setup = devices.submit(session::open);
            }
            setup.get();
            synchronized (this) {
                if (current != session) return START_CANCELLED;
                state = State.ACTIVE;
            }
            main.post(this::updateNetwork);
            refreshNotification();
            return START_OK;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return abort(session, START_CANCELLED);
        } catch (ExecutionException e) {
            Log.w(TAG, "Audio initialization failed", e.getCause());
            return abort(session, START_AUDIO_FAILED);
        }
    }

    private synchronized int abort(AudioSession session, int reason) {
        if (current != session) return START_CANCELLED;
        stopLocked(session);
        return reason;
    }

    synchronized boolean onServicePromoted(WalkieVoiceService service, long sid, int startId) {
        if (!matches(sid) || state != State.STARTING) return false;
        current.service = service;
        current.promotion.countDown();
        return true;
    }

    synchronized void onServiceStartFailed(long sid) {
        if (matches(sid) && state == State.STARTING) current.promotion.countDown();
    }

    synchronized boolean matches(long sid) {
        return nativeReady && current != null && current.sessionId == sid;
    }

    synchronized boolean isAudioRunning(long sid) {
        return state == State.ACTIVE && matches(sid);
    }

    synchronized void stopAudio(long sid) {
        if (current != null && (sid == 0 || matches(sid))) stopLocked(current);
    }

    private void stopLocked(AudioSession session) {
        state = State.STOPPING;
        current = null;
        session.active.set(false);
        session.promotion.countDown();
        // An unacknowledged start must still promote, then reject its stale ID.
        if (session.service != null) main.post(() -> session.service.stopIfMatching(session.sessionId));
        main.post(this::updateNetwork);
        devices.execute(() -> {
            session.close();
            synchronized (this) {
                if (current == null) state = State.IDLE;
            }
        });
    }

    void stopAllOnActivityDestroy() { stopAudio(0); }
    void leaveFromNotification(long sid) { leave(sid, false); }
    void leaveFromTaskRemoved(long sid) { leave(sid, false); }
    void onServiceDestroyed(long sid) { leave(sid, false); }
    private void onAudioThreadFailed(long sid) { leave(sid, true); }

    private void leave(long sid, boolean lost) {
        synchronized (this) {
            if (!matches(sid)) return;
            stopLocked(current);
        }
        devices.execute(() -> {
            if (lost) WalkieActivity.onAudioLost(sid);
            else WalkieActivity.onLeaveVoice(sid);
        });
    }

    void receivePcm(long sid, String peer, short[] pcm) {
        AudioSession session;
        synchronized (this) {
            if (!isAudioRunning(sid) || pcm.length != 320) return;
            session = current;
        }
        synchronized (session.peers) {
            if (!session.peers.containsKey(peer) && session.peers.size() >= 32) return;
            ArrayDeque<short[]> queue = session.peers.computeIfAbsent(peer, k -> new ArrayDeque<>());
            while (queue.size() >= 3) queue.pollFirst();
            queue.addLast(pcm);
            session.lastSeen.put(peer, SystemClock.elapsedRealtime());
        }
    }

    static final class Notice {
        final String room;
        final boolean muted, silenced;
        Notice(String room, boolean muted, boolean silenced) {
            this.room = room;
            this.muted = muted;
            this.silenced = silenced;
        }
    }

    synchronized Notice notice(long sid) {
        return matches(sid) ? new Notice(current.room, current.muted, current.silenced)
                : new Notice(null, true, false);
    }

    synchronized void updateVoiceNotification(long sid, String room, boolean muted) {
        if (!matches(sid)) return;
        current.room = room;
        current.muted = muted;
        refreshNotification();
    }

    private synchronized void setSilenced(AudioSession session, boolean silenced) {
        if (current != session || session.silenced == silenced) return;
        session.silenced = silenced;
        refreshNotification();
    }

    void refreshNotification() {
        main.post(() -> {
            WalkieVoiceService service;
            long sid;
            synchronized (this) {
                if (current == null || current.service == null) return;
                service = current.service;
                sid = current.sessionId;
            }
            service.refresh(sid, notice(sid));
        });
    }

    // Main looper only, including callbacks and the debounce timer.
    private ConnectivityManager networks;
    private synchronized boolean needsNetwork() { return foreground || current != null; }
    private final Runnable refreshNetwork = () -> {
        if (nativeReady && needsNetwork()) WalkieActivity.onNetworkChanged();
    };
    private final ConnectivityManager.NetworkCallback networkCallback =
            new ConnectivityManager.NetworkCallback() {
        private void refresh() {
            main.removeCallbacks(refreshNetwork);
            if (needsNetwork()) main.postDelayed(refreshNetwork, 250);
        }
        @Override public void onAvailable(Network network) { refresh(); }
        @Override public void onLost(Network network) { refresh(); }
        @Override public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) { refresh(); }
        @Override public void onLinkPropertiesChanged(Network network, LinkProperties link) { refresh(); }
    };

    private void updateNetwork() {
        if (needsNetwork()) {
            if (networks != null) return;
            try {
                ConnectivityManager manager = appContext.getSystemService(ConnectivityManager.class);
                manager.registerDefaultNetworkCallback(networkCallback, main);
                networks = manager;
            } catch (RuntimeException e) {
                Log.w(TAG, "Network callback unavailable", e);
            }
        } else {
            main.removeCallbacks(refreshNetwork);
            if (networks != null) safely(() -> networks.unregisterNetworkCallback(networkCallback));
            networks = null;
        }
    }

    private static void safely(Runnable action) {
        try { action.run(); }
        catch (RuntimeException e) { Log.w(TAG, "Audio device operation failed", e); }
    }

    private final class AudioSession {
        final long sessionId;
        final CountDownLatch promotion = new CountDownLatch(1);
        final AtomicBoolean active = new AtomicBoolean(true);
        final Map<String, ArrayDeque<short[]>> peers = new HashMap<>();
        final Map<String, Long> lastSeen = new HashMap<>();
        String room;
        boolean muted = true, silenced;
        WalkieVoiceService service;

        AudioManager manager;
        AudioFocusRequest focus;
        PowerManager.WakeLock wake;
        WifiManager.WifiLock wifi;
        boolean ownsAudioMode, ownsRoute, previousSpeaker;
        AudioDeviceInfo previousDevice;
        AudioDeviceCallback routes;
        AudioManager.AudioRecordingCallback recording;
        AudioRecord recorder;
        AudioTrack player;
        AcousticEchoCanceler echoCanceler;
        Thread captureThread, playbackThread;

        AudioSession(long sid, String room) {
            sessionId = sid;
            this.room = room;
        }

        void open() {
            if (!active.get()) return;
            manager = appContext.getSystemService(AudioManager.class);
            AudioAttributes speech = new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build();
            focus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
                    .setAudioAttributes(speech)
                    .setOnAudioFocusChangeListener(change -> { /* Games may take focus. */ }, main)
                    .build();
            if (manager.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                Log.w(TAG, "Audio focus denied, checking recording availability");
            }
            wake = appContext.getSystemService(PowerManager.class)
                    .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "walkie:voice");
            wake.setReferenceCounted(false);
            wake.acquire();
            safely(() -> {
                int mode = Build.VERSION.SDK_INT >= 34 ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                        : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
                wifi = appContext.getSystemService(WifiManager.class).createWifiLock(mode, "walkie:voice");
                wifi.setReferenceCounted(false);
                wifi.acquire();
            });
            if (Build.VERSION.SDK_INT >= 31) previousDevice = manager.getCommunicationDevice();
            else previousSpeaker = manager.isSpeakerphoneOn();
            manager.setMode(AudioManager.MODE_IN_COMMUNICATION);
            ownsAudioMode = true;
            route();
            routes = new AudioDeviceCallback() {
                private void changed() {
                    devices.execute(() -> { if (active.get()) safely(AudioSession.this::route); });
                }
                @Override public void onAudioDevicesAdded(AudioDeviceInfo[] added) { changed(); }
                @Override public void onAudioDevicesRemoved(AudioDeviceInfo[] removed) { changed(); }
            };
            manager.registerAudioDeviceCallback(routes, main);
            if (!active.get()) return;

            int format = AudioFormat.ENCODING_PCM_16BIT;
            int input = AudioFormat.CHANNEL_IN_MONO, output = AudioFormat.CHANNEL_OUT_MONO;
            recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, 16000, input,
                    format, Math.max(3200, AudioRecord.getMinBufferSize(16000, input, format)));
            if (recorder.getState() != AudioRecord.STATE_INITIALIZED) throw new IllegalStateException("No microphone");
            int audioId = recorder.getAudioSessionId();
            if (Build.VERSION.SDK_INT >= 29) {
                recording = new AudioManager.AudioRecordingCallback() {
                    @Override public void onRecordingConfigChanged(List<AudioRecordingConfiguration> configs) {
                        for (AudioRecordingConfiguration config : configs) {
                            if (config.getClientAudioSessionId() == audioId) {
                                setSilenced(AudioSession.this, config.isClientSilenced());
                                return;
                            }
                        }
                    }
                };
                manager.registerAudioRecordingCallback(recording, main);
            }
            safely(() -> {
                if (AcousticEchoCanceler.isAvailable()) {
                    echoCanceler = AcousticEchoCanceler.create(audioId);
                    if (echoCanceler != null) echoCanceler.setEnabled(true);
                }
            });
            player = new AudioTrack.Builder().setAudioAttributes(speech)
                    .setAudioFormat(new AudioFormat.Builder().setSampleRate(16000)
                            .setChannelMask(output).setEncoding(format).build())
                    .setBufferSizeInBytes(Math.max(1920, AudioTrack.getMinBufferSize(16000, output, format)))
                    .setTransferMode(AudioTrack.MODE_STREAM).build();
            if (player.getState() != AudioTrack.STATE_INITIALIZED) throw new IllegalStateException("No output");
            if (!active.get()) return;
            player.play();
            recorder.startRecording();
            if (recorder.getRecordingState() != AudioRecord.RECORDSTATE_RECORDING
                    || player.getPlayState() != AudioTrack.PLAYSTATE_PLAYING) {
                throw new IllegalStateException("Audio device did not start");
            }
            captureThread = audioThread("walkie-microphone", this::capture);
            playbackThread = audioThread("walkie-speaker", this::playback);
            captureThread.start();
            playbackThread.start();
        }

        boolean headset(AudioDeviceInfo device) {
            switch (device.getType()) {
                case AudioDeviceInfo.TYPE_WIRED_HEADSET:
                case AudioDeviceInfo.TYPE_WIRED_HEADPHONES:
                case AudioDeviceInfo.TYPE_USB_DEVICE:
                case AudioDeviceInfo.TYPE_USB_HEADSET:
                case AudioDeviceInfo.TYPE_BLUETOOTH_SCO:
                case AudioDeviceInfo.TYPE_BLUETOOTH_A2DP:
                case AudioDeviceInfo.TYPE_BLE_HEADSET:
                case AudioDeviceInfo.TYPE_HEARING_AID:
                    return true;
                default: return false;
            }
        }

        void route() {
            if (Build.VERSION.SDK_INT >= 31) {
                AudioDeviceInfo target = null;
                for (AudioDeviceInfo device : manager.getAvailableCommunicationDevices()) {
                    if (headset(device)) {
                        if (previousDevice != null && device.getId() == previousDevice.getId()) {
                            target = device;
                            break;
                        }
                        if (target == null || !headset(target)) target = device;
                    } else if (target == null && device.getType() == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER) {
                        target = device;
                    }
                }
                if (target != null && manager.setCommunicationDevice(target)) ownsRoute = true;
            } else {
                boolean speaker = true;
                for (AudioDeviceInfo device : manager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                    if (headset(device)) { speaker = false; break; }
                }
                if (manager.isSpeakerphoneOn() != speaker) {
                    manager.setSpeakerphoneOn(speaker);
                    ownsRoute = true;
                }
            }
        }

        Thread audioThread(String name, Runnable loop) {
            return new Thread(() -> {
                try {
                    android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_AUDIO);
                    loop.run();
                } catch (RuntimeException e) {
                    Log.w(TAG, "Audio stream interrupted", e);
                } finally {
                    if (active.get()) devices.execute(() -> onAudioThreadFailed(sessionId));
                }
            }, name);
        }

        void capture() {
            short[] frame = new short[320];
            int offset = 0;
            while (active.get()) {
                int n = recorder.read(frame, offset, 320 - offset, AudioRecord.READ_BLOCKING);
                if (n < 0) break;
                offset += n;
                if (offset == 320 && active.get()) {
                    WalkieActivity.onPcm(sessionId, frame, 320);
                    offset = 0;
                }
            }
        }

        void playback() {
            int[] sum = new int[320];
            short[] mixed = new short[320];
            while (active.get()) {
                Arrays.fill(sum, 0);
                synchronized (peers) {
                    long cutoff = SystemClock.elapsedRealtime() - 2000;
                    Iterator<Map.Entry<String, ArrayDeque<short[]>>> it = peers.entrySet().iterator();
                    while (it.hasNext()) {
                        Map.Entry<String, ArrayDeque<short[]>> entry = it.next();
                        if (lastSeen.get(entry.getKey()) < cutoff) {
                            lastSeen.remove(entry.getKey());
                            it.remove();
                            continue;
                        }
                        short[] frame = entry.getValue().pollFirst();
                        if (frame != null) for (int i = 0; i < 320; i++) sum[i] += frame[i];
                    }
                }
                for (int i = 0; i < 320; i++) mixed[i] = (short)Math.max(-32768, Math.min(32767, sum[i]));
                int offset = 0;
                while (offset < 320 && active.get()) {
                    int n = player.write(mixed, offset, 320 - offset, AudioTrack.WRITE_BLOCKING);
                    if (n < 0) return;
                    offset += n;
                }
            }
        }

        void close() {
            if (recorder != null) safely(recorder::stop);
            if (player != null) {
                safely(player::pause);
                safely(player::flush);
            }
            for (Thread thread : new Thread[]{captureThread, playbackThread}) {
                if (thread == null) continue;
                try { thread.join(); }
                catch (InterruptedException e) { Thread.currentThread().interrupt(); }
            }
            if (echoCanceler != null) safely(echoCanceler::release);
            if (recorder != null) safely(recorder::release);
            if (player != null) safely(player::release);
            if (routes != null) safely(() -> manager.unregisterAudioDeviceCallback(routes));
            if (recording != null) safely(() -> manager.unregisterAudioRecordingCallback(recording));
            if (focus != null) safely(() -> manager.abandonAudioFocusRequest(focus));
            if (ownsRoute) {
                // Clear our selection so Android can restore the prior device,
                // including any headset changes that occurred during the call.
                if (Build.VERSION.SDK_INT >= 31) safely(manager::clearCommunicationDevice);
                else safely(() -> manager.setSpeakerphoneOn(previousSpeaker));
            }
            if (ownsAudioMode) safely(() -> {
                if (manager.getMode() == AudioManager.MODE_IN_COMMUNICATION) {
                    manager.setMode(AudioManager.MODE_NORMAL);
                }
            });
            if (wake != null && wake.isHeld()) safely(wake::release);
            if (wifi != null && wifi.isHeld()) safely(wifi::release);
        }
    }
}
