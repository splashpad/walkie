package io.splashpad.walkie;

import android.Manifest;
import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.os.PersistableBundle;

public class WalkieActivity extends NativeActivity {
    static { System.loadLibrary("walkie"); }
    static native void onPcm(long sessionId, short[] pcm, int count);
    static native void onNetworkChanged();
    static native void onSetMicMuted(long sessionId, boolean muted);
    static native void onLeaveVoice(long sessionId);
    static native void onAudioLost(long sessionId);
    static native boolean isVoiceSessionValid(long sessionId);
    static native void onActivityResumed();
    static native void onActivityPaused();
    static native void onActivityDestroyed();

    private WalkieVoiceEngine engine;

    @Override public void onCreate(Bundle state) {
        engine = WalkieVoiceEngine.get(this);
        engine.attachActivity(this);
        super.onCreate(state);
        getWindow().setStatusBarColor(0xff142128);
        getWindow().setNavigationBarColor(0xff142128);
    }

    public int startAudio(long sessionId, String roomName) {
        return engine.startAudio(this, sessionId, roomName);
    }
    public void stopAudio(long sessionId) { engine.stopForActivity(this, sessionId); }
    public boolean isAudioRunning(long sessionId) { return engine.isAudioRunning(sessionId); }
    public void receivePcm(long sessionId, String peer, short[] pcm) {
        engine.receivePcm(sessionId, peer, pcm);
    }
    public void updateVoiceNotification(long sessionId, String roomName, boolean muted, int phase) {
        engine.updateVoiceNotification(sessionId, roomName, muted, phase);
    }
    public boolean copyToClipboard(String text) {
        if (text == null || text.isEmpty()) return false;
        ClipboardManager manager = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
        if (manager == null) return false;
        ClipData clip = ClipData.newPlainText("Walkie invite", text);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            PersistableBundle extras = new PersistableBundle();
            extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true);
            clip.getDescription().setExtras(extras);
        }
        runOnUiThread(() -> {
            try {
                manager.setPrimaryClip(clip);
            } catch (Exception ignored) {
            }
        });
        return true;
    }

    @Override protected void onResume() {
        super.onResume();
        engine.setForeground(this, true);
        onActivityResumed();
    }
    @Override protected void onPause() {
        if (engine.setForeground(this, false)) onActivityPaused();
        super.onPause();
    }
    @Override public void onRequestPermissionsResult(int requestCode, String[] permissions,
                                                      int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        for (int i = 0; i < grantResults.length; i++) {
            if (Manifest.permission.RECORD_AUDIO.equals(permissions[i])
                    && grantResults[i] == PackageManager.PERMISSION_GRANTED) {
                engine.onMicGranted();
            }
            if (Manifest.permission.POST_NOTIFICATIONS.equals(permissions[i])
                    && grantResults[i] == PackageManager.PERMISSION_GRANTED) {
                engine.refreshNotification();
            }
        }
    }
    @Override protected void onDestroy() {
        if (engine.detachActivity(this)) {
            onActivityDestroyed();
            engine.stopAllOnActivityDestroy();
        }
        super.onDestroy();
    }
}
