package io.splashpad.walkie;

import android.Manifest;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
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
    public static final int START_PERMISSION_DENIED_PERMANENTLY = 6;
    static final int PHASE_STARTING = 0, PHASE_CONNECTING = 1, PHASE_CONNECTED = 2, PHASE_INTERRUPTED = 3;
    private static final int REQ_MIC = 10, REQ_NOTIFICATIONS = 11;
    private static final String TAG = "Walkie";
    private static WalkieVoiceEngine instance;

    static synchronized WalkieVoiceEngine get(Context context) {
        if (instance == null) instance = new WalkieVoiceEngine(context.getApplicationContext());
        return instance;
    }

    private final Context appContext;
    private final Handler main = new Handler(Looper.getMainLooper());
    // Non-blocking system cleanup (wake/wifi locks, callbacks, focus, audio mode/routing)
    // runs independently so a wedged AudioRecord/AudioTrack HAL cannot leak locks or starve joins.
    private final ExecutorService resources = Executors.newSingleThreadExecutor(
            r -> new Thread(r, "walkie-resources"));

    private final ExecutorService signals = Executors.newSingleThreadExecutor(
            r -> new Thread(r, "walkie-signals"));

    private enum State { IDLE, STARTING, ACTIVE, STOPPING }
    private State state = State.IDLE;
    private AudioSession current;
    private volatile AudioSession previousClosing;
    private WeakReference<WalkieActivity> activity = new WeakReference<>(null);

    // Process-wide fenced ownership of shared AudioManager mode and routing.
    // A delayed/quarantined cleanup from an older session cannot modify a newer session's route.
    private final Object audioOwnerLock = new Object();
    private long audioOwnerSessionId = 0;
    private boolean engineOwnsAudioMode = false;
    private boolean engineOwnsRoute = false;
    private boolean engineScoRequested = false;
    private boolean engineScoConnected = false;
    private boolean enginePreviousSpeaker = false;
    private AudioDeviceInfo enginePreviousDevice = null;
    private BroadcastReceiver engineScoReceiver = null;
    private Runnable engineScoTimeout = null;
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

    // Confine permission UI, visibility checks and FGS submission to one main-loop turn.
    private int submitStart(WalkieActivity owner, AudioSession session) {
        if (!session.active.get()) return START_CANCELLED;
        if (!visible(owner) || owner.isFinishing() || owner.isDestroyed()) return START_NOT_FOREGROUND;
        SharedPreferences prefs = appContext.getSharedPreferences("walkie_prefs", Context.MODE_PRIVATE);
        if (missing(Manifest.permission.RECORD_AUDIO)) {
            if (prefs.getBoolean("asked_mic", false)
                    && !owner.shouldShowRequestPermissionRationale(Manifest.permission.RECORD_AUDIO)) {
                return START_PERMISSION_DENIED_PERMANENTLY;
            }
            prefs.edit().putBoolean("asked_mic", true).apply();
            owner.requestPermissions(new String[]{Manifest.permission.RECORD_AUDIO}, REQ_MIC);
            return START_PERMISSION_REQUESTED;
        }
        if (!session.active.get() || !WalkieActivity.isVoiceSessionValid(session.sessionId)) {
            return START_CANCELLED;
        }
        try {
            appContext.startForegroundService(new Intent(appContext, WalkieVoiceService.class)
                    .setAction(WalkieVoiceService.ACTION_START)
                    .putExtra(WalkieVoiceService.EXTRA_SESSION_ID, session.sessionId));
        } catch (SecurityException | IllegalStateException e) {
            Log.w(TAG, "Microphone service start denied", e);
            return START_FGS_DENIED;
        }
        updateNetwork();
        if (Build.VERSION.SDK_INT >= 33 && missing(Manifest.permission.POST_NOTIFICATIONS)
                && !prefs.getBoolean("asked_notifications", false)) {
            main.post(() -> {
                if (!session.active.get() || !visible(owner)) return;
                prefs.edit().putBoolean("asked_notifications", true).apply();
                safely(() -> owner.requestPermissions(
                        new String[]{Manifest.permission.POST_NOTIFICATIONS}, REQ_NOTIFICATIONS));
            });
        }
        return START_OK;
    }

    void onMicGranted() {
        appContext.getSharedPreferences("walkie_prefs", Context.MODE_PRIVATE)
                .edit().remove("asked_mic").apply();
    }

    // Rust worker only. Never wait for the main looper or device I/O under the monitor.
    int startAudio(WalkieActivity owner, long sid, String room) {
        if (Looper.myLooper() == Looper.getMainLooper()) return START_NOT_FOREGROUND;
        AudioSession session = new AudioSession(sid, room);
        AudioSession prior;
        synchronized (this) {
            if (activity.get() != owner) return START_CANCELLED;
            if (current != null) stopLocked(current);
            prior = previousClosing;
            current = session;
            state = State.STARTING;
        }
        // Check validity AFTER registering `current` so any concurrent cancel either
        // already invalidated Rust state (caught here) or now sees `current == session`.
        if (!WalkieActivity.isVoiceSessionValid(sid)) return abort(session, START_CANCELLED);
        FutureTask<Integer> submission = new FutureTask<>(() -> submitStart(owner, session));
        main.post(submission);
        FutureTask<Void> setup = null;
        Thread setupThread = null;
        try {
            int result = submission.get(5, TimeUnit.SECONDS);
            if (result != START_OK) return abort(session, result);
            boolean acknowledged = session.promotion.await(5, TimeUnit.SECONDS);
            if (prior != null) {
                // Wait briefly for normal sequential cleanup; quarantine a wedged HAL after 1s.
                prior.closed.await(1, TimeUnit.SECONDS);
            }
            if (!WalkieActivity.isVoiceSessionValid(sid)) return abort(session, START_CANCELLED);
            synchronized (this) {
                if (current != session) return START_CANCELLED;
                if (!acknowledged || session.service == null) return abort(session, START_FGS_DENIED);
            }
            setup = new FutureTask<>(() -> { session.open(); return null; });
            setupThread = new Thread(setup, "walkie-open-" + sid);
            setupThread.setDaemon(true);
            setupThread.start();
            setup.get(5, TimeUnit.SECONDS);
            synchronized (this) {
                if (current != session || !session.isOpened()) return START_CANCELLED;
                state = State.ACTIVE;
            }
            main.post(this::updateNetwork);
            refreshNotification();
            return START_OK;
        } catch (TimeoutException e) {
            return abort(session, setup == null ? START_FGS_DENIED : START_AUDIO_FAILED);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return abort(session, START_CANCELLED);
        } catch (ExecutionException e) {
            Log.w(TAG, "Audio initialization failed", e.getCause());
            return abort(session, START_AUDIO_FAILED);
        } finally {
            submission.cancel(false);
            if (setup != null && !setup.isDone()) setup.cancel(true);
            if (setupThread != null && setupThread.isAlive()) setupThread.interrupt();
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

    synchronized boolean acceptsAction(long sid, String token, boolean micAction) {
        return matches(sid) && current.actionToken.equals(token)
                && (!micAction || (state == State.ACTIVE && current.phase >= PHASE_CONNECTING));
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
        previousClosing = session;
        session.active.set(false);
        session.promotion.countDown();
        // An unacknowledged start must still promote, then reject its stale ID.
        if (session.service != null) main.post(() -> session.service.stopIfMatching(session.sessionId));
        main.post(this::updateNetwork);
        // Immediately release locks, callbacks, focus and audio mode off any wedged HAL thread.
        resources.execute(session::releaseSystemResources);
        Thread closer = new Thread(() -> {
            try {
                session.requestCloseDevices();
            } finally {
                session.releaseSystemResources();
                synchronized (WalkieVoiceEngine.this) {
                    if (current == null) state = State.IDLE;
                    if (previousClosing == session) previousClosing = null;
                }
            }
        }, "walkie-close-" + session.sessionId);
        closer.setDaemon(true);
        closer.start();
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
        signals.execute(() -> {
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
        final String room, actionToken;
        final int phase;
        final boolean muted, silenced;
        Notice(AudioSession session) {
            room = session == null ? null : session.room;
            actionToken = session == null ? null : session.actionToken;
            phase = session == null ? PHASE_STARTING : session.phase;
            muted = session == null || session.muted;
            silenced = session != null && session.silenced;
        }

        String text() {
            if (phase == PHASE_STARTING) return "Starting voice…";
            String prefix = phase == PHASE_CONNECTING ? "Connecting…"
                    : phase == PHASE_INTERRUPTED ? "Reconnecting…" : "Connected";
            return prefix + (silenced ? " · Mic paused by system" : muted ? " · Mic muted" : " · Mic live");
        }
    }

    synchronized Notice notice(long sid) {
        return new Notice(matches(sid) ? current : null);
    }

    synchronized void updateVoiceNotification(long sid, String room, boolean muted, int phase) {
        if (!isAudioRunning(sid)) return;
        current.room = room;
        current.muted = muted;
        current.phase = phase;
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

    private static boolean isWiredHeadset(AudioDeviceInfo device) {
        int type = device.getType();
        return type == AudioDeviceInfo.TYPE_WIRED_HEADSET
                || type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES
                || type == AudioDeviceInfo.TYPE_USB_HEADSET;
    }

    private void acquireAudioModeAndRoute(AudioSession session, AudioManager audio) {
        synchronized (audioOwnerLock) {
            if (!session.active.get()) return;
            if (audioOwnerSessionId != 0 && audioOwnerSessionId != session.sessionId) {
                // Reset any previous session's SCO receiver/timeout before transferring ownership.
                stopScoLocked(audio);
            }
            if (!engineOwnsAudioMode) {
                if (Build.VERSION.SDK_INT >= 31) enginePreviousDevice = audio.getCommunicationDevice();
                else enginePreviousSpeaker = audio.isSpeakerphoneOn();
            }
            audioOwnerSessionId = session.sessionId;
            audio.setMode(AudioManager.MODE_IN_COMMUNICATION);
            engineOwnsAudioMode = true;
            applyRouteLocked(session.sessionId, audio);
        }
    }

    private void refreshRouteForSession(long sid, AudioManager audio) {
        synchronized (audioOwnerLock) {
            if (audioOwnerSessionId != sid) return;
            applyRouteLocked(sid, audio);
        }
    }

    private void stopScoLocked(AudioManager audio) {
        if (engineScoTimeout != null) {
            main.removeCallbacks(engineScoTimeout);
            engineScoTimeout = null;
        }
        if (engineScoReceiver != null) {
            BroadcastReceiver receiver = engineScoReceiver;
            engineScoReceiver = null;
            safely(() -> appContext.unregisterReceiver(receiver));
        }
        if (engineScoRequested || engineScoConnected) {
            engineScoRequested = false;
            engineScoConnected = false;
            safely(() -> { audio.setBluetoothScoOn(false); audio.stopBluetoothSco(); });
        }
    }

    private void applyRouteLocked(long sid, AudioManager audio) {
        if (audioOwnerSessionId != sid) return;
        if (Build.VERSION.SDK_INT >= 31) {
            AudioDeviceInfo headset = null, speaker = null;
            for (AudioDeviceInfo device : audio.getAvailableCommunicationDevices()) {
                int type = device.getType();
                if (isWiredHeadset(device) || type == AudioDeviceInfo.TYPE_BLE_HEADSET
                        || type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO) {
                    if (headset == null || (enginePreviousDevice != null
                            && device.getId() == enginePreviousDevice.getId())) headset = device;
                } else if (type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER) {
                    speaker = device;
                }
            }
            if ((headset != null && audio.setCommunicationDevice(headset))
                    || (speaker != null && audio.setCommunicationDevice(speaker))) {
                engineOwnsRoute = true;
            } else if (engineOwnsRoute) {
                audio.clearCommunicationDevice();
                engineOwnsRoute = false;
            }
        } else {
            boolean hasWired = false, hasSco = false;
            for (AudioDeviceInfo device : audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                if (isWiredHeadset(device)) hasWired = true;
                else if (device.getType() == AudioDeviceInfo.TYPE_BLUETOOTH_SCO) hasSco = true;
            }
            if (hasWired) {
                stopScoLocked(audio);
                if (audio.isSpeakerphoneOn()) {
                    audio.setSpeakerphoneOn(false);
                    engineOwnsRoute = true;
                }
            } else if (hasSco && audio.isBluetoothScoAvailableOffCall()) {
                if (!engineScoRequested && !engineScoConnected) {
                    if (engineScoReceiver == null) {
                        engineScoReceiver = new BroadcastReceiver() {
                            @Override public void onReceive(Context ctx, Intent intent) {
                                boolean initialSticky = isInitialStickyBroadcast();
                                int scoState = intent.getIntExtra(
                                        AudioManager.EXTRA_SCO_AUDIO_STATE,
                                        AudioManager.SCO_AUDIO_STATE_DISCONNECTED);
                                // Ignore a cached pre-request DISCONNECTED sticky broadcast;
                                // preserve an already-CONNECTED sticky state.
                                if (initialSticky && scoState != AudioManager.SCO_AUDIO_STATE_CONNECTED) {
                                    return;
                                }
                                resources.execute(() -> onScoStateChanged(sid, audio, scoState));
                            }
                        };
                        appContext.registerReceiver(engineScoReceiver,
                                new IntentFilter(AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED));
                    }
                    try {
                        audio.startBluetoothSco();
                        engineScoRequested = true;
                        engineScoTimeout = () -> resources.execute(() -> {
                            synchronized (audioOwnerLock) {
                                if (audioOwnerSessionId == sid && engineScoRequested && !engineScoConnected) {
                                    onScoStateChanged(sid, audio, AudioManager.SCO_AUDIO_STATE_DISCONNECTED);
                                }
                            }
                        });
                        main.postDelayed(engineScoTimeout, 3000);
                    } catch (RuntimeException e) {
                        Log.w(TAG, "Bluetooth SCO start failed, falling back to speaker", e);
                        stopScoLocked(audio);
                        if (!audio.isSpeakerphoneOn()) {
                            audio.setSpeakerphoneOn(true);
                            engineOwnsRoute = true;
                        }
                    }
                }
            } else {
                stopScoLocked(audio);
                if (!audio.isSpeakerphoneOn()) {
                    audio.setSpeakerphoneOn(true);
                    engineOwnsRoute = true;
                }
            }
        }
    }

    private void onScoStateChanged(long sid, AudioManager audio, int scoState) {
        synchronized (audioOwnerLock) {
            if (audioOwnerSessionId != sid) return;
            if (scoState == AudioManager.SCO_AUDIO_STATE_CONNECTED && engineScoRequested) {
                if (engineScoTimeout != null) {
                    main.removeCallbacks(engineScoTimeout);
                    engineScoTimeout = null;
                }
                engineScoConnected = true;
                if (audio.isSpeakerphoneOn()) {
                    audio.setSpeakerphoneOn(false);
                    engineOwnsRoute = true;
                }
                safely(() -> audio.setBluetoothScoOn(true));
            } else if (scoState == AudioManager.SCO_AUDIO_STATE_DISCONNECTED
                    && (engineScoRequested || engineScoConnected)) {
                stopScoLocked(audio);
                boolean hasWired = false;
                for (AudioDeviceInfo device : audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                    if (isWiredHeadset(device)) { hasWired = true; break; }
                }
                boolean speaker = !hasWired;
                if (audio.isSpeakerphoneOn() != speaker) {
                    audio.setSpeakerphoneOn(speaker);
                    engineOwnsRoute = true;
                }
            }
        }
    }

    private void releaseAudioModeAndRoute(long sid, AudioManager audio) {
        synchronized (audioOwnerLock) {
            if (audioOwnerSessionId != sid) return;
            audioOwnerSessionId = 0;
            if (audio != null) {
                stopScoLocked(audio);
                if (engineOwnsRoute) {
                    engineOwnsRoute = false;
                    if (Build.VERSION.SDK_INT >= 31) safely(audio::clearCommunicationDevice);
                    else safely(() -> audio.setSpeakerphoneOn(enginePreviousSpeaker));
                }
                if (engineOwnsAudioMode) {
                    engineOwnsAudioMode = false;
                    safely(() -> audio.setMode(AudioManager.MODE_NORMAL));
                }
            }
        }
    }

    private final class AudioSession {
        private static final int DEV_NOT_OPENED = 0, DEV_OPENING = 1, DEV_OPENED = 2, DEV_CLOSED = 3;

        final long sessionId;
        final String actionToken = UUID.randomUUID().toString();
        int phase = PHASE_STARTING;
        final CountDownLatch promotion = new CountDownLatch(1);
        final CountDownLatch closed = new CountDownLatch(1);
        final AtomicBoolean active = new AtomicBoolean(true);
        final Object resourceLock = new Object();
        final Object deviceStateLock = new Object();
        int deviceState = DEV_NOT_OPENED;
        boolean closeRequested = false;
        final Map<String, ArrayDeque<short[]>> peers = new HashMap<>();
        final Map<String, Long> lastSeen = new HashMap<>();
        String room;
        boolean muted = true, silenced;
        WalkieVoiceService service;

        AudioManager manager;
        AudioFocusRequest focus;
        PowerManager.WakeLock wake;
        WifiManager.WifiLock wifi;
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

        boolean isOpened() {
            synchronized (deviceStateLock) {
                return deviceState == DEV_OPENED && active.get();
            }
        }

        void open() {
            synchronized (deviceStateLock) {
                if (!active.get() || closeRequested || deviceState != DEV_NOT_OPENED) {
                    deviceState = DEV_CLOSED;
                    closed.countDown();
                    return;
                }
                deviceState = DEV_OPENING;
            }
            boolean handedOff = false;
            try {
                AudioManager audio = appContext.getSystemService(AudioManager.class);
                AudioAttributes speech = new AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build();
                AudioFocusRequest req = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
                        .setAudioAttributes(speech)
                        .setOnAudioFocusChangeListener(change -> { /* Games may take focus. */ }, main)
                        .build();
                synchronized (resourceLock) {
                    if (!active.get()) return;
                    manager = audio;
                    focus = req;
                    if (manager.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                        Log.w(TAG, "Audio focus denied, checking recording availability");
                    }
                    routes = new AudioDeviceCallback() {
                        private void changed() {
                            resources.execute(() -> {
                                if (active.get()) safely(() -> refreshRouteForSession(sessionId, audio));
                            });
                        }
                        @Override public void onAudioDevicesAdded(AudioDeviceInfo[] added) { changed(); }
                        @Override public void onAudioDevicesRemoved(AudioDeviceInfo[] removed) { changed(); }
                    };
                    manager.registerAudioDeviceCallback(routes, main);
                }
                if (!active.get()) return;
                acquireAudioModeAndRoute(this, audio);
                if (!active.get()) return;

                int format = AudioFormat.ENCODING_PCM_16BIT;
                int input = AudioFormat.CHANNEL_IN_MONO, output = AudioFormat.CHANNEL_OUT_MONO;
                recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, 16000, input,
                        format, Math.max(3200, AudioRecord.getMinBufferSize(16000, input, format)));
                if (recorder.getState() != AudioRecord.STATE_INITIALIZED) throw new IllegalStateException("No microphone");
                int audioId = recorder.getAudioSessionId();
                if (Build.VERSION.SDK_INT >= 29) {
                    synchronized (resourceLock) {
                        if (active.get() && manager != null) {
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
                    }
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
                if (!active.get()) return;
                recorder.startRecording();
                if (!active.get()) return;
                if (recorder.getRecordingState() != AudioRecord.RECORDSTATE_RECORDING
                        || player.getPlayState() != AudioTrack.PLAYSTATE_PLAYING) {
                    throw new IllegalStateException("Audio device did not start");
                }
                captureThread = audioThread("walkie-microphone", this::capture);
                playbackThread = audioThread("walkie-speaker", this::playback);
                captureThread.start();
                playbackThread.start();
                // Acquire power locks only after device setup succeeds and while still active.
                synchronized (resourceLock) {
                    if (!active.get()) return;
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
                }
                // Atomic exclusive handoff: opener owns devices until DEV_OPENED.
                synchronized (deviceStateLock) {
                    if (active.get() && !closeRequested) {
                        deviceState = DEV_OPENED;
                        handedOff = true;
                    }
                }
            } finally {
                if (!handedOff) {
                    closeDevicesExclusive();
                    releaseSystemResources();
                    synchronized (deviceStateLock) {
                        deviceState = DEV_CLOSED;
                    }
                    closed.countDown();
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
                    if (active.get()) onAudioThreadFailed(sessionId);
                }
            }, name);
        }

        void capture() {
            short[] frame = new short[320];
            int offset = 0, zeros = 0;
            while (active.get()) {
                int n = recorder.read(frame, offset, 320 - offset, AudioRecord.READ_BLOCKING);
                if (n < 0) break;
                if (n == 0) {
                    SystemClock.sleep(10);
                    if (++zeros >= 50) break;
                    continue;
                }
                zeros = 0;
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
            int zeros = 0;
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
                    if (n == 0) {
                        SystemClock.sleep(10);
                        if (++zeros >= 50) return;
                        continue;
                    }
                    zeros = 0;
                    offset += n;
                }
            }
        }

        void releaseSystemResources() {
            AudioManager audio;
            synchronized (resourceLock) {
                try {
                    if (wake != null) {
                        PowerManager.WakeLock lock = wake;
                        wake = null;
                        safely(() -> { if (lock.isHeld()) lock.release(); });
                    }
                } finally {
                    if (wifi != null) {
                        WifiManager.WifiLock lock = wifi;
                        wifi = null;
                        safely(() -> { if (lock.isHeld()) lock.release(); });
                    }
                }
                audio = manager;
                if (audio != null) {
                    if (routes != null) {
                        AudioDeviceCallback cb = routes;
                        routes = null;
                        safely(() -> audio.unregisterAudioDeviceCallback(cb));
                    }
                    if (recording != null) {
                        AudioManager.AudioRecordingCallback cb = recording;
                        recording = null;
                        safely(() -> audio.unregisterAudioRecordingCallback(cb));
                    }
                    if (focus != null) {
                        AudioFocusRequest req = focus;
                        focus = null;
                        safely(() -> audio.abandonAudioFocusRequest(req));
                    }
                }
            }
            // Fenced by process-wide audioOwnerSessionId: a delayed cleanup cannot alter a newer session.
            releaseAudioModeAndRoute(sessionId, audio);
        }

        void requestCloseDevices() {
            active.set(false);
            boolean shouldClose = false;
            boolean alreadyDone = false;
            synchronized (deviceStateLock) {
                closeRequested = true;
                if (deviceState == DEV_NOT_OPENED) {
                    deviceState = DEV_CLOSED;
                    alreadyDone = true;
                } else if (deviceState == DEV_OPENED) {
                    deviceState = DEV_CLOSED;
                    shouldClose = true;
                }
                // If DEV_OPENING, open() retains exclusive device ownership and will clean up in its finally.
            }
            if (alreadyDone) {
                closed.countDown();
                return;
            }
            if (shouldClose) {
                try {
                    closeDevicesExclusive();
                } finally {
                    closed.countDown();
                }
            }
        }

        void closeDevicesExclusive() {
            active.set(false);
            if (recorder != null) safely(recorder::stop);
            if (player != null) {
                safely(player::pause);
                safely(player::flush);
                safely(player::stop);
            }
            for (Thread thread : new Thread[]{captureThread, playbackThread}) {
                if (thread == null) continue;
                try { thread.join(500); }
                catch (InterruptedException e) { Thread.currentThread().interrupt(); }
            }
            // A stuck native read/write retains its device until the thread exits.
            if (captureThread == null || !captureThread.isAlive()) {
                if (echoCanceler != null) { safely(echoCanceler::release); echoCanceler = null; }
                if (recorder != null) { safely(recorder::release); recorder = null; }
            }
            if (playbackThread == null || !playbackThread.isAlive()) {
                if (player != null) { safely(player::release); player = null; }
            }
        }
    }
}
