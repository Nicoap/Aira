# Aira mobile (Android preview)

The Android app shares the same Rust core and the same Slint design tokens/icons as the Windows build.
Edit shared behavior once and both apps get it:

| Layer | Location | Shared by |
| --- | --- | --- |
| Catalog, search, settings, library, theme derivation, streaming resolver | `rust/crates/core` | Windows + Android |
| Theme tokens | `rust/crates/ui/ui/shared/theme.slint` | Windows `app.slint` + Android `mobile.slint` |
| Vector icons | `rust/crates/ui/ui/shared/icons.slint` | Windows + Android |
| Fonts/assets | `rust/crates/ui/assets` | Windows + Android |
| Desktop-only host (mpv, tray, Dynamic Island, Win32) | `rust/apps/desktop` | Windows |
| Android host (Slint Android backend, system MediaPlayer via JNI) | `rust/apps/mobile` | Android |
| Mobile layout | `rust/apps/mobile/src/mobile.slint` | Android |

## What works in the preview

- Home shelves from YouTube Music with local personal rows (Jump back in, followed artists, saved albums)
- Search with recent-search history and clear action
- Library: liked tracks and recently played
- Album / playlist / artist detail pages
- Mobile Now Playing screen with queue, seek bar, shuffle/repeat, like, next/previous and loading spinner
- Audio playback through Android's built-in `MediaPlayer` using resolved YouTube audio streams

## Touch gestures

- Now Playing: swipe down to close; swipe left/right for next/previous track.
- Mini player: tap or swipe up to open Now Playing; swipe left/right for next/previous track.
- Queue sheet: swipe a row left to remove it (the currently playing row stays).
- Shelves scroll horizontally with touch drag; lists and pages use native touch scrolling.
- Bottom navigation and 44-48 dp controls keep clear of the system navigation bar via safe-area insets.

## Build

Requirements: Rust Android targets, Android SDK with platform 34 + platform 30, NDK 28, JDK 17 and `cargo-apk`.

```powershell
rustup target add aarch64-linux-android
cargo install cargo-apk --locked
powershell -ExecutionPolicy Bypass -File rust/scripts/build-android.ps1
```

The preview APK is written to `dist/Aira-Android-<version>-preview.apk`. It is signed with the local
Android debug keystore; configure a release keystore for store builds.

Run on a connected device with:

```powershell
adb install -r dist\Aira-Android-2.0.0-preview.apk
```

The app stores its SQLite database and settings in the app's internal files directory
(`music.db`), separate from the Windows installation. Optional non-Android preview data can be
redirected with `AIRA_MOBILE_DATA_DIR`.
