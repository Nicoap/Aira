#[cfg(target_os = "android")]
mod imp {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    use anyhow::{anyhow, Result};
    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::{jni_sig, jni_str, JavaVM, NativeMethod};

    use crate::platform;

    static VM: OnceLock<usize> = OnceLock::new();
    static CLASS: OnceLock<usize> = OnceLock::new();
    static MEDIA_CLASS: OnceLock<usize> = OnceLock::new();
    static ACTIVITY: OnceLock<usize> = OnceLock::new();
    static MEDIA_TX: OnceLock<Mutex<Option<Sender<String>>>> = OnceLock::new();
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    static PENDING: OnceLock<Mutex<HashMap<u64, Sender<Result<String>>>>> = OnceLock::new();
    static NEXT_AUDIO_ID: AtomicU64 = AtomicU64::new(1);
    static AUDIO_PENDING: OnceLock<Mutex<HashMap<u64, Sender<Result<()>>>>> = OnceLock::new();

    fn audio_pending() -> &'static Mutex<HashMap<u64, Sender<Result<()>>>> {
        AUDIO_PENDING.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn pending() -> &'static Mutex<HashMap<u64, Sender<Result<String>>>> {
        PENDING.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn set_media_handler(tx: Sender<String>) {
        *MEDIA_TX.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(tx);
    }

    fn send_media(cmd: String) {
        if let Some(Some(tx)) = MEDIA_TX.get().map(|m| m.lock().unwrap().clone()) {
            let _ = tx.send(cmd);
        }
    }

    pub fn init(vm_ptr: usize, activity_ptr: usize) {
        let _ = VM.set(vm_ptr);
        let _ = ACTIVITY.set(activity_ptr);
        if vm_ptr == 0 || activity_ptr == 0 {
            platform::log("ejs bridge: missing VM or activity");
            return;
        }
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let result = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let inner = (|| -> jni::errors::Result<()> {
                let activity = unsafe { JObject::from_raw(env, activity_ptr as jni::sys::jobject) };
                let loader = env
                    .call_method(&activity, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?
                    .l()?;
                platform::log("ejs init: app classloader ready");
                let name = env.new_string("com.nicoap.aira.EjsBridge")?;
                let class_obj = env
                    .call_method(&loader, jni_str!("loadClass"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"), &[JValue::Object(&name)])?
                    .l()?;
                platform::log("ejs init: class loaded");
                let class = unsafe { JClass::from_raw(env, class_obj.as_raw()) };
                unsafe {
                    let methods = [
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeOnResult"),
                            jni_str!("(JLjava/lang/String;)V"),
                            Java_com_nicoap_aira_EjsBridge_nativeOnResult as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeOnError"),
                            jni_str!("(JLjava/lang/String;)V"),
                            Java_com_nicoap_aira_EjsBridge_nativeOnError as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeAudioPrepared"),
                            jni_str!("(J)V"),
                            Java_com_nicoap_aira_EjsBridge_nativeAudioPrepared as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeAudioError"),
                            jni_str!("(JLjava/lang/String;)V"),
                            Java_com_nicoap_aira_EjsBridge_nativeAudioError as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeAudioCompleted"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_EjsBridge_nativeAudioCompleted as *const () as *mut std::ffi::c_void,
                        ),
                    ];
                    env.register_native_methods(&class, &methods)?;
                }
                platform::log("ejs init: natives registered");
                env.call_static_method(&class, jni_str!("init"), jni_sig!("(Landroid/app/Activity;)V"), &[JValue::Object(&activity)])?;
                platform::log("ejs init: Java init called");
                let global = env.new_global_ref(&class)?;
                let raw = global.into_raw() as usize;
                let _ = CLASS.set(raw);

                // Media session + themed notification bridge shares the same dex loader.
                let mname = env.new_string("com.nicoap.aira.MediaBridge")?;
                let mobj = env
                    .call_method(&loader, jni_str!("loadClass"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"), &[JValue::Object(&mname)])?
                    .l()?;
                let mclass = unsafe { JClass::from_raw(env, mobj.as_raw()) };
                unsafe {
                    let methods = [
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaToggle"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaToggle as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaNext"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaNext as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaPrev"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaPrev as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaSeek"),
                            jni_str!("(J)V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaSeek as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaShuffle"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaShuffle as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaRepeat"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaRepeat as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaLike"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaLike as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaDislike"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaDislike as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaState"),
                            jni_str!("(ZJ)V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaState as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeMediaPosition"),
                            jni_str!("(J)V"),
                            Java_com_nicoap_aira_MediaBridge_nativeMediaPosition as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeWallpaperPicked"),
                            jni_str!("(Ljava/lang/String;)V"),
                            Java_com_nicoap_aira_MediaBridge_nativeWallpaperPicked as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeLoginCookie"),
                            jni_str!("(Ljava/lang/String;)V"),
                            Java_com_nicoap_aira_MediaBridge_nativeLoginCookie as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeLoginCancelled"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeLoginCancelled as *const () as *mut std::ffi::c_void,
                        ),
                        NativeMethod::from_raw_parts(
                            jni_str!("nativeBackPressed"),
                            jni_str!("()V"),
                            Java_com_nicoap_aira_MediaBridge_nativeBackPressed as *const () as *mut std::ffi::c_void,
                        ),
                    ];
                    env.register_native_methods(&mclass, &methods)?;
                }
                env.call_static_method(&mclass, jni_str!("init"), jni_sig!("(Landroid/app/Activity;)V"), &[JValue::Object(&activity)])?;
                let mglobal = env.new_global_ref(&mclass)?;
                let _ = MEDIA_CLASS.set(mglobal.into_raw() as usize);
                platform::log("ejs init: MediaBridge ready");
                Ok(())
            })();
            if let Err(e) = &inner {
                platform::log(&format!("ejs init inner error: {e:?}"));
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            inner
        });
        match result {
            Ok(()) => platform::log("ejs WebView bridge initialized"),
            Err(e) => platform::log(&format!("ejs bridge init failed: {e:?}")),
        }
    }

    pub fn solve(html: &str) -> Result<String> {
        let vm_ptr = VM
            .get()
            .copied()
            .filter(|v| *v != 0)
            .ok_or_else(|| anyhow!("EJS bridge not initialized"))?;
        let class_ptr = CLASS
            .get()
            .copied()
            .ok_or_else(|| anyhow!("EJS bridge class unavailable"))?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = platform::data_dir().join("ejs");
        std::fs::create_dir_all(&dir).map_err(|e| anyhow!("create ejs dir: {e}"))?;
        let path = dir.join(format!("solve-{id}.html"));
        std::fs::write(&path, html).map_err(|e| anyhow!("write ejs html: {e}"))?;
        let (tx, rx) = mpsc::channel();
        pending().lock().unwrap().insert(id, tx);
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let call_result = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jpath = env.new_string(path.to_string_lossy())?;
            env.call_static_method(
                &class,
                jni_str!("solve"),
                jni_sig!("(JLjava/lang/String;)V"),
                &[JValue::Long(id as i64), JValue::Object(&jpath)],
            )?;
            Ok(())
        });
        if let Err(e) = call_result {
            pending().lock().unwrap().remove(&id);
            let _ = std::fs::remove_file(&path);
            return Err(anyhow!("EJS bridge call failed: {e}"));
        }
        let result = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow!("EJS WebView timed out"))?;
        pending().lock().unwrap().remove(&id);
        let _ = std::fs::remove_file(&path);
        result
    }

    fn deliver(id: u64, result: Result<String>) {
        let tx = pending().lock().unwrap().get(&id).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(result);
        }
    }

    pub fn audio_play(url: &str) -> Result<()> {
        let id = NEXT_AUDIO_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        audio_pending().lock().unwrap().insert(id, tx);
        let vm_ptr = VM.get().copied().filter(|v| *v != 0).ok_or_else(|| anyhow!("bridge not initialized"))?;
        let class_ptr = CLASS.get().copied().ok_or_else(|| anyhow!("bridge class unavailable"))?;
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let call = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jurl = env.new_string(url)?;
            env.call_static_method(&class, jni_str!("playAudio"), jni_sig!("(JLjava/lang/String;)V"), &[JValue::Long(id as i64), JValue::Object(&jurl)])?;
            Ok(())
        });
        if let Err(e) = call {
            audio_pending().lock().unwrap().remove(&id);
            return Err(anyhow!("audio bridge call failed: {e:?}"));
        }
        let res = rx.recv_timeout(Duration::from_secs(25)).map_err(|_| anyhow!("audio prepare timed out"))?;
        audio_pending().lock().unwrap().remove(&id);
        res
    }
    pub fn audio_pause() {
        if let (Some(vm_ptr), Some(class_ptr)) = (VM.get().copied(), CLASS.get().copied()) {
            if vm_ptr != 0 {
                let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
                let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                    let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
                    env.call_static_method(&class, jni_str!("pauseAudio"), jni_sig!("()V"), &[])?;
                    Ok(())
                });
            }
        }
    }
    pub fn audio_resume() {
        if let (Some(vm_ptr), Some(class_ptr)) = (VM.get().copied(), CLASS.get().copied()) {
            if vm_ptr != 0 {
                let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
                let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                    let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
                    env.call_static_method(&class, jni_str!("resumeAudio"), jni_sig!("()V"), &[])?;
                    Ok(())
                });
            }
        }
    }
    pub fn audio_seek(secs: f64) {
        if let (Some(vm_ptr), Some(class_ptr)) = (VM.get().copied(), CLASS.get().copied()) {
            if vm_ptr != 0 {
                let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
                let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                    let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
                    env.call_static_method(&class, jni_str!("seekAudio"), jni_sig!("(J)V"), &[JValue::Long((secs.max(0.0) * 1000.0) as i64)])?;
                    Ok(())
                });
            }
        }
    }
    pub fn audio_release() {
        if let (Some(vm_ptr), Some(class_ptr)) = (VM.get().copied(), CLASS.get().copied()) {
            if vm_ptr != 0 {
                let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
                let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                    let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
                    env.call_static_method(&class, jni_str!("releaseAudio"), jni_sig!("()V"), &[])?;
                    Ok(())
                });
            }
        }
    }
    pub fn audio_position() -> f64 {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return 0.0; };
        let Some(class_ptr) = CLASS.get().copied() else { return 0.0; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let ms = vm.attach_current_thread(|env| -> jni::errors::Result<i32> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let v = env.call_static_method(&class, jni_str!("audioPosition"), jni_sig!("()I"), &[])?;
            v.i()
        }).unwrap_or(0);
        (ms.max(0) as f64) / 1000.0
    }
    pub fn audio_duration() -> Option<f64> {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return None; };
        let Some(class_ptr) = CLASS.get().copied() else { return None; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let ms = vm.attach_current_thread(|env| -> jni::errors::Result<i32> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let v = env.call_static_method(&class, jni_str!("audioDuration"), jni_sig!("()I"), &[])?;
            v.i()
        }).unwrap_or(0);
        if ms > 0 { Some(ms as f64 / 1000.0) } else { None }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_EjsBridge_nativeOnResult<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        id: jni::sys::jlong,
        result: JString<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let text: String = result.to_string();
            deliver(id as u64, Ok(text));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_EjsBridge_nativeOnError<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        id: jni::sys::jlong,
        message: JString<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let text: String = message.to_string();
            deliver(id as u64, Err(anyhow!(text)));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    pub fn launcher_theme(preset: &str) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jp = env.new_string(preset)?;
            env.call_static_method(&class, jni_str!("setLauncherTheme"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&jp)])?;
            Ok(())
        });
    }

    pub fn share_text(text: &str, title: &str) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jtext = env.new_string(text)?;
            let jtitle = env.new_string(title)?;
            env.call_static_method(&class, jni_str!("shareText"), jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"), &[JValue::Object(&jtext), JValue::Object(&jtitle)])?;
            Ok(())
        });
    }

    pub fn open_url(url: &str) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jp = env.new_string(url)?;
            env.call_static_method(&class, jni_str!("openUrl"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&jp)])?;
            Ok(())
        });
    }
    pub fn finish_activity() {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("finishActivity"), jni_sig!("()V"), &[])?;
            Ok(())
        });
    }
    pub fn start_browser_login() {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("startBrowserLogin"), jni_sig!("()V"), &[])?;
            Ok(())
        });
    }
    pub fn pick_wallpaper() {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("pickWallpaper"), jni_sig!("()V"), &[])?;
            Ok(())
        });
    }
    pub fn audio_speed(speed: f32) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setSpeed"), jni_sig!("(F)V"), &[JValue::Float(speed)])?;
            Ok(())
        });
    }
    pub fn audio_normalize(enabled: bool) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setNormalize"), jni_sig!("(Z)V"), &[JValue::Bool(enabled)])?;
            Ok(())
        });
    }
    pub fn audio_pitch(semitones: f32) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setPitch"), jni_sig!("(F)V"), &[JValue::Float(semitones)])?;
            Ok(())
        });
    }

    pub fn audio_volume(volume: f32) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setPlayerVolume"), jni_sig!("(F)V"), &[JValue::Float(volume)])?;
            Ok(())
        });
    }

    pub fn audio_preamp(db: f32) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setPreamp"), jni_sig!("(F)V"), &[JValue::Float(db)])?;
            Ok(())
        });
    }

    pub fn audio_equalizer(enabled: bool, bands: &[f32]) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let csv = bands.iter().map(|b| format!("{b}")).collect::<Vec<_>>().join(",");
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jcsv = env.new_string(csv)?;
            env.call_static_method(&class, jni_str!("setEqualizer"), jni_sig!("(ZLjava/lang/String;)V"), &[JValue::Bool(enabled), JValue::Object(&jcsv)])?;
            Ok(())
        });
    }

    pub fn media_theme(accent: i32, background: i32, text: i32, surface: i32) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            env.call_static_method(&class, jni_str!("setTheme"), jni_sig!("(IIII)V"), &[JValue::Int(accent), JValue::Int(background), JValue::Int(text), JValue::Int(surface)])?;
            Ok(())
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn media_update(has_track: bool, title: &str, artist: &str, cover_url: &str, playing: bool,
                        liked: bool, disliked: bool, shuffle: bool, repeat: &str, wallpaper_path: &str,
                        position_ms: i64, duration_ms: i64) {
        let Some(vm_ptr) = VM.get().copied().filter(|v| *v != 0) else { return; };
        let Some(class_ptr) = MEDIA_CLASS.get().copied() else { return; };
        let vm = unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
        let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let class = unsafe { JClass::from_raw(env, class_ptr as jni::sys::jclass) };
            let jtitle = env.new_string(title)?;
            let jartist = env.new_string(artist)?;
            let jcover = env.new_string(cover_url)?;
            let jrepeat = env.new_string(repeat)?;
            let jwall = env.new_string(wallpaper_path)?;
            env.call_static_method(
                &class,
                jni_str!("update"),
                jni_sig!("(ZLjava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZZZLjava/lang/String;Ljava/lang/String;JJ)V"),
                &[
                    JValue::Bool(has_track),
                    JValue::Object(&jtitle),
                    JValue::Object(&jartist),
                    JValue::Object(&jcover),
                    JValue::Bool(playing),
                    JValue::Bool(liked),
                    JValue::Bool(disliked),
                    JValue::Bool(shuffle),
                    JValue::Object(&jrepeat),
                    JValue::Object(&jwall),
                    JValue::Long(position_ms),
                    JValue::Long(duration_ms),
                ],
            )?;
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaShuffle<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("shuffle".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaRepeat<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("repeat".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaLike<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("like".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaDislike<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("dislike".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaToggle<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("toggle".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaNext<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("next".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaPrev<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("prev".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaSeek<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        pos: jni::sys::jlong,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media(format!("seek:{pos}"));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeLoginCookie<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        cookie: JString<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let text: String = cookie.to_string();
            send_media(format!("cookie:{}", text));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeBackPressed<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("back".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeLoginCancelled<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("login_cancel".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeWallpaperPicked<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        path: JString<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let text: String = path.to_string();
            send_media(format!("wallpaper:{}", text));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_EjsBridge_nativeAudioCompleted<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media("completed".to_string());
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaState<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        playing: bool,
        pos: jni::sys::jlong,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media(format!("state:{}:{}", if playing { "playing" } else { "paused" }, pos));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_MediaBridge_nativeMediaPosition<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        pos: jni::sys::jlong,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            send_media(format!("seeked:{pos}"));
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_EjsBridge_nativeAudioPrepared<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        id: jni::sys::jlong,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let tx = audio_pending().lock().unwrap().get(&(id as u64)).cloned();
            if let Some(tx) = tx { let _ = tx.send(Ok(())); }
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_nicoap_aira_EjsBridge_nativeAudioError<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        _class: JClass<'local>,
        id: jni::sys::jlong,
        message: JString<'local>,
    ) {
        let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
            let text: String = message.to_string();
            let tx = audio_pending().lock().unwrap().get(&(id as u64)).cloned();
            if let Some(tx) = tx { let _ = tx.send(Err(anyhow!(text))); }
            Ok(())
        });
        outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }
}

#[cfg(target_os = "android")]
pub use imp::{audio_duration, audio_equalizer, audio_normalize, audio_pause, audio_pitch, audio_play, audio_position, audio_preamp, audio_release, audio_resume, audio_seek, audio_speed, audio_volume, finish_activity, init, launcher_theme, media_theme, media_update, open_url, pick_wallpaper, set_media_handler, share_text, solve, start_browser_login};

#[cfg(not(target_os = "android"))]
pub fn init(_vm: usize, _activity: usize) {}
#[cfg(not(target_os = "android"))]
pub fn solve(_html: &str) -> anyhow::Result<String> {
    anyhow::bail!("EJS WebView bridge is only available on Android")
}
#[cfg(not(target_os = "android"))]
pub fn set_media_handler(_tx: std::sync::mpsc::Sender<String>) {}
#[cfg(not(target_os = "android"))]
pub fn media_theme(_accent: i32, _background: i32, _text: i32, _surface: i32) {}
#[cfg(not(target_os = "android"))]
pub fn launcher_theme(_preset: &str) {}
#[cfg(not(target_os = "android"))]
#[allow(clippy::too_many_arguments)]
pub fn media_update(_has_track: bool, _title: &str, _artist: &str, _cover_url: &str, _playing: bool, _liked: bool, _disliked: bool, _shuffle: bool, _repeat: &str, _wallpaper_path: &str, _position_ms: i64, _duration_ms: i64) {}

#[cfg(not(target_os = "android"))]
pub fn open_url(_url: &str) {}
#[cfg(not(target_os = "android"))]
pub fn share_text(_text: &str, _title: &str) {}
#[cfg(not(target_os = "android"))]
pub fn pick_wallpaper() {}
#[cfg(not(target_os = "android"))]
pub fn audio_speed(_speed: f32) {}
#[cfg(not(target_os = "android"))]
pub fn audio_normalize(_enabled: bool) {}
#[cfg(not(target_os = "android"))]
pub fn audio_equalizer(_enabled: bool, _bands: &[f32]) {}
#[cfg(not(target_os = "android"))]
pub fn audio_preamp(_db: f32) {}
#[cfg(not(target_os = "android"))]
pub fn audio_pitch(_semitones: f32) {}
#[cfg(not(target_os = "android"))]
pub fn audio_volume(_volume: f32) {}
#[cfg(not(target_os = "android"))]
pub fn start_browser_login() {}
#[cfg(not(target_os = "android"))]
pub fn finish_activity() {}
