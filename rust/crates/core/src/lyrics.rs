use std::time::Duration;

use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::models::Track;
use crate::store::Store;

const PROVIDER_LRCLIB: &str = "lrclib";
const PROVIDER_BETTER_LYRICS: &str = "better_lyrics";
pub const PROVIDER_YOUTUBE: &str = "youtube";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsProviderId {
    Lrclib,
    BetterLyrics,
    Youtube,
}

impl LyricsProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            LyricsProviderId::Lrclib => PROVIDER_LRCLIB,
            LyricsProviderId::BetterLyrics => PROVIDER_BETTER_LYRICS,
            LyricsProviderId::Youtube => PROVIDER_YOUTUBE,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LyricLine {
    pub start_ms: u64,
    pub end_ms: u64,
    pub words: String,
    #[serde(default)]
    pub syllables: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LyricsDocument {
    pub lines: Vec<LyricLine>,
    /// LINE_SYNCED, RICH_SYNCED, UNSYNCED or TTML
    pub sync_type: String,
}

impl LyricsDocument {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

pub struct LyricsService {
    client: reqwest::Client,
}

impl LyricsService {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("Aira/1.0")
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(12))
            .build()?;
        Ok(Self { client })
    }

    /// Fetch raw markup from the selected provider (LRC/plain text for LRCLIB, TTML for BetterLyrics).
    pub async fn fetch_youtube_captions_from_url(&self, url: &str) -> Result<LyricsDocument> {
        let parsed = reqwest::Url::parse(url).map_err(|e| anyhow!("Некорректный URL субтитров: {e}"))?;
        let mut json3 = parsed.clone();
        {
            let pairs: Vec<(String, String)> = json3
                .query_pairs()
                .filter(|(k, _)| k != "fmt")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            json3.query_pairs_mut().clear().extend_pairs(pairs).append_pair("fmt", "json3");
        }

        let mut last_err: Option<anyhow::Error> = None;
        for (idx, target) in [json3, parsed].into_iter().enumerate() {
            for attempt in 0..2 {
                let response = self
                    .client
                    .get(target.clone())
                    .header(reqwest::header::ACCEPT, "application/json, text/xml;q=0.9, */*;q=0.8")
                    .send()
                    .await;
                match response {
                    Ok(resp) if resp.status().is_success() => {
                        let text = resp.text().await.map_err(|e| anyhow!("Ошибка чтения субтитров: {e}"))?;
                        if text.trim().is_empty() {
                            return Err(anyhow!("Текст песни не найден"));
                        }
                        let doc = parse_youtube_captions(&text)?;
                        if doc.is_empty() {
                            return Err(anyhow!("Текст песни не найден"));
                        }
                        return Ok(doc);
                    }
                    Ok(resp) => {
                        last_err = Some(anyhow!("HTTP {}", resp.status()));
                        if resp.status().is_client_error() {
                            break;
                        }
                    }
                    Err(e) => last_err = Some(anyhow!("{e}")),
                }
                if idx == 0 && attempt == 0 {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(250 * (attempt + 1) as u64)).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Не удалось загрузить субтитры")))
    }

    pub async fn fetch_youtube_captions(&self, track: &Track, subtitle_url: &str) -> Result<LyricsDocument> {
        let _ = track;
        self.fetch_youtube_captions_from_url(subtitle_url).await
    }

    pub async fn fetch_raw(&self, track: &Track, provider: LyricsProviderId) -> Result<Option<String>> {
        match provider {
            LyricsProviderId::Lrclib => self.fetch_lrclib_raw(track).await,
            LyricsProviderId::BetterLyrics => self.fetch_better_lyrics_raw(track).await,
            LyricsProviderId::Youtube => Err(anyhow!("YouTube captions require a subtitle URL")),
        }
    }

    pub async fn fetch_document(&self, track: &Track, provider: LyricsProviderId) -> Result<LyricsDocument> {
        let raw = self
            .fetch_raw(track, provider)
            .await?
            .ok_or_else(|| anyhow!("Текст песни не найден"))?;
        let doc = parse_for_provider(&raw, provider);
        if doc.is_empty() {
            return Err(anyhow!("Текст песни не найден"));
        }
        Ok(doc)
    }

    pub async fn fetch_best(&self, track: &Track) -> Result<LyricsDocument> {
        let mut last_error: Option<anyhow::Error> = None;
        for provider in [LyricsProviderId::Lrclib, LyricsProviderId::BetterLyrics] {
            match self.fetch_document(track, provider).await {
                Ok(doc) if !doc.is_empty() => return Ok(doc),
                Ok(_) => {}
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("Текст песни не найден")))
    }

    async fn fetch_lrclib_raw(&self, track: &Track) -> Result<Option<String>> {
        let query = format!("{} {}", track.artists, track.title);
        let url = "https://lrclib.net/api/search";
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..5u64 {
            let result = async {
                let response = self
                    .client
                    .get(url)
                    .header("Accept", "application/json")
                    .query(&[("q", query.as_str())])
                    .send()
                    .await?
                    .error_for_status()?;
                let items: Vec<LrclibObject> = response.json().await?;
                Ok::<_, anyhow::Error>(items)
            }
            .await;
            match result {
                Ok(items) => {
                    if items.is_empty() {
                        return Ok(None);
                    }
                    let selected = if let Some(duration) = track.duration_secs {
                        items
                            .iter()
                            .find(|item| {
                                item.duration
                                    .map(|d| (d - duration as f32).abs() <= 10.0)
                                    .unwrap_or(false)
                            })
                            .or_else(|| items.first())
                    } else {
                        items.first()
                    };
                    let Some(item) = selected else {
                        return Ok(None);
                    };
                    let synced = item.synced_lyrics.as_deref().filter(|s| !s.trim().is_empty());
                    let plain = item.plain_lyrics.as_deref().filter(|s| !s.trim().is_empty());
                    return Ok(synced.or(plain).map(|s| s.to_string()));
                }
                Err(err) => {
                    last_error = Some(err);
                    if attempt < 4 {
                        tokio::time::sleep(Duration::from_millis(250 * (attempt + 1))).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("LRCLIB request failed")))
    }

    async fn fetch_better_lyrics_raw(&self, track: &Track) -> Result<Option<String>> {
        let url = "https://lyrics-api.boidu.dev/getLyrics";
        let mut params: Vec<(&str, String)> = vec![
            ("s", track.title.clone()),
            ("a", track.artists.clone()),
        ];
        if let Some(duration) = track.duration_secs {
            params.push(("d", duration.to_string()));
        }
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..3u64 {
            let result = async {
                let response = self
                    .client
                    .get(url)
                    .header("Accept", "application/json")
                    .query(&params)
                    .send()
                    .await?
                    .error_for_status()?;
                let body: BetterLyricsResponse = response.json().await?;
                Ok::<_, anyhow::Error>(body.ttml)
            }
            .await;
            match result {
                Ok(ttml) => {
                    if ttml.trim().is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(ttml));
                }
                Err(err) => {
                    last_error = Some(err);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(250 * (attempt + 1))).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("BetterLyrics request failed")))
    }
}

#[derive(Deserialize)]
struct LrclibObject {
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    name: Option<String>,
    #[serde(rename = "trackName", default)]
    #[allow(dead_code)]
    track_name: Option<String>,
    #[serde(rename = "artistName", default)]
    #[allow(dead_code)]
    artist_name: Option<String>,
    #[serde(rename = "albumName", default)]
    #[allow(dead_code)]
    album_name: Option<String>,
    #[serde(default)]
    duration: Option<f32>,
    #[serde(default)]
    #[allow(dead_code)]
    instrumental: bool,
    #[serde(rename = "plainLyrics", default)]
    plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics", default)]
    synced_lyrics: Option<String>,
}

#[derive(Deserialize)]
struct BetterLyricsResponse {
    #[serde(default)]
    ttml: String,
}

/// Append/replace YouTube timedtext `tlang` query parameter so the caption endpoint returns
/// machine-translated captions in `target_lang`. Empty target leaves the URL unchanged.
pub fn translated_caption_url(url: &str, target_lang: &str) -> String {
    let lang = target_lang.trim();
    if lang.is_empty() {
        return url.to_string();
    }
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| k != "tlang")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            parsed.query_pairs_mut().clear().extend_pairs(pairs);
            parsed.query_pairs_mut().append_pair("tlang", lang);
            parsed.to_string()
        }
        Err(_) => {
            if url.contains("tlang=") {
                url.to_string()
            } else if url.contains('?') {
                format!("{url}&tlang={lang}")
            } else {
                format!("{url}?tlang={lang}")
            }
        }
    }
}

/// Parse a raw response according to the provider that produced it.
pub fn parse_for_provider(raw: &str, provider: LyricsProviderId) -> LyricsDocument {
    match provider {
        LyricsProviderId::Lrclib => {
            let synced = parse_synced_lyrics(raw);
            if !synced.is_empty() {
                synced
            } else {
                parse_unsynced_lyrics(raw)
            }
        }
        LyricsProviderId::BetterLyrics => parse_ttml_lyrics(raw),
        LyricsProviderId::Youtube => parse_youtube_captions(raw).unwrap_or_default(),
    }
}

pub fn parse_lyrics_auto(raw: &str) -> LyricsDocument {
    let trimmed = raw.trim();
    if trimmed.contains("<p") && trimmed.contains("begin=") {
        return parse_ttml_lyrics(trimmed);
    }
    let synced = parse_synced_lyrics(raw);
    if !synced.is_empty() {
        synced
    } else {
        parse_unsynced_lyrics(raw)
    }
}

pub fn parse_synced_lyrics(data: &str) -> LyricsDocument {
    let Ok(re) = Regex::new(r"\[(\d{1,3}):(\d{2})\.(\d{2,3})\](.+)") else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let mut lines = Vec::new();
    for raw_line in data.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("[offset:") {
            continue;
        }
        let Some(caps) = re.captures(line) else { continue };
        let minutes: u64 = caps[1].parse().unwrap_or(0);
        let seconds: u64 = caps[2].parse().unwrap_or(0);
        let millis = parse_fraction_ms(&caps[3]);
        let start_ms = minutes * 60_000 + seconds * 1_000 + millis;
        let mut words = caps[4].to_string();
        if words.starts_with(' ') {
            words.remove(0);
        }
        let words = decode_html_entities(words.trim_end());
        if words.is_empty() {
            continue;
        }
        lines.push(LyricLine { start_ms, end_ms: 0, words, syllables: Vec::new() });
    }
    LyricsDocument { lines, sync_type: "LINE_SYNCED".into() }
}

pub fn parse_rich_sync_lyrics(data: &str) -> LyricsDocument {
    let Ok(re) = Regex::new(r"\[(\d{1,3}):(\d{2})\.(\d{2,3})\](.+)") else {
        return LyricsDocument { lines: Vec::new(), sync_type: "RICH_SYNCED".into() };
    };
    let mut lines = Vec::new();
    for raw_line in data.lines() {
        let line = raw_line.trim().trim_matches('"');
        if line.is_empty() || line.starts_with("[offset:") {
            continue;
        }
        let Some(caps) = re.captures(line) else { continue };
        let minutes: u64 = caps[1].parse().unwrap_or(0);
        let seconds: u64 = caps[2].parse().unwrap_or(0);
        let millis = parse_fraction_ms(&caps[3]);
        let start_ms = minutes * 60_000 + seconds * 1_000 + millis;
        let words = caps[4].replace("\\n", "\n").replace("\\r", "\r").replace("\\t", "\t").replace("\\\"", "\"");
        let words = words.trim().to_string();
        if words.is_empty() {
            continue;
        }
        lines.push(LyricLine { start_ms, end_ms: 0, words, syllables: Vec::new() });
    }
    LyricsDocument { lines, sync_type: "RICH_SYNCED".into() }
}

pub fn parse_ttml_lyrics(data: &str) -> LyricsDocument {
    let Ok(p_re) = Regex::new(r#"<p\s[^>]*begin="([^"]+)"[^>]*end="([^"]+)"[^>]*>([\s\S]*?)</p>"#) else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let Ok(span_re) = Regex::new(r#"<span\s[^>]*begin="([^"]+)"[^>]*end="([^"]+)"[^>]*>(.*?)</span>"#) else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let Ok(tag_re) = Regex::new(r"<[^>]+>") else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let mut lines = Vec::new();
    let mut has_word_timing = false;
    for cap in p_re.captures_iter(data) {
        let begin = parse_ttml_time(&cap[1]);
        let end = parse_ttml_time(&cap[2]);
        let inner = &cap[3];
        let mut spans = Vec::new();
        for span in span_re.captures_iter(inner) {
            let start = parse_ttml_time(&span[1]);
            let word = tag_re.replace_all(&span[3], "").trim().to_string();
            if !word.is_empty() {
                spans.push((start, word));
            }
        }
        let words = if spans.is_empty() {
            let stripped = tag_re.replace_all(inner, " ").to_string();
            let decoded = decode_html_entities(stripped.trim());
            decoded.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            has_word_timing = true;
            let mut joined = String::new();
            for (start, word) in spans {
                joined.push('<');
                joined.push_str(&format_ms_lrc(start));
                joined.push('>');
                joined.push_str(&word);
                joined.push(' ');
            }
            decode_html_entities(joined.trim())
        };
        if words.is_empty() {
            continue;
        }
        lines.push(LyricLine { start_ms: begin, end_ms: end, words, syllables: Vec::new() });
    }
    LyricsDocument {
        lines,
        sync_type: if has_word_timing { "RICH_SYNCED".into() } else { "LINE_SYNCED".into() },
    }
}

pub fn parse_unsynced_lyrics(data: &str) -> LyricsDocument {
    let lines = data
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| LyricLine { start_ms: 0, end_ms: 0, words: decode_html_entities(l), syllables: Vec::new() })
        .collect::<Vec<_>>();
    LyricsDocument { lines, sync_type: "UNSYNCED".into() }
}

fn parse_fraction_ms(fraction: &str) -> u64 {
    match fraction.len() {
        1 => fraction.parse::<u64>().unwrap_or(0) * 100,
        2 => fraction.parse::<u64>().unwrap_or(0) * 10,
        3 => fraction.parse::<u64>().unwrap_or(0),
        _ => fraction.chars().take(3).collect::<String>().parse::<u64>().unwrap_or(0),
    }
}

fn parse_ttml_time(value: &str) -> u64 {
    let value = value.trim();
    let parts: Vec<&str> = value.split(':').collect();
    match parts.as_slice() {
        [h, m, s] => {
            let hours: u64 = h.parse().unwrap_or(0);
            let minutes: u64 = m.parse().unwrap_or(0);
            (hours * 3600 + minutes * 60) * 1000 + parse_seconds_ms(s)
        }
        [m, s] => {
            let minutes: u64 = m.parse().unwrap_or(0);
            minutes * 60_000 + parse_seconds_ms(s)
        }
        [s] => parse_seconds_ms(s),
        _ => 0,
    }
}

fn parse_seconds_ms(seconds: &str) -> u64 {
    if let Some((sec, frac)) = seconds.split_once('.') {
        let secs: u64 = sec.parse().unwrap_or(0);
        secs * 1000 + parse_fraction_ms(frac)
    } else {
        seconds.parse::<u64>().unwrap_or(0) * 1000
    }
}

pub fn format_ms_lrc(ms: u64) -> String {
    let total_secs = ms / 1000;
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    let centis = (ms % 1000) / 10;
    format!("{minutes:02}:{seconds:02}.{centis:02}")
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

/// Cache format markers stored in `lyrics_cache.synced`.
///
/// The marker describes how `lyrics_cache.body` is encoded, not only the parsed
/// [`LyricsDocument::sync_type`]. Older rows used `LINE_SYNCED`/`RICH_SYNCED`
/// together with the raw payload too, so loading keeps accepting those markers.
const CACHE_FORMAT_LRC: &str = "LRC";
const CACHE_FORMAT_TTML: &str = "TTML";
const CACHE_FORMAT_YOUTUBE: &str = "YOUTUBE";
const CACHE_FORMAT_DOCUMENT_JSON: &str = "DOCUMENT_JSON";

fn looks_like_ttml(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    trimmed.starts_with("<tt") || (trimmed.contains("<p") && trimmed.contains("begin="))
}

fn looks_like_youtube_captions(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    trimmed.starts_with('{')
        || trimmed.starts_with("WEBVTT")
        || trimmed.starts_with("<transcript")
        || trimmed.contains("<text")
        || trimmed.contains("<?xml")
}

fn parse_cached_body(body: &str, sync_type: Option<&str>, provider: LyricsProviderId) -> LyricsDocument {
    match sync_type {
        Some(CACHE_FORMAT_DOCUMENT_JSON) => serde_json::from_str::<LyricsDocument>(body).unwrap_or_default(),
        Some(CACHE_FORMAT_LRC) => parse_for_provider(body, LyricsProviderId::Lrclib),
        Some(CACHE_FORMAT_TTML) => parse_ttml_lyrics(body),
        Some(CACHE_FORMAT_YOUTUBE) => parse_for_provider(body, LyricsProviderId::Youtube),
        Some("LINE_SYNCED") => {
            // Legacy rows stored raw markup with the parsed sync type. Repair
            // BetterLyrics TTML / YouTube caption rows that older builds cached.
            if provider == LyricsProviderId::BetterLyrics && looks_like_ttml(body) {
                parse_ttml_lyrics(body)
            } else if provider == LyricsProviderId::Youtube && looks_like_youtube_captions(body) {
                parse_for_provider(body, LyricsProviderId::Youtube)
            } else {
                let mut doc = parse_synced_lyrics(body);
                if doc.is_empty() {
                    doc = parse_unsynced_lyrics(body);
                }
                doc
            }
        }
        Some("RICH_SYNCED") => {
            if provider == LyricsProviderId::BetterLyrics && looks_like_ttml(body) {
                parse_ttml_lyrics(body)
            } else if provider == LyricsProviderId::Youtube && looks_like_youtube_captions(body) {
                parse_for_provider(body, LyricsProviderId::Youtube)
            } else {
                parse_rich_sync_lyrics(body)
            }
        }
        Some("UNSYNCED") => parse_unsynced_lyrics(body),
        _ => parse_for_provider(body, provider),
    }
}

pub fn load_cached(store: &Store, track_id: &str, provider: LyricsProviderId) -> Result<Option<LyricsDocument>> {
    let Some((body, sync_type, _footer)) = store.cached_lyrics(track_id, provider.as_str())? else {
        return Ok(None);
    };
    let doc = parse_cached_body(&body, sync_type.as_deref(), provider);
    if doc.is_empty() {
        Ok(None)
    } else {
        Ok(Some(doc))
    }
}

pub fn save_cached(store: &Store, track_id: &str, provider: LyricsProviderId, raw: &str, doc: &LyricsDocument) -> Result<()> {
    // Keep provider-specific raw markup (LRC/plain, TTML, YouTube JSON/VTT/XML)
    // together with an explicit format marker. If the supplied raw payload does
    // not reproduce `doc` exactly, persist the normalized document as JSON so a
    // cache reload is always lossless.
    let provider_marker = match provider {
        LyricsProviderId::Lrclib => CACHE_FORMAT_LRC,
        LyricsProviderId::BetterLyrics => CACHE_FORMAT_TTML,
        LyricsProviderId::Youtube => CACHE_FORMAT_YOUTUBE,
    };
    let reparsed = parse_for_provider(raw, provider);
    if !raw.trim().is_empty() && reparsed == *doc {
        store.cache_lyrics(track_id, provider.as_str(), raw, Some(provider_marker), "")
    } else {
        let json = serde_json::to_string(doc)?;
        store.cache_lyrics(
            track_id,
            provider.as_str(),
            &json,
            Some(CACHE_FORMAT_DOCUMENT_JSON),
            "",
        )
    }
}


pub fn parse_youtube_captions(raw: &str) -> Result<LyricsDocument> {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return Ok(LyricsDocument::default());
    }
    if trimmed.starts_with('{') {
        return parse_youtube_json3(trimmed);
    }
    if trimmed.starts_with("WEBVTT") {
        return parse_youtube_vtt(trimmed);
    }
    parse_youtube_xml_timedtext(trimmed)
}

fn parse_youtube_json3(raw: &str) -> Result<LyricsDocument> {
    #[derive(Deserialize)]
    struct Root {
        #[serde(default)]
        events: Vec<Event>,
    }
    #[derive(Deserialize)]
    struct Event {
        #[serde(rename = "tStartMs", default)]
        t_start_ms: i64,
        #[serde(rename = "dDurationMs", default)]
        d_duration_ms: i64,
        #[serde(default)]
        segs: Vec<Seg>,
    }
    #[derive(Deserialize)]
    struct Seg {
        #[serde(default)]
        utf8: String,
    }

    let root: Root = serde_json::from_str(raw).map_err(|e| anyhow!("Некорректный JSON субтитров: {e}"))?;
    let mut lines = Vec::new();
    for event in root.events {
        if event.segs.is_empty() {
            continue;
        }
        let mut text = String::new();
        for seg in event.segs {
            text.push_str(&seg.utf8);
        }
        let text = decode_html_entities(text.trim());
        if text.trim().is_empty() {
            continue;
        }
        let start = event.t_start_ms.max(0) as u64;
        let end = if event.d_duration_ms > 0 {
            start.saturating_add(event.d_duration_ms as u64)
        } else {
            start
        };
        lines.push(LyricLine {
            start_ms: start,
            end_ms: end,
            words: text,
            syllables: Vec::new(),
        });
    }
    Ok(LyricsDocument {
        lines,
        sync_type: "LINE_SYNCED".to_string(),
    })
}

fn parse_youtube_xml_timedtext(raw: &str) -> Result<LyricsDocument> {
    let text_re = Regex::new(r#"(?is)<text\s+([^>]*)>(.*?)</text>"#).unwrap();
    let attr_re = Regex::new(r#"(?i)([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*"([^"]*)""#).unwrap();
    let tag_re = Regex::new(r"(?is)<[^>]+>").unwrap();
    let mut lines = Vec::new();
    for cap in text_re.captures_iter(raw) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let inner = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let mut start: f64 = 0.0;
        let mut dur: f64 = 0.0;
        for a in attr_re.captures_iter(attrs) {
            let key = a.get(1).unwrap().as_str().to_ascii_lowercase();
            let value = a.get(2).unwrap().as_str();
            match key.as_str() {
                "start" => start = value.parse::<f64>().unwrap_or(0.0),
                "dur" => dur = value.parse::<f64>().unwrap_or(0.0),
                _ => {}
            }
        }
        let stripped = tag_re.replace_all(inner, " ");
        let decoded = decode_html_entities(stripped.trim());
        let text = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let start_ms = (start.max(0.0) * 1000.0).round() as u64;
        let end_ms = start_ms.saturating_add((dur.max(0.0) * 1000.0).round() as u64);
        lines.push(LyricLine {
            start_ms,
            end_ms,
            words: text,
            syllables: Vec::new(),
        });
    }
    if lines.is_empty() {
        // Some timedtext endpoints return bare text lines or XML without <text>.
        let stripped = tag_re.replace_all(raw, " ");
        let decoded = decode_html_entities(stripped.trim());
        let plain = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
        if !plain.is_empty() {
            return Ok(LyricsDocument {
                lines: vec![LyricLine {
                    start_ms: 0,
                    end_ms: 0,
                    words: plain,
                    syllables: Vec::new(),
                }],
                sync_type: "UNSYNCED".to_string(),
            });
        }
    }
    Ok(LyricsDocument {
        lines,
        sync_type: "LINE_SYNCED".to_string(),
    })
}

fn parse_youtube_vtt(raw: &str) -> Result<LyricsDocument> {
    let timing_re = Regex::new(
        r"(?m)^\s*(\d{1,2}):(\d{2}):(\d{2})[.,](\d{3})\s*-->\s*(\d{1,2}):(\d{2}):(\d{2})[.,](\d{3})",
    )
    .unwrap();
    let mut lines = Vec::new();
    let mut current: Option<(u64, u64)> = None;
    let mut buffer: Vec<String> = Vec::new();
    let flush = |lines: &mut Vec<LyricLine>, current: &mut Option<(u64, u64)>, buffer: &mut Vec<String>| {
        if let Some((start_ms, end_ms)) = *current {
            let text = decode_html_entities(buffer.join(" ").trim());
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !text.is_empty() {
                lines.push(LyricLine {
                    start_ms,
                    end_ms,
                    words: text,
                    syllables: Vec::new(),
                });
            }
        }
        buffer.clear();
    };

    for line in raw.lines() {
        if let Some(c) = timing_re.captures(line) {
            flush(&mut lines, &mut current, &mut buffer);
            let s = c[1].parse::<u64>().unwrap_or(0) * 3600_000
                + c[2].parse::<u64>().unwrap_or(0) * 60_000
                + c[3].parse::<u64>().unwrap_or(0) * 1000
                + c[4].parse::<u64>().unwrap_or(0);
            let e = c[5].parse::<u64>().unwrap_or(0) * 3600_000
                + c[6].parse::<u64>().unwrap_or(0) * 60_000
                + c[7].parse::<u64>().unwrap_or(0) * 1000
                + c[8].parse::<u64>().unwrap_or(0);
            current = Some((s, e));
        } else if line.trim().is_empty() {
            flush(&mut lines, &mut current, &mut buffer);
        } else if current.is_some() && !line.trim_start().starts_with("NOTE") {
            buffer.push(line.trim().to_string());
        }
    }
    flush(&mut lines, &mut current, &mut buffer);
    Ok(LyricsDocument {
        lines,
        sync_type: "LINE_SYNCED".to_string(),
    })
}

#[cfg(test)]
mod caption_tests {
    use super::*;

    #[test]
    fn parses_youtube_json3_captions() {
        let raw = r#"{"events":[{"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Hello"},{"utf8":" world"}]},{"tStartMs":3500,"dDurationMs":500,"segs":[{"utf8":"Second line"}]}]}"#;
        let doc = parse_youtube_captions(raw).unwrap();
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].start_ms, 1000);
        assert_eq!(doc.lines[0].end_ms, 3000);
        assert_eq!(doc.lines[0].words, "Hello world");
        assert_eq!(doc.lines[1].start_ms, 3500);
    }

    #[test]
    fn parses_youtube_xml_captions() {
        let raw = r#"<?xml version="1.0" encoding="utf-8"?><transcript><text start="1.5" dur="2.25">Hello &amp; world</text><text start="4.0" dur="1.0">Second line</text></transcript>"#;
        let doc = parse_youtube_captions(raw).unwrap();
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].start_ms, 1500);
        assert_eq!(doc.lines[0].end_ms, 3750);
        assert_eq!(doc.lines[0].words, "Hello & world");
    }

    #[test]
    fn parses_youtube_vtt_captions() {
        let raw = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello world\n\n00:00:04.500 --> 00:00:06.000\nSecond line\n";
        let doc = parse_youtube_captions(raw).unwrap();
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].start_ms, 1000);
        assert_eq!(doc.lines[0].end_ms, 3000);
        assert_eq!(doc.lines[1].start_ms, 4500);
        assert_eq!(doc.lines[1].words, "Second line");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synced_lrc_with_centiseconds() {
        let doc = parse_synced_lyrics("[00:12.34] Hello &amp; world\n[01:02.50]Second");
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].start_ms, 12_340);
        assert_eq!(doc.lines[0].words, "Hello & world");
        assert_eq!(doc.lines[1].start_ms, 62_500);
    }

    #[test]
    fn translated_caption_url_sets_or_replaces_tlang() {
        assert_eq!(
            translated_caption_url("https://www.youtube.com/api/timedtext?lang=en", "ru"),
            "https://www.youtube.com/api/timedtext?lang=en&tlang=ru"
        );
        assert_eq!(
            translated_caption_url(
                "https://www.youtube.com/api/timedtext?lang=en&tlang=de&kind=asr",
                "fr"
            ),
            "https://www.youtube.com/api/timedtext?lang=en&kind=asr&tlang=fr"
        );
        assert_eq!(
            translated_caption_url("https://www.youtube.com/api/timedtext?lang=en", "  "),
            "https://www.youtube.com/api/timedtext?lang=en"
        );
    }

    #[test]
    fn parses_ttml_plain_and_word_timing() {
        let plain = parse_ttml_lyrics(r#"<p begin="00:01.500" end="00:03.000">Hello <span>world</span></p>"#);
        assert_eq!(plain.lines.len(), 1);
        assert_eq!(plain.lines[0].start_ms, 1_500);
        assert_eq!(plain.lines[0].words, "Hello world");
        let timed = parse_ttml_lyrics(r#"<p begin="00:01.500" end="00:03.000"><span begin="00:01.500" end="00:02.000">Hello</span><span begin="00:02.000" end="00:03.000">world</span></p>"#);
        assert_eq!(timed.sync_type, "RICH_SYNCED");
        assert_eq!(timed.lines[0].words, "<00:01.50>Hello <00:02.00>world");
    }

    fn temp_cache_store(label: &str) -> (Store, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "aira-lyrics-cache-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("cache.db")).unwrap();
        (store, dir)
    }

    #[test]
    fn cached_lrclib_synced_and_unsynced_roundtrip() {
        let (store, dir) = temp_cache_store("lrclib");
        let synced_raw = "[00:01.00]Hello\n[00:05.50]World";
        let synced_doc = parse_for_provider(synced_raw, LyricsProviderId::Lrclib);
        assert_eq!(synced_doc.sync_type, "LINE_SYNCED");
        save_cached(&store, "track-lrc-1", LyricsProviderId::Lrclib, synced_raw, &synced_doc).unwrap();
        let marker = store.cached_lyrics("track-lrc-1", "lrclib").unwrap().unwrap().1;
        assert_eq!(marker.as_deref(), Some(CACHE_FORMAT_LRC));
        assert_eq!(
            load_cached(&store, "track-lrc-1", LyricsProviderId::Lrclib).unwrap(),
            Some(synced_doc)
        );

        let plain_raw = "First plain line\nSecond plain line";
        let plain_doc = parse_for_provider(plain_raw, LyricsProviderId::Lrclib);
        assert_eq!(plain_doc.sync_type, "UNSYNCED");
        save_cached(&store, "track-lrc-2", LyricsProviderId::Lrclib, plain_raw, &plain_doc).unwrap();
        assert_eq!(
            load_cached(&store, "track-lrc-2", LyricsProviderId::Lrclib).unwrap(),
            Some(plain_doc)
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_better_lyrics_ttml_roundtrips_plain_and_rich() {
        let (store, dir) = temp_cache_store("ttml");
        let plain_raw = r#"<tt><body><p begin="00:01.500" end="00:03.000">Hello <span>world</span></p><p begin="00:04.000" end="00:06.000">Second line</p></body></tt>"#;
        let plain_doc = parse_ttml_lyrics(plain_raw);
        assert_eq!(plain_doc.sync_type, "LINE_SYNCED");
        save_cached(&store, "track-ttml-1", LyricsProviderId::BetterLyrics, plain_raw, &plain_doc).unwrap();
        let marker = store.cached_lyrics("track-ttml-1", "better_lyrics").unwrap().unwrap().1;
        assert_eq!(marker.as_deref(), Some(CACHE_FORMAT_TTML));
        let loaded = load_cached(&store, "track-ttml-1", LyricsProviderId::BetterLyrics).unwrap().unwrap();
        assert_eq!(loaded, plain_doc);
        assert_eq!(loaded.lines[0].words, "Hello world");

        let rich_raw = r#"<tt><body><p begin="00:01.500" end="00:03.000"><span begin="00:01.500" end="00:02.000">Hello</span><span begin="00:02.000" end="00:03.000">world</span></p></body></tt>"#;
        let rich_doc = parse_ttml_lyrics(rich_raw);
        assert_eq!(rich_doc.sync_type, "RICH_SYNCED");
        save_cached(&store, "track-ttml-2", LyricsProviderId::BetterLyrics, rich_raw, &rich_doc).unwrap();
        assert_eq!(
            load_cached(&store, "track-ttml-2", LyricsProviderId::BetterLyrics).unwrap(),
            Some(rich_doc)
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_youtube_captions_roundtrip_json_xml_and_vtt() {
        let (store, dir) = temp_cache_store("youtube");
        let json_raw = r#"{"events":[{"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Hello"},{"utf8":" world"}]},{"tStartMs":3500,"dDurationMs":500,"segs":[{"utf8":"Second line"}]}]}"#;
        let json_doc = parse_for_provider(json_raw, LyricsProviderId::Youtube);
        assert_eq!(json_doc.lines.len(), 2);
        save_cached(&store, "track-yt-1", LyricsProviderId::Youtube, json_raw, &json_doc).unwrap();
        let marker = store.cached_lyrics("track-yt-1", "youtube").unwrap().unwrap().1;
        assert_eq!(marker.as_deref(), Some(CACHE_FORMAT_YOUTUBE));
        let loaded = load_cached(&store, "track-yt-1", LyricsProviderId::Youtube).unwrap().unwrap();
        assert_eq!(loaded, json_doc);
        assert_eq!(loaded.lines[0].words, "Hello world");

        let xml_raw = r#"<?xml version="1.0" encoding="utf-8"?><transcript><text start="1.5" dur="2.25">Hello &amp; world</text><text start="4.0" dur="1.0">Second line</text></transcript>"#;
        let xml_doc = parse_for_provider(xml_raw, LyricsProviderId::Youtube);
        save_cached(&store, "track-yt-2", LyricsProviderId::Youtube, xml_raw, &xml_doc).unwrap();
        assert_eq!(
            load_cached(&store, "track-yt-2", LyricsProviderId::Youtube).unwrap(),
            Some(xml_doc)
        );

        let vtt_raw = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello world\n\n00:00:04.500 --> 00:00:06.000\nSecond line\n";
        let vtt_doc = parse_for_provider(vtt_raw, LyricsProviderId::Youtube);
        save_cached(&store, "track-yt-3", LyricsProviderId::Youtube, vtt_raw, &vtt_doc).unwrap();
        assert_eq!(
            load_cached(&store, "track-yt-3", LyricsProviderId::Youtube).unwrap(),
            Some(vtt_doc)
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_legacy_markup_rows_are_repaired_and_exact_docs_use_json_fallback() {
        let (store, dir) = temp_cache_store("legacy");
        // Old builds saved raw TTML / captions under LINE_SYNCED/RICH_SYNCED.
        let ttml_raw = r#"<p begin="00:01.500" end="00:03.000">Hello <span>world</span></p>"#;
        let ttml_doc = parse_ttml_lyrics(ttml_raw);
        store
            .cache_lyrics("legacy-ttml", "better_lyrics", ttml_raw, Some("LINE_SYNCED"), "")
            .unwrap();
        assert_eq!(
            load_cached(&store, "legacy-ttml", LyricsProviderId::BetterLyrics).unwrap(),
            Some(ttml_doc)
        );

        let captions_raw = r#"{"events":[{"tStartMs":500,"dDurationMs":1000,"segs":[{"utf8":"Caption"}]}]}"#;
        let captions_doc = parse_for_provider(captions_raw, LyricsProviderId::Youtube);
        store
            .cache_lyrics("legacy-yt", "youtube", captions_raw, Some("LINE_SYNCED"), "")
            .unwrap();
        assert_eq!(
            load_cached(&store, "legacy-yt", LyricsProviderId::Youtube).unwrap(),
            Some(captions_doc)
        );

        // Raw payload that does not reproduce the supplied document exactly is
        // stored as serialized LyricsDocument JSON and still roundtrips.
        let custom_doc = LyricsDocument {
            lines: vec![LyricLine {
                start_ms: 1234,
                end_ms: 5678,
                words: "Custom line".into(),
                syllables: vec!["Custom".into(), "line".into()],
            }],
            sync_type: "LINE_SYNCED".into(),
        };
        save_cached(&store, "custom", LyricsProviderId::Lrclib, "unrelated raw", &custom_doc).unwrap();
        let marker = store.cached_lyrics("custom", "lrclib").unwrap().unwrap().1;
        assert_eq!(marker.as_deref(), Some(CACHE_FORMAT_DOCUMENT_JSON));
        assert_eq!(
            load_cached(&store, "custom", LyricsProviderId::Lrclib).unwrap(),
            Some(custom_doc)
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
