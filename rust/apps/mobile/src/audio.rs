#[cfg(target_os = "android")]
#[path = "audio_android.rs"]
mod imp;
#[cfg(target_os = "android")]
pub use imp::Audio;

#[cfg(not(target_os = "android"))]
#[derive(Clone)]
pub struct Audio { _vm: usize }
#[cfg(not(target_os = "android"))]
impl Audio {
    pub fn new(vm: usize) -> Self { Self { _vm: vm } }
    pub fn play(&self, _url: &str) -> anyhow::Result<()> { anyhow::bail!("Android audio engine is only available in the Android build") }
    pub fn pause(&self) {}
    pub fn resume(&self) {}
    pub fn seek(&self, _secs: f64) {}
    pub fn stop(&self) {}
    pub fn position(&self) -> f64 { 0.0 }
    pub fn duration(&self) -> Option<f64> { None }
    pub fn is_playing(&self) -> bool { false }
}
