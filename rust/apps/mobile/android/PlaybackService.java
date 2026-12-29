package com.nicoap.aira;

import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.os.Build;
import android.os.IBinder;

/** Foreground playback service: keeps audio, media session and controls alive after the UI is closed. */
public final class PlaybackService extends Service {
    private static PlaybackService sInstance;
    private AudioManager mAudio;
    private AudioFocusRequest mFocusRequest;
    private boolean mHasFocus = false;

    private final AudioManager.OnAudioFocusChangeListener mFocusListener = new AudioManager.OnAudioFocusChangeListener() {
        @Override public void onAudioFocusChange(int change) {
            if (change == AudioManager.AUDIOFOCUS_GAIN) {
                mHasFocus = true;
                MediaBridge.handleFocusChange(change);
            } else if (change == AudioManager.AUDIOFOCUS_LOSS
                    || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT
                    || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK) {
                if (change == AudioManager.AUDIOFOCUS_LOSS) mHasFocus = false;
                MediaBridge.handleFocusChange(change);
            }
        }
    };

    private final BroadcastReceiver mNoisy = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            if (intent != null && AudioManager.ACTION_AUDIO_BECOMING_NOISY.equals(intent.getAction())) {
                MediaBridge.pauseFromSystem(false);
            }
        }
    };

    public static boolean isRunning() {
        return sInstance != null;
    }

    public static void ensure(Context context) {
        if (context == null) return;
        try {
            Intent intent = new Intent(context.getApplicationContext(), PlaybackService.class);
            intent.setAction("com.nicoap.aira.action.START");
            if (Build.VERSION.SDK_INT >= 26) context.getApplicationContext().startForegroundService(intent);
            else context.getApplicationContext().startService(intent);
        } catch (Throwable ignored) {}
    }

    public static void requestAudioFocus() {
        PlaybackService s = sInstance;
        if (s != null) s.requestFocusInternal();
    }

    public static void abandonAudioFocus() {
        PlaybackService s = sInstance;
        if (s != null) s.abandonFocusInternal();
    }

    @Override public void onCreate() {
        super.onCreate();
        sInstance = this;
        mAudio = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        try {
            if (Build.VERSION.SDK_INT >= 33) {
                registerReceiver(mNoisy, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY), Context.RECEIVER_NOT_EXPORTED);
            } else {
                registerReceiver(mNoisy, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY));
            }
        } catch (Throwable ignored) {}
        MediaBridge.onServiceReady(this);
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        MediaBridge.onServiceStart(this);
        if (intent != null) {
            String action = intent.getAction();
            if ("com.nicoap.aira.action.STOP".equals(action)) {
                MediaBridge.handleCommand("stop", 0);
                stopSelf();
                return START_NOT_STICKY;
            }
            String cmd = intent.getStringExtra("cmd");
            if (cmd != null) {
                long pos = intent.getLongExtra("pos", -1);
                MediaBridge.handleCommand(cmd, pos);
            }
        }
        return START_STICKY;
    }

    @Override public void onTaskRemoved(Intent rootIntent) {
        // Keep playing and keep the media controller alive after the task is swiped away.
        super.onTaskRemoved(rootIntent);
    }

    @Override public void onDestroy() {
        try { unregisterReceiver(mNoisy); } catch (Throwable ignored) {}
        abandonFocusInternal();
        if (sInstance == this) sInstance = null;
        MediaBridge.onServiceDestroy(this);
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent intent) {
        return null;
    }

    public void requestFocusInternal() {
        if (mAudio == null) return;
        if (mHasFocus) return;
        try {
            AudioAttributes attrs = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build();
            if (mFocusRequest == null) {
                mFocusRequest = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                    .setAudioAttributes(attrs)
                    .setOnAudioFocusChangeListener(mFocusListener)
                    .setWillPauseWhenDucked(false)
                    .build();
            }
            int result = mAudio.requestAudioFocus(mFocusRequest);
            if (result == AudioManager.AUDIOFOCUS_REQUEST_GRANTED) mHasFocus = true;
        } catch (Throwable ignored) {}
    }

    public void abandonFocusInternal() {
        if (mAudio == null || !mHasFocus) return;
        try {
            if (mFocusRequest != null && Build.VERSION.SDK_INT >= 26) mAudio.abandonAudioFocusRequest(mFocusRequest);
        } catch (Throwable ignored) {}
        mHasFocus = false;
    }
}
