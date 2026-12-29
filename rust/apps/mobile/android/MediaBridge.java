package com.nicoap.aira;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.graphics.drawable.Icon;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.MediaPlayer;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.HashMap;

/**
 * Media player + MediaSession + system MediaStyle controller.
 * The player lives behind PlaybackService so it keeps running after the activity/task is gone.
 */
public final class MediaBridge {
    private static native void nativeMediaToggle();
    private static native void nativeMediaNext();
    private static native void nativeMediaPrev();
    private static native void nativeMediaSeek(long ms);
    private static native void nativeMediaShuffle();
    private static native void nativeMediaRepeat();
    private static native void nativeMediaLike();
    private static native void nativeMediaDislike();
    private static native void nativeMediaState(boolean playing, long positionMs);
    private static native void nativeMediaPosition(long positionMs);
    private static native void nativeWallpaperPicked(String path);
    private static native void nativeLoginCookie(String cookie);
    private static native void nativeLoginCancelled();
    private static native void nativeBackPressed();

    private static Context sAppContext;
    private static Activity sActivity;
    private static MediaSession sSession;
    private static NotificationManager sManager;
    private static Service sService;
    private static boolean sForegroundActive = false;
    private static final Handler sMain = new Handler(Looper.getMainLooper());
    private static final String CHANNEL_ID = "aira_playback_fg";
    private static final int NOTIFICATION_ID = 1001;
    private static final String ACTION_CONTROL = "com.nicoap.aira.action.MEDIA_CONTROL";
    private static final String ACTION_SHUFFLE = "aira.shuffle";
    private static final String ACTION_REPEAT = "aira.repeat";

    private static MediaPlayer sPlayer;
    private static long sAudioId = 0;
    private static boolean sHasTrack = false;
    private static String sTitle = "";
    private static String sArtist = "";
    private static String sCoverUrl = "";
    private static Bitmap sCover;
    private static boolean sPlaying = false;
    private static boolean sPausedForFocus = false;
    private static boolean sLiked = false;
    private static boolean sDisliked = false;
    private static boolean sShuffle = false;
    private static String sRepeat = "off";
    private static String sWallpaperPath = "";
    private static Bitmap sWallpaper;
    private static long sPositionMs = 0;
    private static long sDurationMs = 0;
    private static int sAccent = 0xFFFDC5E2;
    private static int sBackground = 0xFF0F0E27;
    private static int sText = 0xFFF2F2F2;
    private static int sSurface = 0xFF1B1A23;
    private static final HashMap<String, Bitmap> sIcons = new HashMap<>();
    private static String sLauncherPreset = "graphite";
    private static float sSpeed = 1.0f;
    private static float sPitch = 1.0f;
    private static float sUserVolume = 1.0f;
    private static float sPreampGain = 1.0f;
    private static boolean sNormalize = false;
    private static boolean sEqEnabled = false;
    private static float[] sEqBands = new float[]{0,0,0,0,0,0,0,0,0,0};
    private static float sPreampDb = 0f;
    private static float sDuck = 1.0f;
    private static android.media.audiofx.LoudnessEnhancer sLoudness;
    private static android.media.audiofx.Equalizer sEq;

    private MediaBridge() {}

    private static void post(Runnable r) {
        if (Looper.myLooper() == Looper.getMainLooper()) r.run();
        else sMain.post(r);
    }

    public static void init(final Activity activity) {
        sMain.post(new Runnable() {
            @Override public void run() {
                try {
                    sActivity = activity;
                    sAppContext = activity.getApplicationContext();
                    sManager = (NotificationManager) sAppContext.getSystemService(Context.NOTIFICATION_SERVICE);
                    if (Build.VERSION.SDK_INT >= 26) {
                        NotificationChannel channel = new NotificationChannel(CHANNEL_ID, "Aira playback", NotificationManager.IMPORTANCE_LOW);
                        channel.setShowBadge(false);
                        channel.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
                        channel.setSound(null, null);
                        channel.enableVibration(false);
                        channel.enableLights(false);
                        sManager.createNotificationChannel(channel);
                    }
                    if (sSession == null) {
                        sSession = new MediaSession(sAppContext, "Aira");
                        sSession.setCallback(new MediaSession.Callback() {
                            @Override public void onPlay() { handleCommand("play", -1); }
                            @Override public void onPause() { handleCommand("pause", -1); }
                            @Override public void onSkipToNext() { handleCommand("next", -1); }
                            @Override public void onSkipToPrevious() { handleCommand("prev", -1); }
                            @Override public void onSeekTo(long pos) { handleCommand("seek", pos); }
                            @Override public void onStop() { handleCommand("pause", -1); }
                            @Override public void onCustomAction(String action, Bundle extras) {
                                if (ACTION_SHUFFLE.equals(action)) nativeMediaShuffle();
                                else if (ACTION_REPEAT.equals(action)) nativeMediaRepeat();
                            }
                        });
                        sSession.setActive(false);
                    }
                    if (Build.VERSION.SDK_INT >= 33
                            && activity.checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) {
                        try {
                            activity.requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, 41);
                        } catch (Throwable ignored) {}
                    }
                    applyLauncherTheme();
                } catch (Throwable ignored) {}
            }
        });
    }

    public static void startBrowserLogin() {
        post(new Runnable() { @Override public void run() {
            try {
                android.content.Intent intent = new android.content.Intent(sActivity, LoginWebActivity.class);
                sActivity.startActivity(intent);
            } catch (Throwable ignored) {}
        }});
    }

    public static void notifyLoginCookie(final String cookie) {
        try { nativeLoginCookie(cookie); } catch (Throwable ignored) {}
    }

    public static void notifyLoginCancelled() {
        try { nativeLoginCancelled(); } catch (Throwable ignored) {}
    }

    public static void notifyBackPressed() {
        try { nativeBackPressed(); } catch (Throwable ignored) {}
    }

    public static void finishActivity() {
        post(new Runnable() { @Override public void run() {
            try { if (sActivity != null) sActivity.finish(); } catch (Throwable ignored) {}
        }});
    }

    public static void shareText(final String text, final String title) {
        sMain.post(new Runnable() { @Override public void run() {
            try {
                Intent send = new Intent(Intent.ACTION_SEND);
                send.setType("text/plain");
                send.putExtra(Intent.EXTRA_TEXT, text);
                send.putExtra(Intent.EXTRA_SUBJECT, title);
                Intent chooser = Intent.createChooser(send, title);
                chooser.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                sAppContext.startActivity(chooser);
            } catch (Throwable ignored) {}
        }});
    }

    public static void openUrl(final String url) {
        post(new Runnable() { @Override public void run() {
            try {
                android.content.Intent intent = new android.content.Intent(android.content.Intent.ACTION_VIEW, android.net.Uri.parse(url));
                intent.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
                (sActivity != null ? sActivity : sAppContext).startActivity(intent);
            } catch (Throwable ignored) {}
        }});
    }

    public static void pickWallpaper() {
        post(new Runnable() { @Override public void run() { AiraActivity.launchPicker(sActivity); }});
    }

    public static void notifyWallpaperPicked(final String path) {
        try { nativeWallpaperPicked(path); } catch (Throwable ignored) {}
    }

    public static void setSpeed(final float speed) {
        sSpeed = Math.max(0.25f, Math.min(3.0f, speed));
        post(new Runnable() { @Override public void run() { applyPlaybackParams(); }});
    }

    public static void setPitch(final float semitones) {
        double ratio = Math.pow(2.0, Math.max(-12.0, Math.min(12.0, semitones)) / 12.0);
        sPitch = (float) Math.max(0.25, Math.min(4.0, ratio));
        post(new Runnable() { @Override public void run() { applyPlaybackParams(); }});
    }

    public static void setPlayerVolume(final float volume) {
        sUserVolume = Math.max(0.0f, Math.min(1.0f, volume));
        post(new Runnable() { @Override public void run() { applyVolume(); }});
    }

    public static void setNormalize(final boolean enabled) {
        sNormalize = enabled;
        post(new Runnable() { @Override public void run() { applyAudioEffects(); }});
    }

    public static void setPreamp(final float db) {
        sPreampDb = Math.max(-20f, Math.min(20f, db));
        sPreampGain = (float) Math.pow(10.0, sPreampDb / 20.0);
        post(new Runnable() { @Override public void run() { applyVolume(); }});
    }

    private static void applyVolume() {
        try {
            if (sPlayer == null) return;
            float v = Math.max(0.0f, Math.min(1.0f, sPreampGain * sUserVolume)) * sDuck;
            sPlayer.setVolume(v, v);
        } catch (Throwable ignored) {}
    }

    public static void setEqualizer(final boolean enabled, final String bandsCsv) {
        sEqEnabled = enabled;
        try {
            String[] parts = bandsCsv == null ? new String[0] : bandsCsv.split(",");
            float[] bands = new float[10];
            for (int i = 0; i < 10; i++) {
                bands[i] = i < parts.length ? Float.parseFloat(parts[i]) : 0f;
            }
            sEqBands = bands;
        } catch (Throwable ignored) {}
        post(new Runnable() { @Override public void run() { applyAudioEffects(); }});
    }

    private static void applyPlaybackParams() {
        if (sPlayer == null) return;
        try {
            android.media.PlaybackParams pp = sPlayer.getPlaybackParams();
            pp.setSpeed(sSpeed);
            pp.setPitch(sPitch);
            sPlayer.setPlaybackParams(pp);
        } catch (Throwable ignored) {}
        applyVolume();
    }

    private static void releaseAudioEffects() {
        try { if (sLoudness != null) { sLoudness.release(); sLoudness = null; } } catch (Throwable ignored) {}
        try { if (sEq != null) { sEq.release(); sEq = null; } } catch (Throwable ignored) {}
    }

    private static void applyAudioEffects() {
        if (sPlayer == null) return;
        try {
            if (sLoudness != null) { sLoudness.release(); sLoudness = null; }
            if (sNormalize) {
                sLoudness = new android.media.audiofx.LoudnessEnhancer(sPlayer.getAudioSessionId());
                sLoudness.setTargetGain(500);
                sLoudness.setEnabled(true);
            }
        } catch (Throwable ignored) {}
        try {
            if (sEq != null) { sEq.release(); sEq = null; }
            if (sEqEnabled && sEqBands != null) {
                android.media.audiofx.Equalizer eq = new android.media.audiofx.Equalizer(0, sPlayer.getAudioSessionId());
                short[] range = eq.getBandLevelRange();
                short num = eq.getNumberOfBands();
                float[] coreFreqs = {31f, 62f, 125f, 250f, 500f, 1000f, 2000f, 4000f, 8000f, 16000f};
                for (short b = 0; b < num; b++) {
                    float centerKhz = eq.getCenterFreq(b) / 1000f;
                    int nearest = 0; float best = Float.MAX_VALUE;
                    for (int i = 0; i < coreFreqs.length; i++) {
                        float diff = Math.abs(coreFreqs[i] - centerKhz);
                        if (diff < best) { best = diff; nearest = i; }
                    }
                    float db = Math.max(-12f, Math.min(12f, sEqBands[nearest]));
                    int level = Math.round(range[0] + (range[1] - range[0]) * ((db + 12f) / 24f));
                    level = Math.max(range[0], Math.min(range[1], level));
                    eq.setBandLevel(b, (short) level);
                }
                eq.setEnabled(true);
                sEq = eq;
            }
        } catch (Throwable ignored) {}
    }

    public static void setLauncherTheme(final String preset) {
        sLauncherPreset = preset == null ? "graphite" : preset;
        post(new Runnable() { @Override public void run() { applyLauncherTheme(); }});
    }

    private static void applyLauncherTheme() {
        if (sActivity == null) return;
        try {
            PackageManager pm = sActivity.getPackageManager();
            String[] presets = {"graphite", "midnight", "nord", "sepia", "paper"};
            for (String p : presets) {
                String label = Character.toUpperCase(p.charAt(0)) + p.substring(1);
                android.content.ComponentName comp = new android.content.ComponentName(sActivity.getPackageName(), "com.nicoap.aira.Launcher" + label);
                int desired = p.equals(sLauncherPreset)
                    ? PackageManager.COMPONENT_ENABLED_STATE_ENABLED
                    : PackageManager.COMPONENT_ENABLED_STATE_DISABLED;
                int current = pm.getComponentEnabledSetting(comp);
                if (current != desired) {
                    pm.setComponentEnabledSetting(comp, desired, PackageManager.DONT_KILL_APP);
                }
            }
        } catch (Throwable ignored) {}
    }

    public static void setTheme(final int accent, final int background, final int text, final int surface) {
        boolean changed = accent != sAccent || background != sBackground || text != sText || surface != sSurface;
        sAccent = accent;
        sBackground = background;
        sText = text;
        sSurface = surface;
        if (changed) {
            post(new Runnable() {
                @Override public void run() {
                    if (sHasTrack && sService != null) refreshNotification();
                    else updateSession();
                }
            });
        }
    }

    public static void update(final boolean hasTrack, final String title, final String artist,
                              final String coverUrl, final boolean playing,
                              final boolean liked, final boolean disliked, final boolean shuffle,
                              final String repeat, final String wallpaperPath,
                              final long positionMs, final long durationMs) {
        post(new Runnable() {
            @Override public void run() {
                boolean coverChanged = !coverUrl.equals(sCoverUrl);
                boolean wallpaperChanged = !wallpaperPath.equals(sWallpaperPath);
                sHasTrack = hasTrack;
                sTitle = title == null ? "" : title;
                sArtist = artist == null ? "" : artist;
                sPlaying = playing;
                sLiked = liked;
                sDisliked = disliked;
                sShuffle = shuffle;
                sRepeat = repeat == null ? "off" : repeat;
                sPositionMs = Math.max(0, positionMs);
                sDurationMs = Math.max(0, durationMs);
                if (coverChanged) {
                    sCoverUrl = coverUrl == null ? "" : coverUrl;
                    sCover = null;
                    if (hasTrack && !sCoverUrl.isEmpty()) loadCover(sCoverUrl);
                }
                if (wallpaperChanged) {
                    sWallpaperPath = wallpaperPath == null ? "" : wallpaperPath;
                    sWallpaper = null;
                    if (!sWallpaperPath.isEmpty()) loadWallpaper(sWallpaperPath);
                }
                if (sHasTrack && sService != null) refreshNotification();
                else updateSession();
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
                        post(new Runnable() {
                            @Override public void run() {
                                if (url.equals(sCoverUrl)) {
                                    sCover = bmp;
                                    if (sHasTrack && sService != null) refreshNotification();
                                    else updateSession();
                                }
                            }
                        });
                    }
                } catch (Throwable ignored) {}
            }
        }).start();
    }

    private static void loadWallpaper(final String path) {
        new Thread(new Runnable() {
            @Override public void run() {
                try {
                    File f = new File(path);
                    if (!f.exists()) return;
                    BitmapFactory.Options opts = new BitmapFactory.Options();
                    opts.inJustDecodeBounds = true;
                    BitmapFactory.decodeFile(path, opts);
                    int sample = 1;
                    while (opts.outWidth / sample > 1080) sample *= 2;
                    BitmapFactory.Options real = new BitmapFactory.Options();
                    real.inSampleSize = sample;
                    final Bitmap bmp = BitmapFactory.decodeFile(path, real);
                    if (bmp != null) {
                        post(new Runnable() {
                            @Override public void run() {
                                if (path.equals(sWallpaperPath)) {
                                    sWallpaper = bmp;
                                    if (sHasTrack && sService != null) refreshNotification();
                                }
                            }
                        });
                    }
                } catch (Throwable ignored) {}
            }
        }).start();
    }

    public static void onServiceReady(Service service) {
        post(new Runnable() { @Override public void run() { sService = service; }});
    }

    public static void onServiceStart(final Service service) {
        post(new Runnable() {
            @Override public void run() {
                sService = service;
                try {
                    Notification n = buildNotification();
                    updateSession();
                    if (Build.VERSION.SDK_INT >= 29) {
                        service.startForeground(NOTIFICATION_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
                    } else {
                        service.startForeground(NOTIFICATION_ID, n);
                    }
                    sForegroundActive = true;
                    if (sHasTrack) refreshNotification();
                } catch (Throwable ignored) {}
            }
        });
    }

    public static void onServiceDestroy(Service service) {
        if (sService == service) {
            sService = null;
            sForegroundActive = false;
        }
    }

    private static void ensureService() {
        if (sAppContext == null) return;
        if (sService == null || !PlaybackService.isRunning()) PlaybackService.ensure(sAppContext);
    }

    private static void refreshNotification() {
        if (sService == null || sManager == null) { updateSession(); return; }
        try {
            updateSession();
            Notification n = buildNotification();
            if (!sForegroundActive) {
                if (Build.VERSION.SDK_INT >= 29) {
                    sService.startForeground(NOTIFICATION_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
                } else {
                    sService.startForeground(NOTIFICATION_ID, n);
                }
                sForegroundActive = true;
            } else {
                sManager.notify(NOTIFICATION_ID, n);
            }
        } catch (Throwable ignored) {}
    }

    private static PendingIntent controlIntent(String cmd, int requestCode, long pos) {
        Intent intent = new Intent(sAppContext, PlaybackService.class);
        intent.setAction(ACTION_CONTROL);
        intent.putExtra("cmd", cmd);
        if (pos >= 0) intent.putExtra("pos", pos);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
        return PendingIntent.getService(sAppContext, requestCode, intent, flags);
    }

    private static int resId(String name, String type) {
        try {
            if (sAppContext == null) return 0;
            return sAppContext.getResources().getIdentifier(name, type, sAppContext.getPackageName());
        } catch (Throwable ignored) { return 0; }
    }

    private static Bitmap makeIcon(int kind, int color, boolean active) {
        int size = 96;
        Bitmap bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
        Canvas c = new Canvas(bmp);
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        p.setColor(color);
        p.setStyle(Paint.Style.STROKE);
        p.setStrokeWidth(7f);
        p.setStrokeCap(Paint.Cap.ROUND);
        p.setStrokeJoin(Paint.Join.ROUND);
        float s = size / 24f;
        if (kind == 0) {
            Path path = new Path();
            path.moveTo(17*s, 5*s); path.lineTo(17*s, 19*s); path.lineTo(8*s, 12*s); path.close();
            p.setStyle(Paint.Style.FILL); c.drawPath(path, p);
            c.drawRect(5*s, 5*s, 8*s, 19*s, p);
        } else if (kind == 1) {
            Path path = new Path();
            path.moveTo(8*s, 5*s); path.lineTo(20*s, 12*s); path.lineTo(8*s, 19*s); path.close();
            p.setStyle(Paint.Style.FILL); c.drawPath(path, p);
        } else if (kind == 2) {
            p.setStyle(Paint.Style.FILL);
            c.drawRoundRect(new RectF(6*s, 5*s, 10*s, 19*s), 1.5f*s, 1.5f*s, p);
            c.drawRoundRect(new RectF(14*s, 5*s, 18*s, 19*s), 1.5f*s, 1.5f*s, p);
        } else if (kind == 3) {
            Path path = new Path();
            path.moveTo(7*s, 5*s); path.lineTo(7*s, 19*s); path.lineTo(16*s, 12*s); path.close();
            p.setStyle(Paint.Style.FILL); c.drawPath(path, p);
            c.drawRect(16*s, 5*s, 19*s, 19*s, p);
        } else if (kind == 4) {
            c.drawLine(4*s, 7*s, 17*s, 17*s, p);
            c.drawLine(4*s, 17*s, 17*s, 7*s, p);
            c.drawLine(14*s, 7*s, 19*s, 7*s, p);
            c.drawLine(19*s, 7*s, 19*s, 12*s, p);
            c.drawLine(14*s, 17*s, 19*s, 17*s, p);
            c.drawLine(19*s, 17*s, 19*s, 12*s, p);
        } else if (kind == 5) {
            Path r = new Path();
            r.addRoundRect(new RectF(5*s, 7*s, 19*s, 17*s), 4*s, 4*s, Path.Direction.CW);
            c.drawPath(r, p);
            c.drawLine(15*s, 4.5f*s, 18.5f*s, 7.5f*s, p);
            c.drawLine(15*s, 10.5f*s, 18.5f*s, 7.5f*s, p);
            if ("one".equals(sRepeat)) {
                p.setStyle(Paint.Style.FILL); p.setTextSize(10*s); p.setTextAlign(Paint.Align.CENTER);
                c.drawText("1", 12*s, 16*s, p);
            }
        } else if (kind == 6) {
            Path h = heartPath(s);
            if (active) { p.setStyle(Paint.Style.FILL); c.drawPath(h, p); }
            else c.drawPath(h, p);
        } else if (kind == 7) {
            Path h = heartPath(s);
            p.setStyle(Paint.Style.STROKE);
            c.drawPath(h, p);
            c.drawLine(4*s, 4*s, 20*s, 20*s, p);
        }
        return bmp;
    }

    private static Path heartPath(float s) {
        Path h = new Path();
        h.moveTo(12*s, 20*s);
        h.cubicTo(9.5f*s, 17.8f*s, 4*s, 14*s, 4*s, 9*s);
        h.cubicTo(4*s, 6.2f*s, 6.2f*s, 4*s, 9*s, 4*s);
        h.cubicTo(10.6f*s, 4*s, 11.5f*s, 4.8f*s, 12*s, 5.8f*s);
        h.cubicTo(12.5f*s, 4.8f*s, 13.4f*s, 4*s, 15*s, 4*s);
        h.cubicTo(17.8f*s, 4*s, 20*s, 6.2f*s, 20*s, 9*s);
        h.cubicTo(20*s, 14*s, 14.5f*s, 17.8f*s, 12*s, 20*s);
        h.close();
        return h;
    }

    private static Icon actionIcon(int androidRes, int fallbackKind, int color, boolean active) {
        try {
            if (androidRes != 0) return Icon.createWithResource(sAppContext, androidRes);
        } catch (Throwable ignored) {}
        return Icon.createWithBitmap(makeIcon(fallbackKind, color, active));
    }

    private static Icon themeIcon(int kind, int color, boolean active) {
        String res = kind == 4 ? "ic_media_shuffle" : (kind == 5 ? ("one".equals(sRepeat) ? "ic_media_repeat_one" : "ic_media_repeat") : "");
        int id = res.isEmpty() ? 0 : resId(res, "drawable");
        if (id != 0) {
            try { return Icon.createWithResource(sAppContext, id); } catch (Throwable ignored) {}
        }
        return Icon.createWithBitmap(makeIcon(kind, color, active));
    }

    private static Notification.Action action(int iconRes, int fallbackKind, int color, boolean active, String label, String cmd, int req) {
        return new Notification.Action.Builder(actionIcon(iconRes, fallbackKind, color, active), label, controlIntent(cmd, req, -1)).build();
    }

    private static void updateSession() {
        if (sSession == null) return;
        int state = !sHasTrack ? PlaybackState.STATE_STOPPED : (sPlaying ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED);
        PlaybackState.Builder pb = new PlaybackState.Builder()
            .setActions(PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE
                | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_SKIP_TO_NEXT
                | PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_SEEK_TO)
            .setState(state, sPositionMs, sPlaying ? 1.0f : 0.0f);
        if (sHasTrack) {
            int shuffleIcon = resId("ic_media_shuffle", "drawable");
            if (shuffleIcon != 0) {
                try {
                    pb.addCustomAction(new PlaybackState.CustomAction.Builder(ACTION_SHUFFLE, "Shuffle", shuffleIcon).build());
                } catch (Throwable ignored) {}
            }
            int repeatIcon = resId("one".equals(sRepeat) ? "ic_media_repeat_one" : "ic_media_repeat", "drawable");
            if (repeatIcon != 0) {
                try {
                    pb.addCustomAction(new PlaybackState.CustomAction.Builder(ACTION_REPEAT, "Repeat", repeatIcon).build());
                } catch (Throwable ignored) {}
            }
        }
        sSession.setPlaybackState(pb.build());
        MediaMetadata.Builder mb = new MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, sTitle)
            .putString(MediaMetadata.METADATA_KEY_ARTIST, sArtist)
            .putLong(MediaMetadata.METADATA_KEY_DURATION, sDurationMs);
        if (sCover != null) {
            mb.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, sCover);
            mb.putBitmap(MediaMetadata.METADATA_KEY_ART, sCover);
        }
        sSession.setMetadata(mb.build());
        sSession.setActive(sHasTrack);
    }

    private static Notification buildNotification() {
        Notification.Builder b = new Notification.Builder(sAppContext, CHANNEL_ID);
        int statIcon = resId("ic_stat_aira", "drawable");
        if (statIcon == 0) statIcon = android.R.drawable.ic_media_play;
        b.setSmallIcon(statIcon);
        b.setContentTitle(sHasTrack ? sTitle : "Aira");
        b.setContentText(sHasTrack ? sArtist : "");
        b.setColor(sAccent);
        try { b.setColorized(true); } catch (Throwable ignored) {}
        b.setVisibility(Notification.VISIBILITY_PUBLIC);
        b.setOngoing(true);
        b.setOnlyAlertOnce(true);
        b.setShowWhen(false);
        b.setCategory(Notification.CATEGORY_TRANSPORT);
        if (sCover != null) b.setLargeIcon(sCover);
        if (sHasTrack && sDurationMs > 0) {
            b.setProgress(1000, (int) Math.max(0, Math.min(1000, sPositionMs * 1000 / sDurationMs)), false);
        }
        try {
            Intent launch = sAppContext.getPackageManager().getLaunchIntentForPackage(sAppContext.getPackageName());
            if (launch != null) {
                launch.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
                int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
                b.setContentIntent(PendingIntent.getActivity(sAppContext, 0, launch, flags));
            }
        } catch (Throwable ignored) {}

        int toggleIcon = sPlaying ? android.R.drawable.ic_media_pause : android.R.drawable.ic_media_play;
        int toggleKind = sPlaying ? 2 : 1;
        Notification.Action prev = action(android.R.drawable.ic_media_previous, 0, sText, false, "Previous", "prev", 1);
        Notification.Action toggle = action(toggleIcon, toggleKind, sAccent, false, sPlaying ? "Pause" : "Play", "toggle", 2);
        Notification.Action next = action(android.R.drawable.ic_media_next, 3, sText, false, "Next", "next", 3);
        Notification.Action shuffle = new Notification.Action.Builder(
            themeIcon(4, sShuffle ? sAccent : sText, sShuffle), "Shuffle", controlIntent("shuffle", 4, -1)).build();
        Notification.Action repeat = new Notification.Action.Builder(
            themeIcon(5, !"off".equals(sRepeat) ? sAccent : sText, !"off".equals(sRepeat)), "Repeat", controlIntent("repeat", 5, -1)).build();
        b.addAction(prev);
        b.addAction(toggle);
        b.addAction(next);
        b.addAction(shuffle);
        b.addAction(repeat);
        try {
            Notification.MediaStyle style = new Notification.MediaStyle();
            style.setMediaSession(sSession.getSessionToken());
            style.setShowActionsInCompactView(0, 1, 2);
            b.setStyle(style);
        } catch (Throwable ignored) {}
        return b.build();
    }

    private static void releasePlayerInternal(boolean abandonFocus) {
        releaseAudioEffects();
        if (sPlayer != null) {
            try { sPlayer.reset(); } catch (Throwable ignored) {}
            try { sPlayer.release(); } catch (Throwable ignored) {}
            sPlayer = null;
        }
        sPlaying = false;
        if (abandonFocus) PlaybackService.abandonAudioFocus();
    }

    private static int safePosition() {
        try { return sPlayer != null ? Math.max(0, sPlayer.getCurrentPosition()) : (int) sPositionMs; }
        catch (Throwable ignored) { return (int) Math.max(0, sPositionMs); }
    }

    private static int safeDuration() {
        try { return sPlayer != null ? Math.max(0, sPlayer.getDuration()) : (int) sDurationMs; }
        catch (Throwable ignored) { return (int) Math.max(0, sDurationMs); }
    }

    public static void playAudio(final long id, final String url) {
        sMain.post(new Runnable() {
            @Override public void run() {
                try {
                    releasePlayerInternal(false);
                    sAudioId = id;
                    sPlaying = false;
                    sPositionMs = 0;
                    sDurationMs = 0;
                    ensureService();
                    final MediaPlayer player = new MediaPlayer();
                    player.setAudioAttributes(new android.media.AudioAttributes.Builder()
                        .setContentType(android.media.AudioAttributes.CONTENT_TYPE_MUSIC)
                        .setUsage(android.media.AudioAttributes.USAGE_MEDIA)
                        .build());
                    player.setOnPreparedListener(new MediaPlayer.OnPreparedListener() {
                        @Override public void onPrepared(MediaPlayer mp) {
                            if (sPlayer != mp) return;
                            try {
                                PlaybackService.requestAudioFocus();
                                mp.start();
                                sPlaying = true;
                                sPositionMs = 0;
                                int d = mp.getDuration();
                                if (d > 0) sDurationMs = d;
                                applyPlaybackParams();
                                applyAudioEffects();
                                EjsBridge.notifyAudioPrepared(id);
                                refreshNotification();
                            } catch (Throwable t) {
                                EjsBridge.notifyAudioError(id, String.valueOf(t));
                            }
                        }
                    });
                    player.setOnErrorListener(new MediaPlayer.OnErrorListener() {
                        @Override public boolean onError(MediaPlayer mp, int what, int extra) {
                            if (sPlayer == mp) { sPlaying = false; refreshNotification(); }
                            EjsBridge.notifyAudioError(id, "MediaPlayer error " + what + "/" + extra);
                            return true;
                        }
                    });
                    player.setOnCompletionListener(new MediaPlayer.OnCompletionListener() {
                        @Override public void onCompletion(MediaPlayer mp) {
                            if (sPlayer != mp) return;
                            try {
                                sPositionMs = sDurationMs > 0 ? sDurationMs : safePosition();
                                sPlaying = false;
                                refreshNotification();
                                EjsBridge.notifyAudioCompleted();
                            } catch (Throwable ignored) {}
                        }
                    });
                    player.setDataSource(url);
                    sPlayer = player;
                    refreshNotification();
                    player.prepareAsync();
                } catch (Throwable t) {
                    EjsBridge.notifyAudioError(id, String.valueOf(t));
                }
            }
        });
    }

    public static void pauseAudio() {
        sMain.post(new Runnable() { @Override public void run() {
            if (sPlayer == null) return;
            try {
                if (sPlayer.isPlaying()) sPlayer.pause();
                sPlaying = false;
                sPositionMs = safePosition();
                refreshNotification();
            } catch (Throwable ignored) {}
        }});
    }

    public static void resumeAudio() {
        sMain.post(new Runnable() { @Override public void run() {
            if (sPlayer == null) return;
            try {
                PlaybackService.requestAudioFocus();
                if (!sPlayer.isPlaying()) sPlayer.start();
                sPlaying = true;
                refreshNotification();
            } catch (Throwable ignored) {}
        }});
    }

    public static void seekAudio(final long ms) {
        sMain.post(new Runnable() { @Override public void run() {
            if (sPlayer == null) return;
            try {
                int target = (int) Math.max(0, ms);
                sPlayer.seekTo(target);
                sPositionMs = target;
                refreshNotification();
            } catch (Throwable ignored) {}
        }});
    }

    public static void releaseAudio() {
        sMain.post(new Runnable() { @Override public void run() {
            releasePlayerInternal(true);
            sHasTrack = false;
            sForegroundActive = false;
            try {
                if (sService != null) {
                    if (Build.VERSION.SDK_INT >= 24) sService.stopForeground(Service.STOP_FOREGROUND_REMOVE);
                    else sService.stopForeground(true);
                    sService.stopSelf();
                }
                if (sManager != null) sManager.cancel(NOTIFICATION_ID);
            } catch (Throwable ignored) {}
            updateSession();
        }});
    }

    public static int audioPosition() { return safePosition(); }
    public static int audioDuration() { return safeDuration(); }
    public static boolean audioIsPlaying() {
        try { return sPlayer != null && sPlayer.isPlaying(); } catch (Throwable ignored) { return false; }
    }

    private static void togglePlayerFromSystem() {
        if (sPlayer == null) return;
        try {
            if (sPlayer.isPlaying()) {
                sPlayer.pause();
                sPlaying = false;
                sPositionMs = safePosition();
                refreshNotification();
                nativeMediaState(false, sPositionMs);
            } else {
                PlaybackService.requestAudioFocus();
                sPlayer.start();
                sPlaying = true;
                sPausedForFocus = false;
                refreshNotification();
                nativeMediaState(true, safePosition());
            }
        } catch (Throwable ignored) {}
    }

    public static void pauseFromSystem(boolean notifyRust) {
        post(new Runnable() { @Override public void run() {
            if (sPlayer == null) return;
            try {
                if (sPlayer.isPlaying()) sPlayer.pause();
                sPlaying = false;
                sPositionMs = safePosition();
                refreshNotification();
                if (notifyRust) nativeMediaState(false, sPositionMs);
            } catch (Throwable ignored) {}
        }});
    }

    public static void handleFocusChange(final int change) {
        post(new Runnable() { @Override public void run() {
            if (sPlayer == null) return;
            try {
                if (change == AudioManager.AUDIOFOCUS_GAIN) {
                    sDuck = 1.0f;
                    applyVolume();
                    if (sPausedForFocus) {
                        sPausedForFocus = false;
                        PlaybackService.requestAudioFocus();
                        sPlayer.start();
                        sPlaying = true;
                        refreshNotification();
                        nativeMediaState(true, safePosition());
                    }
                } else if (change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK) {
                    sDuck = 0.2f;
                    applyVolume();
                } else if (change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
                    if (sPlaying) {
                        sPausedForFocus = true;
                        sPlayer.pause();
                        sPlaying = false;
                        sPositionMs = safePosition();
                        refreshNotification();
                        nativeMediaState(false, sPositionMs);
                    }
                } else if (change == AudioManager.AUDIOFOCUS_LOSS) {
                    sPausedForFocus = false;
                    if (sPlaying) {
                        sPlayer.pause();
                        sPlaying = false;
                        sPositionMs = safePosition();
                        refreshNotification();
                        nativeMediaState(false, sPositionMs);
                    }
                }
            } catch (Throwable ignored) {}
        }});
    }

    public static void handleCommand(final String cmdIn, final long pos) {
        if (cmdIn == null) return;
        post(new Runnable() { @Override public void run() {
            try {
                switch (cmdIn) {
                    case "toggle": togglePlayerFromSystem(); break;
                    case "play":
                        if (sPlayer != null && !sPlaying) togglePlayerFromSystem();
                        break;
                    case "pause":
                        if (sPlayer != null && sPlaying) {
                            sPlayer.pause();
                            sPlaying = false;
                            sPositionMs = safePosition();
                            refreshNotification();
                            nativeMediaState(false, sPositionMs);
                        }
                        break;
                    case "next": nativeMediaNext(); break;
                    case "prev": nativeMediaPrev(); break;
                    case "shuffle": nativeMediaShuffle(); break;
                    case "repeat": nativeMediaRepeat(); break;
                    case "like": nativeMediaLike(); break;
                    case "dislike": nativeMediaDislike(); break;
                    case "seek":
                        if (sPlayer != null && pos >= 0) {
                            sPlayer.seekTo((int) pos);
                            sPositionMs = pos;
                            refreshNotification();
                            nativeMediaPosition(pos);
                        }
                        break;
                    case "stop":
                        releasePlayerInternal(true);
                        sHasTrack = false;
                        sForegroundActive = false;
                        if (sManager != null) sManager.cancel(NOTIFICATION_ID);
                        updateSession();
                        break;
                }
            } catch (Throwable ignored) {}
        }});
    }
}
