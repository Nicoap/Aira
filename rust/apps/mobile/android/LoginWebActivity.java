package com.nicoap.aira;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.webkit.CookieManager;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.util.LinkedHashMap;
import java.util.Map;

/** In-app browser sign-in for YouTube Music; captures the logged-in cookie header automatically. */
public class LoginWebActivity extends Activity {
    private WebView web;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private boolean finishedWithCookie = false;
    private final Runnable poll = new Runnable() {
        @Override public void run() {
            if (finishedWithCookie) return;
            if (captureCookieIfLoggedIn()) return;
            handler.postDelayed(this, 1200);
        }
    };

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        CookieManager manager = CookieManager.getInstance();
        manager.setAcceptCookie(true);
        if (android.os.Build.VERSION.SDK_INT >= 21) manager.setAcceptThirdPartyCookies(null, true);
        web = new WebView(this);
        setContentView(web);
        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setLoadWithOverviewMode(true);
        settings.setUseWideViewPort(true);
        String ua = settings.getUserAgentString();
        if (ua != null) {
            settings.setUserAgentString(ua.replace("; wv", "").replace("Version/4.0 ", ""));
        }
        web.setWebViewClient(new WebViewClient() {
            @Override public void onPageFinished(WebView view, String url) {
                super.onPageFinished(view, url);
                captureCookieIfLoggedIn();
            }
        });
        web.loadUrl("https://accounts.google.com/ServiceLogin?service=youtube&hl=en&continue=https%3A%2F%2Fmusic.youtube.com%2F");
        handler.postDelayed(poll, 1500);
    }

    private static boolean hasCookie(Map<String, String> map, String name) {
        String v = map.get(name);
        return v != null && !v.isEmpty();
    }

    private boolean captureCookieIfLoggedIn() {
        try {
            CookieManager manager = CookieManager.getInstance();
            manager.flush();
            Map<String, String> cookies = new LinkedHashMap<>();
            String[] urls = {"https://music.youtube.com", "https://www.youtube.com", "https://youtube.com"};
            for (String url : urls) {
                String raw = manager.getCookie(url);
                if (raw == null) continue;
                for (String part : raw.split(";")) {
                    int eq = part.indexOf('=');
                    if (eq <= 0) continue;
                    String name = part.substring(0, eq).trim();
                    String value = part.substring(eq + 1).trim();
                    if (!name.isEmpty() && !value.isEmpty()) cookies.put(name, value);
                }
            }
            if (!hasCookie(cookies, "LOGIN_INFO")) return false;
            if (!(hasCookie(cookies, "SAPISID") || hasCookie(cookies, "__Secure-3PAPISID") || hasCookie(cookies, "__Secure-1PAPISID"))) return false;
            StringBuilder sb = new StringBuilder();
            for (Map.Entry<String, String> e : cookies.entrySet()) {
                if (sb.length() > 0) sb.append("; ");
                sb.append(e.getKey()).append('=').append(e.getValue());
            }
            finishedWithCookie = true;
            handler.removeCallbacks(poll);
            MediaBridge.notifyLoginCookie(sb.toString());
            finish();
            return true;
        } catch (Throwable ignored) { return false; }
    }

    @Override
    protected void onDestroy() {
        handler.removeCallbacks(poll);
        if (!finishedWithCookie) MediaBridge.notifyLoginCancelled();
        try { if (web != null) { web.stopLoading(); web.destroy(); } } catch (Throwable ignored) {}
        super.onDestroy();
    }
}
