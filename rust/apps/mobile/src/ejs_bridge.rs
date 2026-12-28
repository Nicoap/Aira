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
    static ACTIVITY: OnceLock<usize> = OnceLock::new();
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
                let dex: &'static [u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ejs.dex"));
                let buffer = unsafe {
                    env.new_direct_byte_buffer(dex.as_ptr() as *mut u8, dex.len())?
                };
                platform::log("ejs init: dex buffer ready");
                let activity = unsafe { JObject::from_raw(env, activity_ptr as jni::sys::jobject) };
                let parent = env
                    .call_method(&activity, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?
                    .l()?;
                let loader = env.new_object(
                    jni_str!("dalvik/system/InMemoryDexClassLoader"),
                    jni_sig!("(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V"),
                    &[JValue::Object(&buffer), JValue::Object(&parent)],
                )?;
                platform::log("ejs init: dex loader created");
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
                    ];
                    env.register_native_methods(&class, &methods)?;
                }
                platform::log("ejs init: natives registered");
                env.call_static_method(&class, jni_str!("init"), jni_sig!("(Landroid/app/Activity;)V"), &[JValue::Object(&activity)])?;
                platform::log("ejs init: Java init called");
                let global = env.new_global_ref(&class)?;
                let raw = global.into_raw() as usize;
                let _ = CLASS.set(raw);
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
pub use imp::{audio_duration, audio_pause, audio_play, audio_position, audio_release, audio_resume, audio_seek, init, solve};

#[cfg(not(target_os = "android"))]
pub fn init(_vm: usize, _activity: usize) {}
#[cfg(not(target_os = "android"))]
pub fn solve(_html: &str) -> anyhow::Result<String> {
    anyhow::bail!("EJS WebView bridge is only available on Android")
}

