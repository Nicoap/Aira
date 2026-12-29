package com.nicoap.aira;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.drawable.Icon;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.net.Uri;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;

/** Media session + MediaStyle notification styled with the active Aira theme. */
public final class MediaBridge {
    private static native void nativeMediaToggle();
    private static native void nativeMediaNext();
    private static native void nativeMediaPrev();
    private static native void nativeMediaSeek(long ms);

    private static Activity sActivity;
    private static MediaSession sSession;
    private static NotificationManager sManager;
    private static final Handler sMain = new Handler(Looper.getMainLooper());
    private static final String CHANNEL_ID = "aira_playback";
    private static final int NOTIFICATION_ID = 1001;
    private static final String ACTION = "com.nicoap.aira.MEDIA_CONTROL";

    private static boolean sHasTrack = false;
    private static String sTitle = "";
    private static String sArtist = "";
    private static String sCoverUrl = "";
    private static Bitmap sCover;
    private static boolean sPlaying = false;
    private static long sPositionMs = 0;
    private static long sDurationMs = 0;
    private static int sAccent = 0xFFFDC5E2;
    private static int sBackground = 0xFF0F0E27;
    private static BroadcastReceiver sReceiver;

    private MediaBridge() {}

    public static void init(final Activity activity) {
        sMain.post(new Runnable() {
            @Override public void run() {
                try {
                    sActivity = activity;
                    sManager = (NotificationManager) activity.getSystemService(Context.NOTIFICATION_SERVICE);
                    if (Build.VERSION.SDK_INT >= 26) {
                        NotificationChannel channel = new NotificationChannel(CHANNEL_ID, "Aira playback", NotificationManager.IMPORTANCE_LOW);
                        channel.setShowBadge(false);
                        channel.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
                        sManager.createNotificationChannel(channel);
                    }
                    sSession = new MediaSession(activity, "Aira");
                    sSession.setCallback(new MediaSession.Callback() {
                        @Override public void onPlay() { nativeMediaToggle(); }
                        @Override public void onPause() { nativeMediaToggle(); }
                        @Override public void onSkipToNext() { nativeMediaNext(); }
                        @Override public void onSkipToPrevious() { nativeMediaPrev(); }
                        @Override public void onSeekTo(long pos) { nativeMediaSeek(pos); }
                    });
                    sSession.setActive(true);
                    if (sReceiver == null) {
                        sReceiver = new BroadcastReceiver() {
                            @Override public void onReceive(Context context, Intent intent) {
                                String cmd = intent == null ? "" : intent.getStringExtra("cmd");
                                if ("toggle".equals(cmd)) nativeMediaToggle();
                                else if ("next".equals(cmd)) nativeMediaNext();
                                else if ("prev".equals(cmd)) nativeMediaPrev();
                            }
                        };
                        IntentFilter filter = new IntentFilter(ACTION);
                        if (Build.VERSION.SDK_INT >= 33) {
                            activity.registerReceiver(sReceiver, filter, Context.RECEIVER_NOT_EXPORTED);
                        } else {
                            activity.registerReceiver(sReceiver, filter);
                        }
                    }
                    if (Build.VERSION.SDK_INT >= 33
                            && activity.checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) {
                        try {
                            activity.requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, 41);
                        } catch (Throwable ignored) {}
                    }
                } catch (Throwable ignored) {}
            }
        });
    }

    public static void setTheme(final int accent, final int background) {
        sAccent = accent;
        sBackground = background;
        sMain.post(new Runnable() { @Override public void run() { rebuild(); }});
    }

    public static void update(final boolean hasTrack, final String title, final String artist,
                              final String coverUrl, final boolean playing,
                              final long positionMs, final long durationMs) {
        sMain.post(new Runnable() {
            @Override public void run() {
                boolean coverChanged = !coverUrl.equals(sCoverUrl);
                boolean metaChanged = sHasTrack != hasTrack || !title.equals(sTitle)
                    || !artist.equals(sArtist) || coverChanged || sPlaying != playing;
                sHasTrack = hasTrack;
                sTitle = title == null ? "" : title;
                sArtist = artist == null ? "" : artist;
                sPlaying = playing;
                sPositionMs = Math.max(0, positionMs);
                sDurationMs = Math.max(0, durationMs);
                if (coverChanged) {
                    sCoverUrl = coverUrl == null ? "" : coverUrl;
                    sCover = null;
                    if (hasTrack && !sCoverUrl.isEmpty()) loadCover(sCoverUrl);
                }
                if (metaChanged || hasTrack) rebuild();
            }
        });
    }

    private static void loadCover(final String url) {
        new Thread(new Runnable() {
            @Override public void run() {
                try {
                    HttpURLConnection conn = (HttpURLConnection) new URL(url).openConnection();
                    conn.setConnectTimeout(8000);
                    conn.setReadTimeout(8000);
                    conn.setRequestProperty("User-Agent", "Mozilla/5.0");
                    InputStream in = conn.getInputStream();
                    ByteArrayOutputStream out = new ByteArrayOutputStream();
                    byte[] buf = new byte[16384];
                    int n;
                    while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
                    in.close();
                    final Bitmap bmp = BitmapFactory.decodeByteArray(out.toByteArray(), 0, out.size());
                    if (bmp != null) {
                        sMain.post(new Runnable() {
                            @Override public void run() {
                                if (url.equals(sCoverUrl)) { sCover = bmp; rebuild(); }
                            }
                        });
                    }
                } catch (Throwable ignored) {}
            }
        }).start();
    }

    private static PendingIntent actionIntent(String cmd, int requestCode) {
        Intent intent = new Intent(ACTION);
        intent.setPackage(sActivity.getPackageName());
        intent.putExtra("cmd", cmd);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
        return PendingIntent.getBroadcast(sActivity, requestCode, intent, flags);
    }

    private static void updateSession() {
        if (sSession == null) return;
        int state = !sHasTrack ? PlaybackState.STATE_STOPPED : (sPlaying ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED);
        PlaybackState.Builder pb = new PlaybackState.Builder()
            .setActions(PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE
                | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_SKIP_TO_NEXT
                | PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_SEEK_TO)
            .setState(state, sPositionMs, 1.0f);
        sSession.setPlaybackState(pb.build());
        MediaMetadata.Builder mb = new MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, sTitle)
            .putString(MediaMetadata.METADATA_KEY_ARTIST, sArtist)
            .putLong(MediaMetadata.METADATA_KEY_DURATION, sDurationMs);
        if (sCover != null) mb.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, sCover);
        sSession.setMetadata(mb.build());
        sSession.setActive(sHasTrack);
    }

    private static void rebuild() {
        if (sActivity == null || sManager == null) return;
        updateSession();
        if (!sHasTrack) {
            try { sManager.cancel(NOTIFICATION_ID); } catch (Throwable ignored) {}
            return;
        }
        try {
            Notification.Builder b = new Notification.Builder(sActivity, CHANNEL_ID);
            b.setSmallIcon(android.R.drawable.ic_media_play);
            b.setContentTitle(sTitle);
            b.setContentText(sArtist);
            b.setColor(sAccent);
            if (Build.VERSION.SDK_INT >= 26) b.setColorized(true);
            b.setVisibility(Notification.VISIBILITY_PUBLIC);
            b.setOngoing(sPlaying);
            b.setOnlyAlertOnce(true);
            b.setShowWhen(false);
            if (sCover != null) b.setLargeIcon(sCover);
            if (sDurationMs > 0) b.setProgress(1000, (int) Math.min(1000, sDurationMs > 0 ? (sPositionMs * 1000 / sDurationMs) : 0), false);
            Intent launch = sActivity.getPackageManager().getLaunchIntentForPackage(sActivity.getPackageName());
            if (launch != null) {
                int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
                b.setContentIntent(PendingIntent.getActivity(sActivity, 0, launch, flags));
            }
            Notification.Action prev = new Notification.Action.Builder(
                Icon.createWithResource(sActivity, android.R.drawable.ic_media_previous), "Previous", actionIntent("prev", 1)).build();
            Notification.Action toggle = new Notification.Action.Builder(
                Icon.createWithResource(sActivity, sPlaying ? android.R.drawable.ic_media_pause : android.R.drawable.ic_media_play),
                sPlaying ? "Pause" : "Play", actionIntent("toggle", 2)).build();
            Notification.Action next = new Notification.Action.Builder(
                Icon.createWithResource(sActivity, android.R.drawable.ic_media_next), "Next", actionIntent("next", 3)).build();
            b.addAction(prev);
            b.addAction(toggle);
            b.addAction(next);
            Notification.MediaStyle style = new Notification.MediaStyle()
                .setMediaSession(sSession.getSessionToken())
                .setShowActionsInCompactView(0, 1, 2);
            b.setStyle(style);
            sManager.notify(NOTIFICATION_ID, b.build());
        } catch (Throwable ignored) {}
    }
}
