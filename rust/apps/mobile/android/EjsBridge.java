package com.nicoap.aira;

import android.app.Activity;
import android.media.AudioAttributes;
import android.media.MediaPlayer;
import android.os.Handler;
import android.os.Looper;
import android.webkit.JavascriptInterface;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.io.ByteArrayOutputStream;
import java.io.FileInputStream;
import java.io.IOException;

/**
 * Runs the bundled EJS signature solver inside Android's system WebView (V8).
 * The native side writes one self-contained HTML page and waits for a callback.
 */
public final class EjsBridge {
    private static native void nativeOnResult(long id, String json);
    private static native void nativeOnError(long id, String message);
    private static native void nativeAudioPrepared(long id);
    private static native void nativeAudioError(long id, String message);

    private static Activity sActivity;
    private static MediaPlayer sPlayer;
    private static final Handler sMain = new Handler(Looper.getMainLooper());

    private EjsBridge() {}

    public static void init(Activity activity) {
        sActivity = activity;
    }

    private static final class Bridge {
        private final long mId;
        private final WebView mView;

        Bridge(long id, WebView view) {
            mId = id;
            mView = view;
        }

        @JavascriptInterface
        public void done(String json) {
            nativeOnResult(mId, json);
            destroy();
        }

        @JavascriptInterface
        public void fail(String message) {
            nativeOnError(mId, message == null ? "unknown JS error" : message);
            destroy();
        }

        private void destroy() {
            sMain.post(new Runnable() {
                @Override public void run() {
                    try {
                        mView.stopLoading();
                        mView.destroy();
                    } catch (Throwable ignored) {}
                }
            });
        }
    }

    public static void solve(final long id, final String path) {
        sMain.post(new Runnable() {
            @Override public void run() {
                try {
                    String html = readFile(path);
                    WebView view = new WebView(sActivity);
                    WebSettings settings = view.getSettings();
                    settings.setJavaScriptEnabled(true);
                    settings.setDomStorageEnabled(true);
                    view.setWebViewClient(new WebViewClient());
                    view.addJavascriptInterface(new Bridge(id, view), "airaBridge");
                    view.loadDataWithBaseURL("https://music.youtube.com", html, "text/html", "utf-8", null);
                } catch (Throwable t) {
                    nativeOnError(id, String.valueOf(t));
                }
            }
        });
    }

    private static String readFile(String path) throws IOException {
        FileInputStream in = new FileInputStream(path);
        try {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[65536];
            int n;
            while ((n = in.read(buffer)) > 0) {
                out.write(buffer, 0, n);
            }
            return new String(out.toByteArray(), "UTF-8");
        } finally {
            in.close();
        }
    }

    public static void playAudio(final long id, final String url) {
        sMain.post(new Runnable() {
            @Override public void run() {
                try {
                    releasePlayerInternal();
                    final MediaPlayer player = new MediaPlayer();
                    player.setAudioAttributes(new AudioAttributes.Builder()
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .build());
                    player.setOnPreparedListener(new MediaPlayer.OnPreparedListener() {
                        @Override public void onPrepared(MediaPlayer mp) {
                            try {
                                mp.start();
                                nativeAudioPrepared(id);
                            } catch (Throwable t) {
                                nativeAudioError(id, String.valueOf(t));
                            }
                        }
                    });
                    player.setOnErrorListener(new MediaPlayer.OnErrorListener() {
                        @Override public boolean onError(MediaPlayer mp, int what, int extra) {
                            nativeAudioError(id, "MediaPlayer error " + what + "/" + extra);
                            return true;
                        }
                    });
                    player.setDataSource(url);
                    sPlayer = player;
                    player.prepareAsync();
                } catch (Throwable t) {
                    nativeAudioError(id, String.valueOf(t));
                }
            }
        });
    }

    private static void releasePlayerInternal() {
        if (sPlayer != null) {
            try { sPlayer.reset(); } catch (Throwable ignored) {}
            try { sPlayer.release(); } catch (Throwable ignored) {}
            sPlayer = null;
        }
    }

    public static void pauseAudio() {
        sMain.post(new Runnable() { @Override public void run() {
            try { if (sPlayer != null && sPlayer.isPlaying()) sPlayer.pause(); } catch (Throwable ignored) {}
        }});
    }

    public static void resumeAudio() {
        sMain.post(new Runnable() { @Override public void run() {
            try { if (sPlayer != null) sPlayer.start(); } catch (Throwable ignored) {}
        }});
    }

    public static void seekAudio(final long ms) {
        sMain.post(new Runnable() { @Override public void run() {
            try { if (sPlayer != null) sPlayer.seekTo((int) Math.max(0, ms)); } catch (Throwable ignored) {}
        }});
    }

    public static void releaseAudio() {
        sMain.post(new Runnable() { @Override public void run() { releasePlayerInternal(); }});
    }

    public static int audioPosition() {
        try { return sPlayer != null ? sPlayer.getCurrentPosition() : 0; } catch (Throwable ignored) { return 0; }
    }

    public static int audioDuration() {
        try { return sPlayer != null ? sPlayer.getDuration() : 0; } catch (Throwable ignored) { return 0; }
    }

    public static boolean audioIsPlaying() {
        try { return sPlayer != null && sPlayer.isPlaying(); } catch (Throwable ignored) { return false; }
    }
}
