package io.splashpad.walkie;

import android.app.*;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.net.Uri;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;
import java.util.HashSet;
import java.util.Set;

import static io.splashpad.walkie.WalkieVoiceEngine.PHASE_CONNECTED;

/** All service state and notification publication are confined to the main looper. */
public final class WalkieVoiceService extends Service {
    static final String ACTION_START = "io.splashpad.walkie.START";
    private static final String ACTION_MUTE = "io.splashpad.walkie.MUTE";
    private static final String ACTION_UNMUTE = "io.splashpad.walkie.UNMUTE";
    private static final String ACTION_LEAVE = "io.splashpad.walkie.LEAVE";
    private static final String EXTRA_ACTION_TOKEN = "action_token";
    static final String EXTRA_SESSION_ID = "session_id";
    private static final String CHANNEL = "walkie_voice";
    private static final int NOTIFICATION_ID = 1;
    private static final int FLAGS = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;

    private final Set<PendingIntent> actions = new HashSet<>();
    private WalkieVoiceEngine engine;
    private long activeSessionId;
    private int lastStartId;

    @Override public IBinder onBind(Intent intent) { return null; }

    @Override public void onCreate() {
        super.onCreate();
        engine = WalkieVoiceEngine.get(this);
    }

    private void cancelActions() {
        for (PendingIntent action : actions) action.cancel();
        actions.clear();
    }

    private Notification.Action action(long sid, String token, String action, String label) {
        Intent intent = new Intent(this, WalkieVoiceService.class).setAction(action)
                .setData(Uri.parse("walkie://voice/" + sid + "/" + token + "/" + action))
                .putExtra(EXTRA_ACTION_TOKEN, token)
                .putExtra(EXTRA_SESSION_ID, sid);
        PendingIntent pending = PendingIntent.getService(this, 0, intent, FLAGS);
        actions.add(pending);
        Notification.Action.Builder builder = new Notification.Action.Builder(null, label, pending);
        if (Build.VERSION.SDK_INT >= 31 && ACTION_UNMUTE.equals(action)) {
            builder.setAuthenticationRequired(true);
        }
        return builder.build();
    }

    private Notification notification(long sid, WalkieVoiceEngine.Notice notice) {
        Intent open = new Intent(this, WalkieActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK
                | Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent content = PendingIntent.getActivity(this, 0, open, FLAGS);
        Notification redacted = new Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.ic_walkie_notification)
                .setContentTitle("Walkie").setContentText("Voice room active")
                .setOngoing(true).setContentIntent(content).build();
        Notification.Builder builder = new Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.ic_walkie_notification)
                .setOngoing(true).setOnlyAlertOnce(true).setCategory(Notification.CATEGORY_CALL)
                .setVisibility(Notification.VISIBILITY_PRIVATE).setPublicVersion(redacted)
                .setContentIntent(content)
                .setContentTitle(notice.room == null || notice.room.isEmpty()
                        ? "Walkie voice" : "Walkie · " + notice.room)
                .setContentText(notice.text());
        if (notice.phase >= PHASE_CONNECTED) {
            builder.addAction(notice.muted ? action(sid, notice.actionToken, ACTION_UNMUTE, "Unmute")
                    : action(sid, notice.actionToken, ACTION_MUTE, "Mute"));
        }
        if (notice.actionToken != null) {
            builder.addAction(action(sid, notice.actionToken, ACTION_LEAVE, "Leave"));
        }
        if (Build.VERSION.SDK_INT >= 31) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
        }
        return builder.build();
    }

    void refresh(long sid, WalkieVoiceEngine.Notice notice) {
        if (sid != activeSessionId) return;
        try {
            getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, notification(sid, notice));
        } catch (RuntimeException e) {
            Log.w("Walkie", "Voice notification unavailable", e);
        }
    }

    private void promoteToForeground(long sid) {
        NotificationChannel channel = new NotificationChannel(
                CHANNEL, "Voice room", NotificationManager.IMPORTANCE_LOW);
        channel.setSound(null, null);
        channel.enableVibration(false);
        channel.setShowBadge(false);
        getSystemService(NotificationManager.class).createNotificationChannel(channel);
        Notification notification = notification(sid, engine.notice(sid));
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE);
            if ((getForegroundServiceType() & ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE) == 0) {
                stopForeground(STOP_FOREGROUND_REMOVE);
                throw new SecurityException("Microphone FGS type not active");
            }
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private boolean isPromotedForActive() {
        return activeSessionId != 0 && engine.matches(activeSessionId);
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        lastStartId = startId;
        if (intent == null) {
            if (!isPromotedForActive()) stopSelfResult(startId);
            return START_NOT_STICKY;
        }
        String action = intent.getAction();
        long sid = intent.getLongExtra(EXTRA_SESSION_ID, 0);
        String token = intent.getStringExtra(EXTRA_ACTION_TOKEN);
        if (ACTION_START.equals(action)) {
            cancelActions();
            try {
                promoteToForeground(sid);
            } catch (RuntimeException e) {
                Log.w("Walkie", "Microphone service promotion denied", e);
                cancelActions();
                engine.onServiceStartFailed(sid);
                stopSelfResult(startId);
                return START_NOT_STICKY;
            }
            activeSessionId = sid;
            if (!engine.onServicePromoted(this, sid, startId)) stopIfMatching(sid);
        } else if ((ACTION_MUTE.equals(action) || ACTION_UNMUTE.equals(action))
                && engine.acceptsAction(sid, token, true)) {
            if (ACTION_UNMUTE.equals(action)) {
                KeyguardManager km = getSystemService(KeyguardManager.class);
                if (km != null && km.isDeviceLocked()) return START_NOT_STICKY;
            }
            WalkieActivity.onSetMicMuted(sid, ACTION_MUTE.equals(action));
        } else if (ACTION_LEAVE.equals(action) && engine.acceptsAction(sid, token, false)) {
            engine.leaveFromNotification(sid);
            stopIfMatching(sid);
        } else if (!isPromotedForActive()) {
            stopSelfResult(startId);
        }
        return START_NOT_STICKY;
    }

    void stopIfMatching(long sid) {
        if (activeSessionId != sid) return;
        activeSessionId = 0;
        cancelActions();
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelfResult(lastStartId);
    }

    @Override public void onTaskRemoved(Intent rootIntent) {
        long sid = activeSessionId;
        if (sid != 0) {
            engine.leaveFromTaskRemoved(sid);
            activeSessionId = 0;
            cancelActions();
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
        }
    }

    @Override public void onDestroy() {
        long sid = activeSessionId;
        activeSessionId = 0;
        cancelActions();
        if (sid != 0 && engine.matches(sid)) engine.onServiceDestroyed(sid);
        super.onDestroy();
    }
}
