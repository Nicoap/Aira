use std::sync::{Arc, Mutex};
use anyhow::{anyhow, Result};
use jni::objects::{Global, JObject, JValue};
use jni::{jni_sig, jni_str, JavaVM};

#[derive(Clone)]
pub struct Audio { vm: usize, player: Arc<Mutex<Option<Global<JObject<'static>>>>> }
impl Audio {
    pub fn new(vm: usize) -> Self { Self { vm, player: Arc::new(Mutex::new(None)) } }
    fn vm(&self) -> Result<JavaVM> {
        if self.vm == 0 { return Err(anyhow!("Android VM is not initialized")); }
        Ok(unsafe { JavaVM::from_raw(self.vm as *mut jni::sys::JavaVM) })
    }
    fn with_player<T>(&self, f: impl FnOnce(&mut jni::Env, &JObject) -> jni::errors::Result<T>) -> Result<T> {
        let vm = self.vm()?;
        let guard = self.player.lock().unwrap();
        let Some(player) = guard.as_ref() else { return Err(anyhow!("No active player")); };
        let raw = player.as_raw();
        vm.attach_current_thread(|env| -> jni::errors::Result<T> {
            let obj = unsafe { JObject::from_raw(env, raw) };
            f(env, &obj)
        }).map_err(|e| anyhow!("JNI: {e}"))
    }
    pub fn play(&self, url: &str) -> Result<()> {
        let vm = self.vm()?;
        let new_player = vm.attach_current_thread(|env| -> jni::errors::Result<Global<JObject<'static>>> {
            let cls = env.find_class(jni_str!("android/media/MediaPlayer"))?;
            let mp = env.new_object(&cls, jni_sig!("()V"), &[])?;
            let jurl = env.new_string(url)?;
            env.call_method(&mp, jni_str!("setAudioStreamType"), jni_sig!("(I)V"), &[JValue::Int(3)])?;
            env.call_method(&mp, jni_str!("setDataSource"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&jurl)])?;
            env.call_method(&mp, jni_str!("setLooping"), jni_sig!("(Z)V"), &[JValue::Bool(false)])?;
            env.call_method(&mp, jni_str!("prepare"), jni_sig!("()V"), &[])?;
            env.call_method(&mp, jni_str!("start"), jni_sig!("()V"), &[])?;
            env.new_global_ref(&mp)
        }).map_err(|e| anyhow!("JNI play: {e}"))?;
        *self.player.lock().unwrap() = Some(new_player);
        Ok(())
    }
    pub fn pause(&self) { let _ = self.with_player(|env, obj| { env.call_method(obj, jni_str!("pause"), jni_sig!("()V"), &[])?; Ok(()) }); }
    pub fn resume(&self) { let _ = self.with_player(|env, obj| { env.call_method(obj, jni_str!("start"), jni_sig!("()V"), &[])?; Ok(()) }); }
    pub fn seek(&self, secs: f64) { let _ = self.with_player(|env, obj| { env.call_method(obj, jni_str!("seekTo"), jni_sig!("(I)V"), &[JValue::Int((secs.max(0.0) * 1000.0) as i32)])?; Ok(()) }); }
    pub fn stop(&self) {
        let _ = self.with_player(|env, obj| { env.call_method(obj, jni_str!("stop"), jni_sig!("()V"), &[])?; env.call_method(obj, jni_str!("release"), jni_sig!("()V"), &[])?; Ok(()) });
        *self.player.lock().unwrap() = None;
    }
    pub fn position(&self) -> f64 {
        self.with_player(|env, obj| { let v = env.call_method(obj, jni_str!("getCurrentPosition"), jni_sig!("()I"), &[])?; Ok((v.i()?.max(0) as f64) / 1000.0) }).unwrap_or(0.0)
    }
    pub fn duration(&self) -> Option<f64> {
        self.with_player(|env, obj| { let v = env.call_method(obj, jni_str!("getDuration"), jni_sig!("()I"), &[])?; let ms = v.i()?; Ok(if ms > 0 { Some(ms as f64 / 1000.0) } else { None }) }).ok().flatten()
    }
    pub fn is_playing(&self) -> bool {
        self.with_player(|env, obj| { let v = env.call_method(obj, jni_str!("isPlaying"), jni_sig!("()Z"), &[])?; v.z() }).unwrap_or(false)
    }
}
