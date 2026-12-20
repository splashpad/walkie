package io.splashpad.walkie;

import android.Manifest;
import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.pm.PackageManager;
import android.media.*;
import android.media.audiofx.AcousticEchoCanceler;
import android.net.ConnectivityManager;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.os.Handler;
import android.os.Looper;
import android.os.Build;
import android.os.Bundle;
import android.os.PersistableBundle;
import java.util.*;

/** Android audio devices only. UI, state, network and MoQ transport live in Rust. */
public class WalkieActivity extends NativeActivity {
    static { System.loadLibrary("walkie"); }
    private static native void onPcm(short[] pcm, int count);
    private static native void onBackground();
    private static native void onNetworkChanged();
    private final Handler networkHandler = new Handler(Looper.getMainLooper());
    private final Runnable refreshNetwork = () -> { if (this.foreground) onNetworkChanged(); };
    private ConnectivityManager networks;
    private final ConnectivityManager.NetworkCallback networkCallback =
            new ConnectivityManager.NetworkCallback() {
        private void refresh() {
            if (foreground) {
                networkHandler.removeCallbacks(refreshNetwork);
                networkHandler.postDelayed(refreshNetwork, 250);
            }
        }
        @Override public void onAvailable(Network network) { refresh(); }
        @Override public void onLost(Network network) { refresh(); }
        @Override public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) { refresh(); }
        @Override public void onLinkPropertiesChanged(Network network, LinkProperties link) { refresh(); }
    };
    private volatile boolean running = false;
    private volatile boolean foreground = false;
    private AudioRecord recorder;
    private AudioTrack player;
    private AcousticEchoCanceler echoCanceler;
    private Thread captureThread, playbackThread;
    private final Map<String, ArrayDeque<short[]>> peers = new HashMap<>();
    private final Map<String, Long> lastSeen = new HashMap<>();

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().setStatusBarColor(0xff142128);
        getWindow().setNavigationBarColor(0xff142128);
    }
    public boolean isAudioRunning() { return running && foreground; }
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
    public synchronized boolean startAudio() {
        if (!foreground) return false;
        if (running) return true;
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            runOnUiThread(() -> requestPermissions(new String[]{Manifest.permission.RECORD_AUDIO}, 10));
            return false;
        }
        try {
            AudioManager manager = (AudioManager)getSystemService(AUDIO_SERVICE);
            manager.setMode(AudioManager.MODE_IN_COMMUNICATION);
            manager.setSpeakerphoneOn(true);
            int inputSize = Math.max(3200, AudioRecord.getMinBufferSize(16000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT));
            recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION,16000,AudioFormat.CHANNEL_IN_MONO,AudioFormat.ENCODING_PCM_16BIT,inputSize);
            if (recorder.getState() != AudioRecord.STATE_INITIALIZED) throw new IllegalStateException("No microphone");
            if (AcousticEchoCanceler.isAvailable()) { echoCanceler=AcousticEchoCanceler.create(recorder.getAudioSessionId()); if(echoCanceler!=null)echoCanceler.setEnabled(true); }
            int outputSize = Math.max(1920,AudioTrack.getMinBufferSize(16000,AudioFormat.CHANNEL_OUT_MONO,AudioFormat.ENCODING_PCM_16BIT));
            player = new AudioTrack.Builder()
                .setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                .setAudioFormat(new AudioFormat.Builder().setSampleRate(16000).setChannelMask(AudioFormat.CHANNEL_OUT_MONO).setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                .setBufferSizeInBytes(outputSize).setTransferMode(AudioTrack.MODE_STREAM).build();
            player.play(); recorder.startRecording(); running=true;
            final AudioRecord input=recorder; final AudioTrack output=player;
            captureThread=new Thread(() -> {
                android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_AUDIO);
                short[] frame=new short[320]; int offset=0;
                while(running) { int n=input.read(frame,offset,320-offset,AudioRecord.READ_BLOCKING); if(n<=0)break; offset+=n; if(offset==320){onPcm(frame,320);offset=0;} }
            },"walkie-microphone");
            playbackThread=new Thread(() -> {
                android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_AUDIO);
                while(running) {
                    int[] sum=new int[320];
                    synchronized(peers) {
                        long cutoff=System.currentTimeMillis()-2000;
                        Iterator<Map.Entry<String,ArrayDeque<short[]>>> it=peers.entrySet().iterator();
                        while(it.hasNext()) {
                            Map.Entry<String,ArrayDeque<short[]>> entry=it.next();
                            if(lastSeen.getOrDefault(entry.getKey(),0L)<cutoff){lastSeen.remove(entry.getKey());it.remove();continue;}
                            short[] data=entry.getValue().pollFirst();
                            if(data!=null)for(int i=0;i<320;i++)sum[i]+=data[i];
                        }
                    }
                    short[] mixed=new short[320]; for(int i=0;i<320;i++)mixed[i]=(short)Math.max(-32768,Math.min(32767,sum[i]));
                    if(output.write(mixed,0,320,AudioTrack.WRITE_BLOCKING)<0)break;
                }
            },"walkie-speaker");
            captureThread.start(); playbackThread.start(); return true;
        } catch(Exception e) { stopAudio(); return false; }
    }
    public void receivePcm(String peer, short[] pcm) {
        if(!running||pcm.length!=320)return;
        synchronized(peers) {
            if(!peers.containsKey(peer)&&peers.size()>=32)return;
            ArrayDeque<short[]> queue=peers.computeIfAbsent(peer,k->new ArrayDeque<>());
            while(queue.size()>=3)queue.pollFirst();
            queue.addLast(pcm); lastSeen.put(peer,System.currentTimeMillis());
        }
    }
    public synchronized void stopAudio() {
        running=false;
        if(recorder!=null)try{recorder.stop();}catch(Exception ignored){}
        if(player!=null)try{player.pause();player.flush();}catch(Exception ignored){}
        for(Thread thread:new Thread[]{captureThread,playbackThread})if(thread!=null&&thread!=Thread.currentThread())try{thread.join(500);}catch(InterruptedException e){Thread.currentThread().interrupt();}
        if(echoCanceler!=null){echoCanceler.release();echoCanceler=null;}
        if(recorder!=null){recorder.release();recorder=null;}
        if(player!=null){player.release();player=null;}
        synchronized(peers){peers.clear();lastSeen.clear();}
        ((AudioManager)getSystemService(AUDIO_SERVICE)).setMode(AudioManager.MODE_NORMAL);
    }
    @Override protected void onResume() {
        super.onResume();
        foreground = true;
        if (networks == null) {
            try {
                ConnectivityManager manager = getSystemService(ConnectivityManager.class);
                if (manager != null) {
                    manager.registerDefaultNetworkCallback(networkCallback, networkHandler);
                    networks = manager;
                }
            } catch (RuntimeException ignored) { /* The room also polls for route changes. */ }
        }
    }
    @Override protected void onPause() {
        foreground = false;
        networkHandler.removeCallbacks(refreshNetwork);
        if (networks != null) {
            try { networks.unregisterNetworkCallback(networkCallback); }
            catch (RuntimeException ignored) { /* Already unregistered. */ }
            networks = null;
        }
        onBackground();
        stopAudio();
        super.onPause();
    }
    @Override protected void onDestroy(){stopAudio();super.onDestroy();}
}
