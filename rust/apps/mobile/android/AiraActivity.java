package com.nicoap.aira;

import android.app.Activity;
import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.view.KeyEvent;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;

/** NativeActivity with a small activity-result bridge for picking a wallpaper from the gallery. */
public class AiraActivity extends NativeActivity {
    private static final int REQ_WALLPAPER = 5001;
    public static void launchPicker(Activity activity) {
        if (!(activity instanceof AiraActivity)) return;
        try {
            Intent intent = new Intent(Intent.ACTION_GET_CONTENT);
            intent.addCategory(Intent.CATEGORY_OPENABLE);
            intent.setType("image/*");
            activity.startActivityForResult(intent, REQ_WALLPAPER);
        } catch (Throwable ignored) {}
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (event != null && event.getKeyCode() == KeyEvent.KEYCODE_BACK && event.getAction() == KeyEvent.ACTION_UP) {
            MediaBridge.notifyBackPressed();
            return true;
        }
        return super.dispatchKeyEvent(event);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQ_WALLPAPER || resultCode != RESULT_OK || data == null) return;
        final Uri uri = data.getData();
        if (uri == null) return;
        new Thread(new Runnable() {
            @Override public void run() {
                try {
                    String mime = getContentResolver().getType(uri);
                    String ext = "jpg";
                    if (mime != null && mime.contains("png")) ext = "png";
                    else if (mime != null && mime.contains("gif")) ext = "gif";
                    else if (mime != null && mime.contains("webp")) ext = "webp";
                    File dir = new File(getFilesDir(), "wallpapers");
                    if (!dir.exists()) dir.mkdirs();
                    File out = new File(dir, "wallpaper-" + System.currentTimeMillis() + "." + ext);
                    InputStream in = getContentResolver().openInputStream(uri);
                    if (in == null) return;
                    OutputStream os = new FileOutputStream(out);
                    byte[] buf = new byte[16384];
                    int n;
                    while ((n = in.read(buf)) > 0) os.write(buf, 0, n);
                    in.close(); os.close();
                    MediaBridge.notifyWallpaperPicked(out.getAbsolutePath());
                } catch (Throwable ignored) {}
            }
        }).start();
    }
}
