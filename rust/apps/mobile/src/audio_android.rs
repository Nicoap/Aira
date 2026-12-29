use anyhow::Result;

#[derive(Clone)]
pub struct Audio;
impl Audio {
    pub fn new(_vm: usize) -> Self { Self }
    pub fn play(&self, url: &str) -> Result<()> { crate::ejs_bridge::audio_play(url) }
    pub fn pause(&self) { crate::ejs_bridge::audio_pause(); }
    pub fn resume(&self) { crate::ejs_bridge::audio_resume(); }
    pub fn seek(&self, secs: f64) { crate::ejs_bridge::audio_seek(secs); }
    pub fn stop(&self) { crate::ejs_bridge::audio_release(); }
    pub fn position(&self) -> f64 { crate::ejs_bridge::audio_position() }
    pub fn duration(&self) -> Option<f64> { crate::ejs_bridge::audio_duration() }
    pub fn set_speed(&self, speed: f32) { crate::ejs_bridge::audio_speed(speed); }
    pub fn set_normalize(&self, enabled: bool) { crate::ejs_bridge::audio_normalize(enabled); }
    pub fn set_equalizer(&self, enabled: bool, bands: &[f32]) { crate::ejs_bridge::audio_equalizer(enabled, bands); }
    pub fn is_playing(&self) -> bool { self.position() >= 0.0 }
}
