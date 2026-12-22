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
        let mut plain_fallback: Option<LyricsDocument> = None;
        for provider in [LyricsProviderId::Lrclib, LyricsProviderId::BetterLyrics] {
            match self.fetch_document(track, provider).await {
                Ok(doc) if !doc.is_empty() => {
                    if is_timed_document(&doc) {
                        return Ok(doc);
                    }
                    if plain_fallback.is_none() {
                        plain_fallback = Some(doc);
                    }
                }
                Ok(_) => {}
                Err(err) => last_error = Some(err),
            }
        }
        plain_fallback.ok_or_else(|| last_error.unwrap_or_else(|| anyhow!("Текст песни не найден")))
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
                    let Some(item) = select_lrclib_item(&items, track.duration_secs) else {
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

impl LrclibObject {
    fn has_synced(&self) -> bool {
        self.synced_lyrics
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }

    fn has_plain(&self) -> bool {
        self.plain_lyrics
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }

    fn duration_delta(&self, track_duration: u32) -> Option<f32> {
        self.duration
            .map(|d| (d - track_duration as f32).abs())
            .filter(|delta| *delta <= 10.0)
    }
}

/// Pick the LRCLIB search result to use for a track.
///
/// Search relevance does not put synced records first and a song often has several
/// records (plain-only uploads, live/remix versions, a later synced upload). The old
/// code took the first record within 10 s of the track duration, so a plain-only row
/// could shadow a synced row with the same duration and the UI reported the track as
/// unsynced forever (cached plain). Prefer synced text, closest duration first, and
/// only fall back to plain text when no synced record matches the track duration.
fn select_lrclib_item<'a>(items: &'a [LrclibObject], track_duration: Option<u32>) -> Option<&'a LrclibObject> {
    let pick_closest = |candidates: &mut dyn Iterator<Item = &'a LrclibObject>, duration: u32| -> Option<&'a LrclibObject> {
        let mut best: Option<(&'a LrclibObject, f32)> = None;
        for item in candidates {
            let Some(delta) = item.duration_delta(duration) else {
                continue;
            };
            if best.map(|(_, best_delta)| delta < best_delta).unwrap_or(true) {
                best = Some((item, delta));
            }
        }
        best.map(|(item, _)| item)
    };

    if let Some(duration) = track_duration {
        let mut synced = items.iter().filter(|item| item.has_synced());
        if let Some(item) = pick_closest(&mut synced, duration) {
            return Some(item);
        }
        let mut plain = items.iter().filter(|item| item.has_plain());
        if let Some(item) = pick_closest(&mut plain, duration) {
            return Some(item);
        }
        // No record within the duration tolerance: keep the historical first-result
        // fallback, but never return a record that carries no lyrics at all.
        if let Some(item) = items.iter().find(|item| item.has_synced()) {
            return Some(item);
        }
        return items.iter().find(|item| item.has_plain());
    }

    items
        .iter()
        .find(|item| item.has_synced())
        .or_else(|| items.iter().find(|item| item.has_plain()))
}

/// Timed document (line/rich synced or captions) as opposed to plain unsynced text.
pub fn is_timed_document(doc: &LyricsDocument) -> bool {
    !doc.is_empty() && doc.sync_type != "UNSYNCED"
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
    if trimmed.starts_with("<tt")
        || trimmed.contains("<?xml") && trimmed.contains("<tt")
        || (trimmed.contains("<p") && trimmed.contains("begin="))
    {
        return parse_ttml_lyrics(trimmed);
    }
    let synced = parse_synced_lyrics(raw);
    if !synced.is_empty() {
        synced
    } else {
        parse_unsynced_lyrics(raw)
    }
}

#[derive(Clone, Copy, Debug)]
struct LrcStamp {
    ms: u64,
}

/// Parse the inside of an LRC `[...]` tag as a timestamp.
///
/// Accepts `mm:ss`, `mm:ss.xx`, `mm:ss.xxx`, `mm:ss,xxx`, `m:ss.x`, `hh:mm:ss.xx`
/// and over-long fractions (truncated to milliseconds). Metadata tags such as
/// `[ar:...]`, `[ti:...]`, `[offset:...]` or `[00:12]` lyrics-style section names
/// fail the numeric parse and are ignored.
fn parse_lrc_timestamp(inner: &str) -> Option<u64> {
    let inner = inner.trim();
    if inner.is_empty() {
        return None;
    }
    let (clock, fraction) = match inner.find(['.', ',']) {
        Some(index) => (&inner[..index], Some(&inner[index + 1..])),
        None => (inner, None),
    };
    if let Some(frac) = fraction {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let parts: Vec<&str> = clock.split(':').collect();
    if parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let (hours, minutes, seconds): (u64, u64, u64) = match parts.as_slice() {
        [minutes, seconds] => (0, minutes.parse().ok()?, seconds.parse().ok()?),
        [hours, minutes, seconds] => (
            hours.parse().ok()?,
            minutes.parse().ok()?,
            seconds.parse().ok()?,
        ),
        _ => return None,
    };
    let millis = fraction.map(parse_fraction_ms).unwrap_or(0);
    Some(
        hours
            .saturating_mul(3_600_000)
            .saturating_add(minutes.saturating_mul(60_000))
            .saturating_add(seconds.saturating_mul(1_000))
            .saturating_add(millis),
    )
}

fn lrc_offset_ms(data: &str) -> i64 {
    let Ok(re) = Regex::new(r"(?i)\[offset:\s*([+-]?\d+)\s*\]") else {
        return 0;
    };
    let mut offset = 0i64;
    for caps in re.captures_iter(data) {
        if let Ok(value) = caps[1].parse::<i64>() {
            offset = value;
        }
    }
    offset
}

fn apply_lrc_offset(ms: u64, offset_ms: i64) -> u64 {
    if offset_ms >= 0 {
        ms.saturating_add(offset_ms as u64)
    } else {
        ms.saturating_sub(offset_ms.unsigned_abs())
    }
}

/// Consume all leading `[timestamp]` tags on an LRC line (multi-tag lines like
/// `[00:12.00][01:20.00]Chorus` produce one timed line per tag).
fn leading_lrc_stamps(line: &str) -> (Vec<LrcStamp>, &str) {
    let mut stamps = Vec::new();
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start();
        let Some(after_open) = trimmed.strip_prefix('[') else {
            break;
        };
        let Some(close) = after_open.find(']') else {
            break;
        };
        let Some(ms) = parse_lrc_timestamp(&after_open[..close]) else {
            break;
        };
        let consumed = rest.len() - trimmed.len() + close + 2;
        stamps.push(LrcStamp { ms });
        rest = &rest[consumed..];
    }
    (stamps, rest)
}

fn format_rich_tag(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    let millis = ms % 1_000;
    format!("{minutes:02}:{seconds:02}.{millis:03}")
}

/// Convert enhanced-LRC inline word tags (`<00:12.34>word`) into the normalized
/// `<MM:SS.mmm>word` rich-sync format. Returns `None` when no timestamp tags exist.
fn normalize_enhanced_words(text: &str, offset_ms: i64) -> Option<(u64, String)> {
    let mut out = String::new();
    let mut first_ms: Option<u64> = None;
    let mut found = false;
    let mut cursor = 0usize;
    while let Some(rel_open) = text[cursor..].find('<') {
        let open = cursor + rel_open;
        let Some(rel_close) = text[open + 1..].find('>') else {
            break;
        };
        let close = open + 1 + rel_close;
        let Some(ms) = parse_lrc_timestamp(&text[open + 1..close]) else {
            cursor = close + 1;
            continue;
        };
        let text_start = close + 1;
        let text_end = text[text_start..]
            .find('<')
            .map(|rel| text_start + rel)
            .unwrap_or(text.len());
        let chunk = &text[text_start..text_end];
        let chunk = decode_html_entities(chunk.trim());
        if !chunk.is_empty() {
            found = true;
            let shifted = apply_lrc_offset(ms, offset_ms);
            first_ms.get_or_insert(shifted);
            out.push('<');
            out.push_str(&format_rich_tag(shifted));
            out.push('>');
            out.push_str(&chunk);
            out.push(' ');
        }
        cursor = text_end;
    }
    if found {
        Some((first_ms.unwrap_or(0), out.trim_end().to_string()))
    } else {
        None
    }
}

pub fn parse_synced_lyrics(data: &str) -> LyricsDocument {
    let offset_ms = lrc_offset_ms(data);
    let mut lines: Vec<LyricLine> = Vec::new();
    let mut has_word_timing = false;
    for raw_line in data.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        let (stamps, text) = leading_lrc_stamps(line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let rich = normalize_enhanced_words(text, offset_ms);
        if let Some((first_word_ms, rich_words)) = rich {
            has_word_timing = true;
            if let Some(stamp) = stamps.first() {
                lines.push(LyricLine {
                    start_ms: apply_lrc_offset(stamp.ms, offset_ms),
                    end_ms: 0,
                    words: rich_words,
                    syllables: Vec::new(),
                });
            } else {
                lines.push(LyricLine {
                    start_ms: first_word_ms,
                    end_ms: 0,
                    words: rich_words,
                    syllables: Vec::new(),
                });
            }
            continue;
        }
        if stamps.is_empty() {
            continue;
        }
        let words = decode_html_entities(text);
        if words.is_empty() {
            continue;
        }
        for stamp in stamps {
            lines.push(LyricLine {
                start_ms: apply_lrc_offset(stamp.ms, offset_ms),
                end_ms: 0,
                words: words.clone(),
                syllables: Vec::new(),
            });
        }
    }
    // Multi-tag chorus lines and shuffled metadata can arrive out of timeline order;
    // `active_lyric_line` scans forward and stops at the first future line, so stable
    // sorting by start time is required for correct highlighting.
    lines.sort_by_key(|line| line.start_ms);
    LyricsDocument {
        lines,
        sync_type: if has_word_timing { "RICH_SYNCED" } else { "LINE_SYNCED" }.into(),
    }
}

pub fn parse_rich_sync_lyrics(data: &str) -> LyricsDocument {
    let mut doc = parse_synced_lyrics(data);
    if doc.is_empty() {
        // Legacy RICH_SYNCED cache rows may hold plain one-line-per-entry text.
        let lines = data
            .lines()
            .map(|raw| raw.trim().trim_matches('"'))
            .filter(|line| !line.is_empty())
            .map(|line| LyricLine {
                start_ms: 0,
                end_ms: 0,
                words: line
                    .replace("\\n", "\n")
                    .replace("\\r", "\r")
                    .replace("\\t", "\t")
                    .replace("\\\"", "\""),
                syllables: Vec::new(),
            })
            .collect::<Vec<_>>();
        return LyricsDocument {
            lines,
            sync_type: "RICH_SYNCED".into(),
        };
    }
    doc.sync_type = "RICH_SYNCED".into();
    doc
}

fn xml_attr(attrs: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r#"(?i)(?:^|\s){}\s*=\s*(?:"([^"]*)"|'([^']*)')"#,
        regex::escape(name)
    );
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(attrs)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_string())
}

pub fn parse_ttml_lyrics(data: &str) -> LyricsDocument {
    let Ok(p_re) = Regex::new(r#"(?is)<p\b([^>]*)>(.*?)</p\s*>"#) else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let Ok(span_re) = Regex::new(r#"(?is)<span\b([^>]*)>(.*?)</span\s*>"#) else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let Ok(tag_re) = Regex::new(r"(?is)<[^>]+>") else {
        return LyricsDocument { lines: Vec::new(), sync_type: "LINE_SYNCED".into() };
    };
    let mut lines = Vec::new();
    let mut has_word_timing = false;
    for cap in p_re.captures_iter(data) {
        let attrs = &cap[1];
        let Some(begin_attr) = xml_attr(attrs, "begin") else {
            continue;
        };
        let begin = parse_ttml_time(&begin_attr);
        let end = if let Some(end_attr) = xml_attr(attrs, "end") {
            parse_ttml_time(&end_attr)
        } else if let Some(dur_attr) = xml_attr(attrs, "dur") {
            begin.saturating_add(parse_ttml_time(&dur_attr))
        } else {
            0
        };
        let inner = &cap[2];
        let mut spans: Vec<(u64, String)> = Vec::new();
        for span in span_re.captures_iter(inner) {
            let span_attrs = &span[1];
            let Some(span_begin) = xml_attr(span_attrs, "begin") else {
                continue;
            };
            let start = parse_ttml_time(&span_begin);
            let word = tag_re.replace_all(&span[2], "");
            let word = decode_html_entities(word.trim());
            let word = word.split_whitespace().collect::<Vec<_>>().join(" ");
            if !word.is_empty() {
                spans.push((start, word));
            }
        }
        let words = if spans.is_empty() {
            let stripped = tag_re.replace_all(inner, " ");
            let decoded = decode_html_entities(stripped.trim());
            decoded.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            has_word_timing = true;
            let mut joined = String::new();
            for (start, word) in spans {
                joined.push('<');
                joined.push_str(&format_rich_tag(start));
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
    // Lines without an explicit end/dur fall back to the next line's begin.
    for index in 0..lines.len() {
        if lines[index].end_ms == 0 {
            if let Some(next) = lines.get(index + 1) {
                if next.start_ms > lines[index].start_ms {
                    lines[index].end_ms = next.start_ms;
                }
            }
        }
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
    let digits: Vec<u8> = fraction
        .bytes()
        .filter(|b| b.is_ascii_digit())
        .take(3)
        .map(|b| b - b'0')
        .collect();
    if digits.is_empty() {
        return 0;
    }
    let mut value = 0u64;
    for digit in &digits {
        value = value * 10 + *digit as u64;
    }
    for _ in digits.len()..3 {
        value *= 10;
    }
    value
}

fn parse_ttml_time(value: &str) -> u64 {
    let value = value.trim();
    if let Some(ms) = value.strip_suffix("ms") {
        return ms
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| *v >= 0.0)
            .map(|v| v.round() as u64)
            .unwrap_or(0);
    }
    if let Some(secs) = value.strip_suffix('s') {
        return secs
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| *v >= 0.0)
            .map(|v| (v * 1000.0).round() as u64)
            .unwrap_or(0);
    }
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
    let seconds = seconds.trim();
    match seconds.split_once(['.', ',']) {
        Some((sec, frac)) => sec.parse::<u64>().unwrap_or(0) * 1000 + parse_fraction_ms(frac),
        None => seconds
            .parse::<f64>()
            .ok()
            .filter(|v| *v >= 0.0)
            .map(|v| (v * 1000.0).round() as u64)
            .unwrap_or(0),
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

fn provider_from_str(value: &str) -> Option<LyricsProviderId> {
    match value.trim() {
        PROVIDER_LRCLIB => Some(LyricsProviderId::Lrclib),
        PROVIDER_BETTER_LYRICS => Some(LyricsProviderId::BetterLyrics),
        PROVIDER_YOUTUBE => Some(LyricsProviderId::Youtube),
        _ => None,
    }
}

/// Load a cached lyrics document together with the provider that actually produced it.
/// The key provider is the user's selected provider (cache slot); fallback providers keep
/// their own cache rows under that slot, and the source name lives in `lyrics_cache.footer`.
pub fn load_cached_with_source(
    store: &Store,
    track_id: &str,
    provider: LyricsProviderId,
) -> Result<Option<(LyricsDocument, Option<LyricsProviderId>)>> {
    let Some((body, sync_type, footer)) = store.cached_lyrics(track_id, provider.as_str())? else {
        return Ok(None);
    };
    let doc = parse_cached_body(&body, sync_type.as_deref(), provider);
    if doc.is_empty() {
        Ok(None)
    } else {
        Ok(Some((doc, provider_from_str(&footer))))
    }
}

pub fn load_cached(store: &Store, track_id: &str, provider: LyricsProviderId) -> Result<Option<LyricsDocument>> {
    Ok(load_cached_with_source(store, track_id, provider)?.map(|(doc, _)| doc))
}

pub fn save_cached(store: &Store, track_id: &str, provider: LyricsProviderId, raw: &str, doc: &LyricsDocument) -> Result<()> {
    save_cached_with_source(store, track_id, provider, provider, raw, doc)
}

/// Persist a lyrics document in the cache slot of `provider` while recording the provider
/// that actually produced `raw`/`doc` (a fallback source can differ from the preferred one).
pub fn save_cached_with_source(
    store: &Store,
    track_id: &str,
    provider: LyricsProviderId,
    source_provider: LyricsProviderId,
    raw: &str,
    doc: &LyricsDocument,
) -> Result<()> {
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
        store.cache_lyrics(
            track_id,
            provider.as_str(),
            raw,
            Some(provider_marker),
            source_provider.as_str(),
        )
    } else {
        let json = serde_json::to_string(doc)?;
        store.cache_lyrics(
            track_id,
            provider.as_str(),
            &json,
            Some(CACHE_FORMAT_DOCUMENT_JSON),
            source_provider.as_str(),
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
        /// Per-word offset from `tStartMs` (YouTube ASR timedtext `json3`).
        #[serde(rename = "tOffsetMs", default)]
        t_offset_ms: Option<i64>,
    }

    let root: Root = serde_json::from_str(raw).map_err(|e| anyhow!("Некорректный JSON субтитров: {e}"))?;
    let mut lines = Vec::new();
    let mut has_word_timing = false;
    for event in root.events {
        if event.segs.is_empty() {
            continue;
        }
        let mut text = String::new();
        let start = event.t_start_ms.max(0) as u64;
        let mut rich = String::new();
        let event_has_word_offsets = event.segs.iter().any(|seg| {
            seg.t_offset_ms.is_some() && !seg.utf8.trim().is_empty()
        });
        for seg in event.segs {
            text.push_str(&seg.utf8);
            if event_has_word_offsets {
                if seg.utf8.trim().is_empty() {
                    rich.push_str(&seg.utf8);
                } else {
                    let word_ms = start.saturating_add(seg.t_offset_ms.unwrap_or(0).max(0) as u64);
                    rich.push('<');
                    rich.push_str(&format_rich_tag(word_ms));
                    rich.push('>');
                    rich.push_str(&seg.utf8);
                }
            }
        }
        let text = decode_html_entities(text.trim());
        if text.trim().is_empty() {
            continue;
        }
        let end = if event.d_duration_ms > 0 {
            start.saturating_add(event.d_duration_ms as u64)
        } else {
            start
        };
        let rich = rich.trim().to_string();
        let event_is_rich = event_has_word_offsets && rich.contains('>');
        if event_is_rich {
            has_word_timing = true;
        }
        lines.push(LyricLine {
            start_ms: start,
            end_ms: end,
            words: if event_is_rich { decode_html_entities(&rich) } else { text },
            syllables: Vec::new(),
        });
    }
    Ok(LyricsDocument {
        lines,
        sync_type: if has_word_timing { "RICH_SYNCED" } else { "LINE_SYNCED" }.to_string(),
    })
}

fn parse_youtube_xml_timedtext(raw: &str) -> Result<LyricsDocument> {
    let text_re = Regex::new(r#"(?is)<text\s+([^>]*)>(.*?)</text\s*>"#).unwrap();
    let attr_re = Regex::new(r#"(?i)([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap();
    let tag_re = Regex::new(r"(?is)<[^>]+>").unwrap();
    let mut lines = Vec::new();
    for cap in text_re.captures_iter(raw) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let inner = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let mut start: f64 = 0.0;
        let mut dur: f64 = 0.0;
        for a in attr_re.captures_iter(attrs) {
            let key = a.get(1).unwrap().as_str().to_ascii_lowercase();
            let value = a.get(2).or_else(|| a.get(3)).map(|m| m.as_str()).unwrap_or("");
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
        // A timedtext XML document with no usable <text> cues is empty, not plain
        // lyrics: never leak raw markup into the unsynced plain-text view.
        if raw.contains("<text") || raw.contains("<transcript") {
            return Ok(LyricsDocument {
                lines,
                sync_type: "LINE_SYNCED".to_string(),
            });
        }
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
        r"(?m)^\s*(\d{1,3}(?::\d{1,3}){1,2})[.,](\d{1,3})\s*-->\s*(\d{1,3}(?::\d{1,3}){1,2})[.,](\d{1,3})",
    )
    .unwrap();
    let tag_re = Regex::new(r"<[^>]+>").unwrap();
    let mut lines = Vec::new();
    let mut current: Option<(u64, u64)> = None;
    let mut buffer: Vec<String> = Vec::new();
    let cue_ms = |clock: &str, fraction: &str| -> u64 {
        let parts: Vec<u64> = clock
            .split(':')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect();
        let seconds = match parts.as_slice() {
            [h, m, s] => h * 3600 + m * 60 + s,
            [m, s] => m * 60 + s,
            [s] => *s,
            _ => 0,
        };
        seconds * 1000 + parse_fraction_ms(fraction)
    };
    let flush = |lines: &mut Vec<LyricLine>, current: &mut Option<(u64, u64)>, buffer: &mut Vec<String>| {
        if let Some((start_ms, end_ms)) = current.take() {
            let raw_text = buffer.join(" ");
            let stripped = tag_re.replace_all(&raw_text, " ");
            let text = decode_html_entities(stripped.trim());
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
            let s = cue_ms(&c[1], &c[2]);
            let e = cue_ms(&c[3], &c[4]);
            current = Some((s, e));
        } else if line.trim().is_empty() {
            flush(&mut lines, &mut current, &mut buffer);
        } else if current.is_some()
            && !line.trim_start().starts_with("NOTE")
            && !line.trim_start().starts_with("STYLE")
            && !line.trim_start().starts_with("REGION")
        {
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
    fn translated_caption_payload_keeps_original_timings() {
        // YouTube `tlang` translated timedtext returns the same start/duration fields as the
        // source captions; parsing must preserve those timestamps line for line.
        let url = translated_caption_url(
            "https://www.youtube.com/api/timedtext?lang=en&kind=asr",
            "ru",
        );
        assert_eq!(url, "https://www.youtube.com/api/timedtext?lang=en&kind=asr&tlang=ru");
        let translated = r#"{"events":[{"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Привет"}]},{"tStartMs":3500,"dDurationMs":500,"segs":[{"utf8":"мир"}]}]}"#;
        let doc = parse_for_provider(translated, LyricsProviderId::Youtube);
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        assert_eq!(doc.lines[0].start_ms, 1_000);
        assert_eq!(doc.lines[0].end_ms, 3_000);
        assert_eq!(doc.lines[0].words, "Привет");
        assert_eq!(doc.lines[1].start_ms, 3_500);
        assert_eq!(doc.lines[1].end_ms, 4_000);
        assert_eq!(doc.lines[1].words, "мир");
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
        assert_eq!(timed.lines[0].words, "<00:01.500>Hello <00:02.000>world");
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

    fn lrclib_item(duration: f32, synced: Option<&str>, plain: Option<&str>) -> LrclibObject {
        LrclibObject {
            id: None,
            name: None,
            track_name: None,
            artist_name: None,
            album_name: None,
            duration: Some(duration),
            instrumental: false,
            plain_lyrics: plain.map(str::to_string),
            synced_lyrics: synced.map(str::to_string),
        }
    }

    #[test]
    fn lrclib_selection_prefers_synced_and_closest_duration() {
        let plain_first = lrclib_item(193.0, None, Some("plain words"));
        let synced_second = lrclib_item(195.0, Some("[00:01.00]synced words"), Some("plain"));
        let items = vec![plain_first, synced_second];
        let picked = select_lrclib_item(&items, Some(196)).expect("a result");
        assert!(picked.has_synced(), "plain-only first result must not shadow synced record");
        assert_eq!(picked.duration, Some(195.0));

        let far_synced = lrclib_item(170.0, Some("[00:01.00]other version"), None);
        let close_synced = lrclib_item(194.0, Some("[00:01.00]closest"), None);
        let far_plain = lrclib_item(196.0, None, Some("plain"));
        let items = vec![far_synced, close_synced, far_plain];
        let picked = select_lrclib_item(&items, Some(196)).unwrap();
        assert_eq!(picked.synced_lyrics.as_deref(), Some("[00:01.00]closest"));

        // No synced record within 10 s -> closest plain record within tolerance.
        let plain_close = lrclib_item(195.0, None, Some("plain close"));
        let plain_far = lrclib_item(180.0, None, Some("plain far"));
        let items = vec![plain_far, lrclib_item(120.0, Some("[00:01.00]wrong song"), None), plain_close];
        let picked = select_lrclib_item(&items, Some(196)).unwrap();
        assert_eq!(picked.plain_lyrics.as_deref(), Some("plain close"));

        // Records without any lyrics are never selected over a usable later record.
        let empty = lrclib_item(195.0, Some("   "), Some("  "));
        let usable = lrclib_item(195.0, Some("[00:01.00]usable"), None);
        let items = vec![empty, usable];
        assert!(select_lrclib_item(&items, Some(195)).unwrap().has_synced());

        // Unknown track duration -> first synced, else first plain.
        let items = vec![
            lrclib_item(100.0, None, Some("plain")),
            lrclib_item(200.0, Some("[00:01.00]synced"), None),
        ];
        assert!(select_lrclib_item(&items, None).unwrap().has_synced());
        let plain_only = vec![lrclib_item(100.0, None, Some("plain"))];
        assert_eq!(select_lrclib_item(&plain_only, None).unwrap().plain_lyrics.as_deref(), Some("plain"));
        assert!(select_lrclib_item(&[], Some(100)).is_none());
    }

    #[test]
    fn lrc_parses_flexible_timestamps_multiple_tags_offsets_and_metadata() {
        let raw = "[ar:Artist]\n[ti:Title]\n[length:03:00]\n[00:12]Hello\n[00:13.5]World\n[00:14.25]A\n[00:15.250]B\n[00:16,500]C\n[01:02:03.4]Hours\n[00:00.00]intro\n[00:17.00]   \n";
        let doc = parse_synced_lyrics(raw);
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        let got = doc.lines.iter().map(|l| (l.start_ms, l.words.as_str())).collect::<Vec<_>>();
        assert_eq!(got, vec![
            (0, "intro"),
            (12_000, "Hello"),
            (13_500, "World"),
            (14_250, "A"),
            (15_250, "B"),
            (16_500, "C"),
            (3_723_400, "Hours"),
        ]);

        // Multiple timestamps on one line, written out of chronological order.
        let multi = parse_synced_lyrics("[01:20.50][00:12.00]Chorus line\n[00:30.00]Verse");
        let got = multi.lines.iter().map(|l| (l.start_ms, l.words.as_str())).collect::<Vec<_>>();
        assert_eq!(got, vec![
            (12_000, "Chorus line"),
            (30_000, "Verse"),
            (80_500, "Chorus line"),
        ]);

        // [offset:+N] shifts every line later, negative shifts earlier and clamps at 0.
        let plus = parse_synced_lyrics("[offset:+500]\n[00:01.00]A\n[00:02.00]B");
        assert_eq!(plus.lines.iter().map(|l| l.start_ms).collect::<Vec<_>>(), vec![1_500, 2_500]);
        let minus = parse_synced_lyrics("[offset:-500]\n[00:00.20]Zero\n[00:02.00]B");
        assert_eq!(minus.lines.iter().map(|l| l.start_ms).collect::<Vec<_>>(), vec![0, 1_500]);
        // Metadata tags never become lyric lines.
        assert!(parse_synced_lyrics("[ar:Artist]\n[by:Someone]\n[offset:100]").is_empty());
    }

    #[test]
    fn lrc_enhanced_word_timings_become_rich_sync_with_offset() {
        let doc = parse_synced_lyrics("[00:01.00]<00:01.00>Hello <00:01.50>big <00:02.00>world &amp; more");
        assert_eq!(doc.sync_type, "RICH_SYNCED");
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(doc.lines[0].start_ms, 1_000);
        assert_eq!(doc.lines[0].words, "<00:01.000>Hello <00:01.500>big <00:02.000>world & more");

        let shifted = parse_synced_lyrics("[offset:+100]\n[00:01.00]<00:01.00>Hello <00:01.50>world");
        assert_eq!(shifted.sync_type, "RICH_SYNCED");
        assert_eq!(shifted.lines[0].start_ms, 1_100);
        assert_eq!(shifted.lines[0].words, "<00:01.100>Hello <00:01.600>world");

        // Legacy RICH_SYNCED cache rows with enhanced LRC still parse as rich words.
        let legacy = parse_rich_sync_lyrics("[00:01.00]<00:01.00>Hello <00:01.50>world");
        assert_eq!(legacy.sync_type, "RICH_SYNCED");
        assert!(legacy.lines[0].words.starts_with("<00:01.000>Hello"));

        // LRC with timestamps but no lyric text is empty so plain fallback can run.
        let only_meta = parse_synced_lyrics("[00:01.00]   \n[ti:Title]");
        assert!(only_meta.is_empty());
        let plain = parse_for_provider("First line\nSecond line", LyricsProviderId::Lrclib);
        assert_eq!(plain.sync_type, "UNSYNCED");
        assert_eq!(plain.lines.len(), 2);
    }

    #[test]
    fn ttml_and_caption_variants_keep_timings_and_word_offsets() {
        // Reversed attributes, single quotes, begin-only lines and seconds/dur times.
        let ttml = r#"<tt><body>
            <p end="00:03.000" begin='00:01.500'>Hello <span>world</span></p>
            <p begin="4.25s">Second line</p>
            <p begin="00:00:06.000" dur="1.5s">Third line</p>
        </body></tt>"#;
        let doc = parse_ttml_lyrics(ttml);
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        assert_eq!(doc.lines.len(), 3);
        assert_eq!((doc.lines[0].start_ms, doc.lines[0].end_ms, doc.lines[0].words.as_str()), (1_500, 3_000, "Hello world"));
        assert_eq!((doc.lines[1].start_ms, doc.lines[1].end_ms), (4_250, 6_000));
        assert_eq!((doc.lines[2].start_ms, doc.lines[2].end_ms), (6_000, 7_500));

        let rich = parse_ttml_lyrics(r#"<p begin="00:01.500" end="00:03.000"><span begin="00:01.500">Hello</span><span begin="00:02.000">world</span></p>"#);
        assert_eq!(rich.sync_type, "RICH_SYNCED");
        assert_eq!(rich.lines[0].words, "<00:01.500>Hello <00:02.000>world");

        // YouTube json3 per-segment word offsets become rich-sync tags.
        let json = r#"{"events":[{"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Hel","tOffsetMs":0},{"utf8":"lo ","tOffsetMs":250},{"utf8":"world","tOffsetMs":800}]}]}"#;
        let doc = parse_youtube_captions(json).unwrap();
        assert_eq!(doc.sync_type, "RICH_SYNCED");
        assert_eq!(doc.lines[0].words, "<00:01.000>Hel<00:01.250>lo <00:01.800>world");

        // Empty timedtext XML is an empty timed document, never raw markup as plain text.
        let empty_xml = r#"<?xml version="1.0"?><transcript></transcript>"#;
        let doc = parse_youtube_captions(empty_xml).unwrap();
        assert!(doc.is_empty());
        assert_eq!(doc.sync_type, "LINE_SYNCED");
        let unused_cues = r#"<transcript><text start="1" dur="1">  </text></transcript>"#;
        let doc = parse_youtube_captions(unused_cues).unwrap();
        assert!(doc.is_empty());
        assert_eq!(doc.sync_type, "LINE_SYNCED");

        // VTT without hours, with cue identifiers, cue settings and inline tags.
        let vtt = "WEBVTT\n\nintro-cue\n00:01.000 --> 00:03.500 align:start\n<v Singer>Hello</v> world\n\n00:04.250 --> 00:06.000\nSecond line\n";
        let doc = parse_youtube_captions(vtt).unwrap();
        assert_eq!(doc.lines.len(), 2);
        assert_eq!((doc.lines[0].start_ms, doc.lines[0].end_ms, doc.lines[0].words.as_str()), (1_000, 3_500, "Hello world"));
        assert_eq!((doc.lines[1].start_ms, doc.lines[1].end_ms, doc.lines[1].words.as_str()), (4_250, 6_000, "Second line"));
    }

    #[test]
    fn cache_records_fallback_source_provider_and_legacy_rows_default_to_key_provider() {
        let (store, dir) = temp_cache_store("source");
        let ttml_raw = r#"<tt><body><p begin="00:01.000" end="00:02.000">Fallback timed line</p></body></tt>"#;
        let doc = parse_ttml_lyrics(ttml_raw);
        assert!(is_timed_document(&doc));
        save_cached_with_source(
            &store,
            "fallback-track",
            LyricsProviderId::Lrclib,
            LyricsProviderId::BetterLyrics,
            ttml_raw,
            &doc,
        )
        .unwrap();
        // Raw TTML under the LRCLIB slot cannot be reparsed by the LRC parser, so the
        // lossless DOCUMENT_JSON format is used and the source provider is kept.
        let (body, marker, footer) = store.cached_lyrics("fallback-track", "lrclib").unwrap().unwrap();
        assert_eq!(marker.as_deref(), Some(CACHE_FORMAT_DOCUMENT_JSON));
        assert!(body.starts_with('{'));
        assert_eq!(footer, "better_lyrics");
        let (loaded, source) = load_cached_with_source(&store, "fallback-track", LyricsProviderId::Lrclib)
            .unwrap()
            .unwrap();
        assert_eq!(loaded, doc);
        assert_eq!(source, Some(LyricsProviderId::BetterLyrics));

        // Legacy rows with an empty footer resolve to the cache-slot provider.
        store
            .cache_lyrics("legacy-footer", "lrclib", "[00:01.00]Old synced", Some("LRC"), "")
            .unwrap();
        let (loaded, source) = load_cached_with_source(&store, "legacy-footer", LyricsProviderId::Lrclib)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.sync_type, "LINE_SYNCED");
        assert_eq!(source, None);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
