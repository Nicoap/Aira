//! YouTube TV player extraction with yt-dlp's EJS signature solver.
//!
//! rustypipe 0.11.x ships an outdated player-JS deobfuscator, so its `player()` calls fail with
//! `could not get deobf data`. The TVHTML5 InnerTube client still returns a progressive stream
//! when called with a TV OAuth token and the player's 8-digit `signatureTimestamp`, but the stream
//! URL is protected by `signatureCipher`. We solve `sig` and `n` challenges with the EJS solver
//! (bundled minified JS, run through a local Node.js runtime).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

const EJS_LIB: &str = include_str!("ejs/solver.lib.min.js");
const EJS_CORE: &str = include_str!("ejs/solver.core.min.js");
/// Player/EJS scripts are untrusted and some versions recurse without end.
/// Bound QuickJS so a pathological solver fails instead of freezing the UI.
const EJS_SOLVER_TIME_LIMIT: Duration = Duration::from_secs(2);
const EJS_SOLVER_MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;
const EJS_SOLVER_STACK_LIMIT_BYTES: usize = 2 * 1024 * 1024;

const TV_CLIENT_VERSION: &str = "7.20260707.07.00";
const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";
const IFRAME_API_URL: &str = "https://www.youtube.com/iframe_api";
const YOUTUBEI_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";

static INPUT_COUNTER: AtomicU64 = AtomicU64::new(0);
static NODE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Optional host-provided JS runner used on Android (system WebView/V8).
/// Receives a self-contained HTML solver page and returns the EJS result JSON.
static PLATFORM_SOLVER: OnceLock<fn(&str) -> Result<String>> = OnceLock::new();

/// Register the platform HTML/JS runner for EJS challenge solving.
pub fn register_platform_solver(solver: fn(&str) -> Result<String>) {
    let _ = PLATFORM_SOLVER.set(solver);
}


#[derive(Clone)]
pub struct TvPlayerJs {
    pub js: String,
    pub signature_timestamp: u64,
}

/// Discover the current TV player JS and its 8-digit signature timestamp.
pub async fn fetch_player_js(http: &reqwest::Client) -> Result<TvPlayerJs> {
    let api = http
        .get(IFRAME_API_URL)
        .header(reqwest::header::USER_AGENT, CHROME_UA)
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .context("failed to load YouTube iframe_api")?
        .error_for_status()
        .context("YouTube iframe_api returned an error")?
        .text()
        .await
        .context("failed to read YouTube iframe_api")?;
    let hash_re = regex::Regex::new(r"player[/\\]+([A-Za-z0-9_-]{8})[/\\]+")?;
    let hash = hash_re
        .captures(&api)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow!("could not find player hash in iframe_api"))?;
    let js_url = format!(
        "https://www.youtube.com/s/player/{hash}/tv-player-ias-tcl.vflset/tv-player-ias-tcl.js"
    );
    let js = http
        .get(&js_url)
        .header(reqwest::header::USER_AGENT, CHROME_UA)
        .timeout(Duration::from_secs(40))
        .send()
        .await
        .with_context(|| format!("failed to load player JS {js_url}"))?
        .error_for_status()
        .with_context(|| format!("player JS returned an error: {js_url}"))?
        .text()
        .await
        .context("failed to read player JS")?;
    let sts_re = regex::Regex::new(r#"(?:signatureTimestamp|sts)\s*[:=]\s*["']?(\d{5,8})"#)?;
    let signature_timestamp = sts_re
        .captures(&js)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .ok_or_else(|| anyhow!("could not find signatureTimestamp in player JS"))?;
    Ok(TvPlayerJs {
        js,
        signature_timestamp,
    })
}

/// Resolve a progressive stream URL using the TVHTML5 InnerTube client and EJS deobfuscation.
pub async fn resolve_stream(
    http: &reqwest::Client,
    storage_dir: &Path,
    access_token: &str,
    video_id: &str,
    hl: &str,
    gl: &str,
    player_js: &TvPlayerJs,
) -> Result<String> {
    Ok(resolve_stream_with_len(
        http,
        storage_dir,
        access_token,
        video_id,
        hl,
        gl,
        player_js,
    )
    .await?
    .0)
}

/// Same as [`resolve_stream`], also returning the format's `contentLength` when present.
pub async fn resolve_stream_with_len(
    http: &reqwest::Client,
    storage_dir: &Path,
    access_token: &str,
    video_id: &str,
    hl: &str,
    gl: &str,
    player_js: &TvPlayerJs,
) -> Result<(String, Option<u64>)> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "TVHTML5",
                "clientVersion": TV_CLIENT_VERSION,
                "hl": hl,
                "gl": gl,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": {
                "signatureTimestamp": player_js.signature_timestamp,
            }
        }
    });
    let response = http
        .post(YOUTUBEI_PLAYER_URL)
        .header(reqwest::header::USER_AGENT, TV_UA)
        .header(reqwest::header::ORIGIN, "https://www.youtube.com")
        .header(reqwest::header::REFERER, "https://www.youtube.com/tv")
        .header("X-YouTube-Client-Name", "7")
        .header("X-YouTube-Client-Version", TV_CLIENT_VERSION)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(30))
        .json(&body)
        .send()
        .await
        .context("TV player request failed")?;
    let status = response.status();
    let text = response.text().await.context("failed to read TV player response")?;
    if !status.is_success() {
        let preview: String = text.chars().take(300).collect();
        return Err(anyhow!("TV player HTTP {status}: {preview}"));
    }
    let root: Value = serde_json::from_str(&text).context("invalid TV player JSON")?;
    let playability = root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if playability != "OK" {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown reason");
        return Err(anyhow!("TV player unavailable: {playability} ({reason})"));
    }
    let formats = root
        .pointer("/streamingData/formats")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| anyhow!("TV player returned no formats"))?;
    let format = formats
        .iter()
        .max_by_key(|f| f.get("bitrate").and_then(Value::as_u64).unwrap_or(0))
        .ok_or_else(|| anyhow!("TV player returned no usable formats"))?;
    let content_length = format
        .get("contentLength")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        });
    if let Some(url) = format.get("url").and_then(Value::as_str) {
        if !url.is_empty() {
            return Ok((url.to_string(), content_length));
        }
    }
    let cipher = format
        .get("signatureCipher")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("TV format has neither url nor signatureCipher"))?;

    let mut cipher_s: Option<String> = None;
    let mut cipher_url: Option<String> = None;
    let mut sig_param = String::from("sig");
    for part in cipher.split('&') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key {
            "s" => cipher_s = Some(percent_decode(value)),
            "url" => cipher_url = Some(percent_decode(value)),
            "sp" => {
                let decoded = percent_decode(value);
                if !decoded.is_empty() {
                    sig_param = decoded;
                }
            }
            _ => {}
        }
    }
    let cipher_s = cipher_s.ok_or_else(|| anyhow!("signatureCipher has no s parameter"))?;
    let cipher_url = cipher_url.ok_or_else(|| anyhow!("signatureCipher has no url parameter"))?;

    let (base, query) = cipher_url
        .split_once('?')
        .map(|(b, q)| (b.to_string(), q.to_string()))
        .unwrap_or((cipher_url.clone(), String::new()));
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    let n_challenge = pairs
        .iter()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.clone());

    let storage = storage_dir.to_path_buf();
    let player_source = player_js.js.clone();
    let sig_challenge = cipher_s.clone();
    let n_for_task = n_challenge.clone();
    let solved = tokio::task::spawn_blocking(move || {
        solve_challenges(&storage, &player_source, &sig_challenge, n_for_task.as_deref())
    })
    .await
    .context("EJS solver task panicked")??;

    let sig_solved = solved
        .get(&cipher_s)
        .cloned()
        .ok_or_else(|| anyhow!("EJS solver returned no signature"))?;
    let n_solved = match &n_challenge {
        Some(n) => Some(
            solved
                .get(n)
                .cloned()
                .ok_or_else(|| anyhow!("EJS solver returned no n parameter"))?,
        ),
        None => None,
    };

    let mut sig_replaced = false;
    for (key, value) in pairs.iter_mut() {
        if *key == sig_param {
            *value = sig_solved.clone();
            sig_replaced = true;
        } else if key == "n" {
            if let Some(n) = &n_solved {
                *value = n.clone();
            }
        }
    }
    if !sig_replaced {
        pairs.push((sig_param, sig_solved));
    }
    let encoded_query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    Ok((format!("{base}?{encoded_query}"), content_length))
}

/// Discover the WEB/WEB_REMIX player JS from the music watch page (with iframe_api
/// fallback) and its signatureTimestamp. Used for solving `signatureCipher` on adaptive
/// WEB_REMIX formats when the VISIONOS client is bot-gated and TV only returns format 18.
pub async fn fetch_web_player_js(
    http: &reqwest::Client,
    video_id: &str,
) -> Result<TvPlayerJs> {
    let mut last_err: Option<anyhow::Error> = None;
    let mut candidates: Vec<String> = Vec::new();
    let watch_url = format!("https://music.youtube.com/watch?v={video_id}");
    match http
        .get(&watch_url)
        .header(reqwest::header::USER_AGENT, CHROME_UA)
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .timeout(Duration::from_secs(25))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => match response.text().await {
            Ok(html) => {
                if let Ok(re) =
                    regex::Regex::new(r#"/s/player/([A-Za-z0-9_-]{8})/(player_es6[^"'\\\s<>]*/base\.js)"#)
                {
                    if let Some(caps) = re.captures(&html) {
                        candidates.push(format!(
                            "https://www.youtube.com/s/player/{}/{}",
                            &caps[1], &caps[2]
                        ));
                    }
                }
            }
            Err(e) => last_err = Some(anyhow!("failed to read music watch page: {e}")),
        },
        Ok(response) => {
            last_err = Some(anyhow!("music watch page returned HTTP {}", response.status()));
        }
        Err(e) => last_err = Some(anyhow!("music watch page request failed: {e}")),
    }
    if let Ok(response) = http
        .get(IFRAME_API_URL)
        .header(reqwest::header::USER_AGENT, CHROME_UA)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        if let Ok(text) = response.text().await {
            if let Ok(hash_re) = regex::Regex::new(r"player[/\\]+([A-Za-z0-9_-]{8})[/\\]+") {
                if let Some(hash) = hash_re.captures(&text).and_then(|c| c.get(1)) {
                    let hash = hash.as_str();
                    candidates.push(format!(
                        "https://www.youtube.com/s/player/{hash}/player_es6.vflset/en_US/base.js"
                    ));
                    candidates.push(format!(
                        "https://www.youtube.com/s/player/{hash}/player_es6_tcl.vflset/en_US/base.js"
                    ));
                }
            }
        }
    }
    for js_url in candidates {
        match http
            .get(&js_url)
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .timeout(Duration::from_secs(40))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => match response.text().await {
                Ok(js) if js.len() > 10_000 => {
                    let sts_re =
                        regex::Regex::new(r#"(?:signatureTimestamp|sts)\s*[:=]\s*["']?(\d{5,8})"#)?;
                    if let Some(signature_timestamp) = sts_re
                        .captures(&js)
                        .and_then(|c| c.get(1))
                        .and_then(|m| m.as_str().parse::<u64>().ok())
                    {
                        return Ok(TvPlayerJs {
                            js,
                            signature_timestamp,
                        });
                    }
                    last_err = Some(anyhow!("player JS has no signatureTimestamp: {js_url}"));
                }
                Ok(_) => last_err = Some(anyhow!("player JS response too short: {js_url}")),
                Err(e) => last_err = Some(anyhow!("failed to read player JS {js_url}: {e}")),
            },
            Ok(response) => {
                last_err = Some(anyhow!(
                    "player JS returned HTTP {}: {js_url}",
                    response.status()
                ));
            }
            Err(e) => last_err = Some(anyhow!("player JS request failed: {js_url}: {e}")),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not locate web player JS")))
}

/// Parse a `signatureCipher` (s/sp/url), solve the `sig` and `n` challenges with EJS, and
/// rebuild the playable googlevideo URL.
pub async fn resolve_signature_cipher(
    storage_dir: &Path,
    player_js: &TvPlayerJs,
    signature_cipher: &str,
) -> Result<String> {
    let mut cipher_s: Option<String> = None;
    let mut cipher_url: Option<String> = None;
    let mut sig_param = String::from("sig");
    for part in signature_cipher.split('&') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key {
            "s" => cipher_s = Some(percent_decode(value)),
            "url" => cipher_url = Some(percent_decode(value)),
            "sp" => {
                let decoded = percent_decode(value);
                if !decoded.is_empty() {
                    sig_param = decoded;
                }
            }
            _ => {}
        }
    }
    let cipher_s = cipher_s.ok_or_else(|| anyhow!("signatureCipher has no s parameter"))?;
    let cipher_url = cipher_url.ok_or_else(|| anyhow!("signatureCipher has no url parameter"))?;
    let (base, query) = cipher_url
        .split_once('?')
        .map(|(b, q)| (b.to_string(), q.to_string()))
        .unwrap_or((cipher_url.clone(), String::new()));
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    let n_challenge = pairs
        .iter()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.clone());

    let storage = storage_dir.to_path_buf();
    let player_source = player_js.js.clone();
    let sig_challenge = cipher_s.clone();
    let n_for_task = n_challenge.clone();
    let solved = tokio::task::spawn_blocking(move || {
        solve_challenges(&storage, &player_source, &sig_challenge, n_for_task.as_deref())
    })
    .await
    .context("EJS solver task panicked")??;

    let sig_solved = solved
        .get(&cipher_s)
        .cloned()
        .ok_or_else(|| anyhow!("EJS solver returned no signature"))?;
    let n_solved = match &n_challenge {
        Some(n) => Some(
            solved
                .get(n)
                .cloned()
                .ok_or_else(|| anyhow!("EJS solver returned no n parameter"))?,
        ),
        None => None,
    };
    let mut sig_replaced = false;
    for (key, value) in pairs.iter_mut() {
        if *key == sig_param {
            *value = sig_solved.clone();
            sig_replaced = true;
        } else if key == "n" {
            if let Some(n) = &n_solved {
                *value = n.clone();
            }
        }
    }
    if !sig_replaced {
        pairs.push((sig_param, sig_solved));
    }
    let encoded_query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    Ok(format!("{base}?{encoded_query}"))
}

fn solve_challenges(
    storage_dir: &Path,
    player_js: &str,
    sig_challenge: &str,
    n_challenge: Option<&str>,
) -> Result<HashMap<String, String>> {
    let ejs_dir = storage_dir.join("ejs");
    std::fs::create_dir_all(&ejs_dir).context("failed to create EJS cache directory")?;
    let script_path = ejs_dir.join("solver.js");
    let script = format!(
        "const __airaNodeRequire=module.require.bind(module);\n\
{EJS_LIB}\n\
function require(name){{const result=(lib?.lib ?? lib)[name];if(!result){{throw new Error(`Missing library: ${{name}}`);}}return result;}}\n\
if(typeof structuredClone !== 'function'){{globalThis.structuredClone=function(x){{return JSON.parse(JSON.stringify(x));}};}}\n\
{EJS_CORE}\n\
const fs=__airaNodeRequire('fs');\n\
const data=JSON.parse(fs.readFileSync(process.argv[2],'utf8'));\n\
process.stdout.write(JSON.stringify(jsc.default(data)));\n"
    );
    let need_write = std::fs::read_to_string(&script_path)
        .map(|existing| existing != script)
        .unwrap_or(true);
    if need_write {
        let tmp = ejs_dir.join(format!("solver-{}.tmp", std::process::id()));
        std::fs::write(&tmp, &script).context("failed to write EJS solver script")?;
        if std::fs::rename(&tmp, &script_path).is_err() {
            let _ = std::fs::copy(&tmp, &script_path);
            let _ = std::fs::remove_file(&tmp);
        }
    }

    let mut requests = vec![json!({"type": "sig", "challenges": [sig_challenge]})];
    if let Some(n) = n_challenge {
        requests.push(json!({"type": "n", "challenges": [n]}));
    }
    let data = json!({
        "type": "player",
        "player": player_js,
        "requests": requests,
        "output_preprocessed": false,
    });
    let id = INPUT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let input_path = ejs_dir.join(format!("input-{}-{id}.json", std::process::id()));
    let input_json = serde_json::to_string(&data)?;
    std::fs::write(&input_path, &input_json)
        .context("failed to write EJS solver input")?;

    match solve_challenges_embedded(&input_json) {
        Ok(parsed) => {
            let _ = std::fs::remove_file(&input_path);
            return parse_ejs_responses(parsed);
        }
        Err(err) => {
            let hit_limit = is_solver_limit_error(&err);
            #[cfg(target_os = "android")]
            {
                let _ = std::fs::remove_file(&input_path);
                return Err(err);
            }
            #[cfg(not(target_os = "android"))]
            {
                if hit_limit {
                    let _ = std::fs::remove_file(&input_path);
                    return Err(err);
                }
                eprintln!("[ejs] embedded solver failed, falling back to Node.js: {err:#}");
            }
        }
    }

    let node = node_path().ok_or_else(|| {
        anyhow!("Node.js runtime not found (required for YouTube signature solving); install Node.js or set AIRA_NODE")
    })?;
    let mut command = Command::new(&node);
    command
        .arg(&script_path)
        .arg(&input_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .with_context(|| format!("failed to run Node.js at {}", node.display()));
    let _ = std::fs::remove_file(&input_path);
    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "EJS solver failed ({}): {}",
            output.status,
            stderr.chars().take(600).collect::<String>()
        ));
    }
    let parsed: Value =
        serde_json::from_slice(&output.stdout).context("invalid JSON from EJS solver")?;
    parse_ejs_responses(parsed)
}

#[cfg(not(target_os = "android"))]
fn alog(_msg: &str) {}

#[cfg(target_os = "android")]
fn alog(msg: &str) {
    use std::ffi::{c_char, c_int, CString};
    unsafe extern "C" { fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int; }
    let Ok(tag) = CString::new("AiraEJS") else { return; };
    let text = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    unsafe { __android_log_write(4, tag.as_ptr(), text.as_ptr()); }
}

fn solve_challenges_embedded(input_json: &str) -> Result<Value> {
    let started = std::time::Instant::now();
    alog(&format!("embedded start input={}b", input_json.len()));
    #[cfg(target_os = "android")]
    if let Some(solver) = PLATFORM_SOLVER.get() {
        let safe_input = input_json.replace("</", "<\\/");
        let html = format!(
            r#"<!doctype html><html><head><meta charset="utf-8"></head><body><script>
window.onerror=function(m,s,l,c,e){{try{{airaBridge.fail(String(m)+" @ "+s+":"+l);}}catch(_){{}} return true;}};
try {{
{EJS_LIB}
function require(name){{const result=(lib?.lib ?? lib)[name];if(!result){{throw new Error(`Missing library: ${{name}}`);}}return result;}}
if(typeof structuredClone !== 'function'){{globalThis.structuredClone=function(x){{return JSON.parse(JSON.stringify(x));}};}}
{EJS_CORE}
var __airaInput = {safe_input};
var __airaOut = JSON.stringify(jsc.default(__airaInput));
airaBridge.done(__airaOut);
}} catch (e) {{ try {{ airaBridge.fail(String(e && e.stack || e)); }} catch (_) {{}} }}
</script></body></html>"#
        );
        alog("calling platform WebView solver");
        let output = solver(&html)?;
        alog(&format!("platform solver done {}ms output={}b", started.elapsed().as_millis(), output.len()));
        return serde_json::from_str(&output).context("invalid JSON from platform EJS solver");
    }
    let script = format!(
        "{EJS_LIB}\n\
function require(name){{const result=(lib?.lib ?? lib)[name];if(!result){{throw new Error(`Missing library: ${{name}}`);}}return result;}}\n\
if(typeof structuredClone !== 'function'){{globalThis.structuredClone=function(x){{return JSON.parse(JSON.stringify(x));}};}}\n\
{EJS_CORE}\n\
globalThis.__airaSolve=function(input){{return JSON.stringify(jsc.default(JSON.parse(input)));}};"
    );
    let rt = rquickjs::Runtime::new().map_err(|e| anyhow!("QuickJS runtime: {e}"))?;
    let deadline = configure_solver_limits(&rt);
    let ctx = rquickjs::Context::full(&rt).map_err(|e| anyhow!("QuickJS context: {e}"))?;
    alog(&format!("runtime ready {}ms", started.elapsed().as_millis()));
    use rquickjs::CatchResultExt;
    let output: String = ctx
        .with(|ctx| -> std::result::Result<String, String> {
            ctx.eval::<(), _>(script.as_bytes()).catch(&ctx).map_err(|e| format!("eval: {e}"))?;
            alog("script eval ok");
            let solver: rquickjs::Function = ctx.globals().get("__airaSolve").catch(&ctx).map_err(|e| format!("global: {e}"))?;
            let result = solver.call((input_json,)).catch(&ctx).map_err(|e| format!("call: {e}"));
            alog("solver call returned");
            result
        })
        .map_err(|e| {
            if Instant::now() >= deadline || e.to_ascii_lowercase().contains("interrupt") {
                anyhow!("embedded EJS solver stopped by safety limit: {e}")
            } else if e.to_ascii_lowercase().contains("memory") || e.to_ascii_lowercase().contains("stack") {
                anyhow!("embedded EJS solver exceeded memory/stack limit: {e}")
            } else {
                anyhow!("embedded EJS solver failed: {e}")
            }
        })?;
    alog(&format!("embedded done {}ms output={}b", started.elapsed().as_millis(), output.len()));
    serde_json::from_str(&output).context("invalid JSON from embedded EJS solver")
}

/// Installs hard resource bounds before any player script runs. The interrupt callback is
/// polled by QuickJS while executing bytecode, so tight loops and deep recursion terminate.
fn configure_solver_limits(rt: &rquickjs::Runtime) -> Instant {
    rt.set_memory_limit(EJS_SOLVER_MEMORY_LIMIT_BYTES);
    rt.set_max_stack_size(EJS_SOLVER_STACK_LIMIT_BYTES);
    let deadline = Instant::now() + EJS_SOLVER_TIME_LIMIT;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    deadline
}

/// Budget failures must not fall back to an unbounded external Node.js process.
fn is_solver_limit_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    text.contains("safety limit")
        || text.contains("memory/stack limit")
        || text.contains("interrupted")
        || text.contains("out of memory")
        || text.contains("stack overflow")
}

fn parse_ejs_responses(parsed: Value) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    if let Some(responses) = parsed.get("responses").and_then(Value::as_array) {
        for response in responses {
            if let Some(map) = response.get("data").and_then(Value::as_object) {
                for (challenge, solved) in map {
                    if let Some(s) = solved.as_str() {
                        out.insert(challenge.clone(), s.to_string());
                    }
                }
            }
        }
    }
    Ok(out)
}

fn node_path() -> Option<&'static Path> {
    NODE_PATH
        .get_or_init(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(node) = std::env::var("AIRA_NODE") {
                let trimmed = node.trim();
                if !trimmed.is_empty() {
                    candidates.push(PathBuf::from(trimmed));
                }
            }
            candidates.push(PathBuf::from("node"));
            #[cfg(windows)]
            {
                if let Ok(pf) = std::env::var("ProgramFiles") {
                    candidates.push(PathBuf::from(pf).join("nodejs").join("node.exe"));
                }
                if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
                    candidates.push(PathBuf::from(pf86).join("nodejs").join("node.exe"));
                }
                if let Ok(local) = std::env::var("LOCALAPPDATA") {
                    candidates.push(
                        PathBuf::from(local)
                            .join("Programs")
                            .join("nodejs")
                            .join("node.exe"),
                    );
                }
            }
            #[cfg(not(windows))]
            {
                candidates.push(PathBuf::from("/usr/bin/node"));
                candidates.push(PathBuf::from("/usr/local/bin/node"));
            }
            for candidate in candidates {
                let mut command = Command::new(&candidate);
                command
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    command.creation_flags(0x0800_0000);
                }
                if command.status().map(|s| s.success()).unwrap_or(false) {
                    return Some(candidate);
                }
            }
            None
        })
        .as_deref()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod solver_limit_tests {
    use super::*;
    use rquickjs::CatchResultExt;

    #[test]
    fn solver_limits_interrupt_runaway_javascript_and_allow_normal_code() {
        let rt = rquickjs::Runtime::new().expect("runtime");
        let deadline = configure_solver_limits(&rt);
        let ctx = rquickjs::Context::full(&rt).expect("context");
        let value: i32 = ctx
            .with(|ctx| ctx.eval("1 + 2"))
            .expect("normal script should evaluate");
        assert_eq!(value, 3);

        let started = Instant::now();
        let result: std::result::Result<(), String> = ctx.with(|ctx| {
            ctx.eval::<(), _>("while (true) {}".as_bytes())
                .catch(&ctx)
                .map_err(|e| e.to_string())
        });
        assert!(result.is_err(), "unbounded script must be interrupted");
        assert!(Instant::now() >= deadline);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "interrupt must take effect near the two-second budget, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn solver_limits_reject_unbounded_heap_allocation() {
        let rt = rquickjs::Runtime::new().expect("runtime");
        configure_solver_limits(&rt);
        let ctx = rquickjs::Context::full(&rt).expect("context");
        let started = Instant::now();
        let result: std::result::Result<(), String> = ctx.with(|ctx| {
            ctx.eval::<(), _>(b"let a=[]; while(true){a.push('x'.repeat(65536));}")
                .catch(&ctx)
                .map_err(|e| e.to_string())
        });
        assert!(result.is_err(), "allocation beyond memory limit must fail");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
