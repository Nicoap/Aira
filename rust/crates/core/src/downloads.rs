use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};
use reqwest::header::{CONTENT_RANGE, RANGE};

/// Optional cooperative cancellation flag for [`download_to_file_cancellable`].
pub fn is_download_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel
        .map(|flag| flag.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Returns true when an error string produced by the downloader represents cancellation.
pub fn is_cancel_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains("cancelled")
}

/// Aira downloads large remote media in bounded HTTP Range chunks.
///
/// YouTube's googlevideo endpoints reject requests without a finite `Range`
/// header (and reject open-ended ranges such as `bytes=0-`). Requesting
/// bounded chunks keeps downloads reliable while also keeping memory usage
/// flat regardless of file size.
pub const DOWNLOAD_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

impl DownloadProgress {
    pub fn fraction(&self) -> Option<f32> {
        self.total
            .filter(|total| *total > 0)
            .map(|total| (self.downloaded as f32 / total as f32).clamp(0.0, 1.0))
    }
}

/// Parses `Content-Range: bytes <start>-<end>/<total>`.
/// A total of `*` (unknown length) is returned as `None`.
pub fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.trim().split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    if end < start {
        return None;
    }
    Some((start, end, total))
}

/// Downloads `url` to `dest` using finite Range requests and an atomic
/// `.part` -> final rename. `on_progress` is invoked after each chunk.
pub async fn download_to_file<F>(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    on_progress: F,
) -> Result<u64>
where
    F: FnMut(DownloadProgress),
{
    download_to_file_cancellable(client, url, dest, on_progress, None).await
}

/// Same as [`download_to_file`], with an optional cooperative cancel flag. On cancellation
/// the partial `.part` file is removed and an error containing "cancelled" is returned.
pub async fn download_to_file_cancellable<F>(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    mut on_progress: F,
    cancel: Option<&AtomicBool>,
) -> Result<u64>
where
    F: FnMut(DownloadProgress),
{
    if is_download_cancelled(cancel) {
        bail!("download cancelled");
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating download directory {}", parent.display()))?;
    }

    let temp_path = partial_path(dest);
    let _ = fs::remove_file(&temp_path);
    let mut file = File::create(&temp_path)
        .with_context(|| format!("creating {}", temp_path.display()))?;

    let result = download_chunks(client, url, &mut file, &mut on_progress, cancel).await;
    let downloaded = match result {
        Ok(downloaded) => downloaded,
        Err(err) => {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    };

    if downloaded == 0 {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        bail!("download returned no data");
    }

    let flush_result = (|| -> Result<()> {
        file.flush()
            .with_context(|| format!("flushing downloaded file {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing downloaded file {}", temp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = flush_result {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(err).with_context(|| {
            format!("moving {} to {}", temp_path.display(), dest.display())
        });
    }
    Ok(downloaded)
}

fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

async fn download_chunks<F>(
    client: &reqwest::Client,
    url: &str,
    file: &mut File,
    on_progress: &mut F,
    cancel: Option<&AtomicBool>,
) -> Result<u64>
where
    F: FnMut(DownloadProgress),
{
    let mut start = 0u64;
    let mut downloaded = 0u64;
    let mut total: Option<u64> = None;

    loop {
        if is_download_cancelled(cancel) {
            bail!("download cancelled");
        }
        let end = start.saturating_add(DOWNLOAD_CHUNK_BYTES - 1);
        let mut response = client
            .get(url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
            .with_context(|| format!("requesting range {start}-{end}"))?;

        let status = response.status();
        if status.as_u16() == 416 {
            // A 416 is a valid EOF only when resuming a previously written
            // partial file. At the first byte it means the requested range is
            // invalid; and while a known total still has missing bytes it means
            // the server truncated the download.
            if start > 0 && downloaded > 0 {
                if let Some(total) = total {
                    if downloaded < total {
                        bail!(
                            "download truncated: received {downloaded} of {total} bytes (HTTP 416)"
                        );
                    }
                }
                break;
            }
            bail!("download HTTP 416 for range {start}-{end} without existing data");
        }
        if !(status.is_success() || status.as_u16() == 206) {
            bail!("download HTTP error {status} for range {start}-{end}");
        }
        if status.as_u16() == 200 && start > 0 {
            bail!(
                "download server ignored Range request at offset {start} (HTTP 200); refusing to append duplicate data"
            );
        }

        if let Some(value) = response.headers().get(CONTENT_RANGE) {
            let text = value
                .to_str()
                .context("invalid Content-Range header in download response")?;
            let Some((range_start, _range_end, parsed_total)) = parse_content_range(text) else {
                bail!("invalid Content-Range header in download response: {text:?}");
            };
            if range_start != start {
                bail!(
                    "download Content-Range starts at byte {range_start}, but range {start}-{end} was requested"
                );
            }
            total = match (total, parsed_total) {
                (Some(known), Some(parsed)) if known != parsed => {
                    bail!(
                        "download Content-Range total changed from {known} to {parsed}"
                    );
                }
                (Some(known), _) => Some(known),
                (None, parsed) => parsed,
            };
        }

        if status.as_u16() == 200 {
            // Server ignored Range and returned the whole body. Stream it in
            // small pieces so memory stays bounded even for large files.
            if total.is_none() {
                total = response.content_length();
            }
            while let Some(chunk) = response.chunk().await.context("reading download body")? {
                if is_download_cancelled(cancel) {
                    bail!("download cancelled");
                }
                file.write_all(&chunk)
                    .context("writing downloaded data")?;
                downloaded += chunk.len() as u64;
                if let Some(total) = total {
                    if downloaded > total {
                        bail!(
                            "download exceeded expected size: wrote {downloaded} of {total} bytes"
                        );
                    }
                }
                on_progress(DownloadProgress { downloaded, total });
                if is_download_cancelled(cancel) {
                    bail!("download cancelled");
                }
            }
            break;
        }

        let mut received_this_chunk = 0u64;
        while let Some(chunk) = response.chunk().await.context("reading download chunk")? {
            if is_download_cancelled(cancel) {
                bail!("download cancelled");
            }
            file.write_all(&chunk)
                .context("writing downloaded chunk")?;
            let len = chunk.len() as u64;
            received_this_chunk += len;
            downloaded += len;
            if let Some(total) = total {
                if downloaded > total {
                    bail!(
                        "download exceeded expected size: wrote {downloaded} of {total} bytes"
                    );
                }
            }
            on_progress(DownloadProgress { downloaded, total });
            if is_download_cancelled(cancel) {
                bail!("download cancelled");
            }
        }

        if received_this_chunk == 0 {
            break;
        }
        if let Some(total) = total {
            if downloaded >= total {
                break;
            }
        }
        if received_this_chunk < DOWNLOAD_CHUNK_BYTES {
            // A short response means the server has no more data for this
            // range; try the next range only if total still says otherwise.
            if let Some(total) = total {
                if downloaded < total {
                    start = downloaded;
                    continue;
                }
            }
            break;
        }
        start = downloaded;
    }

    if let Some(total) = total {
        if downloaded < total {
            bail!("download incomplete: received {downloaded} of {total} bytes");
        }
    }
    Ok(downloaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parses_known_total() {
        assert_eq!(
            parse_content_range("bytes 0-1048575/37937061"),
            Some((0, 1_048_575, Some(37_937_061)))
        );
    }

    #[test]
    fn parses_unknown_total() {
        assert_eq!(
            parse_content_range("bytes 1024-2047/*"),
            Some((1024, 2047, None))
        );
    }

    #[test]
    fn rejects_invalid_ranges() {
        assert_eq!(parse_content_range("bytes 10-5/100"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn progress_fraction_is_bounded() {
        let p = DownloadProgress {
            downloaded: 50,
            total: Some(200),
        };
        assert_eq!(p.fraction(), Some(0.25));
        assert_eq!(
            DownloadProgress {
                downloaded: 50,
                total: None
            }
            .fraction(),
            None
        );
    }

    struct MockHttp {
        addr: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockHttp {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            use std::thread;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let handler = Arc::new(handler);
            let stop_clone = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let mut buf = Vec::new();
                            let mut temp = [0u8; 1024];
                            loop {
                                use std::io::Read;
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                                match stream.read(&mut temp) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&temp[..n]),
                                }
                            }
                            let request = String::from_utf8_lossy(&buf).to_string();
                            let response = handler(&request);
                            use std::io::Write;
                            let _ = stream.write_all(&response);
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }
    }

    impl Drop for MockHttp {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn response(status: &str, extra_headers: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn temp_download_path(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "aira-downloads-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("track.bin");
        (dir, dest)
    }

    #[tokio::test]
    async fn truncated_range_download_is_rejected_and_part_cleaned() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let server = MockHttp::start(move |request| {
            let index = calls_clone.fetch_add(1, Ordering::SeqCst);
            let lower = request.to_ascii_lowercase();
            if index == 0 {
                assert!(lower.contains("range: bytes=0-4194303"), "{request}");
                response(
                    "206 Partial Content",
                    "Content-Range: bytes 0-3/10\r\n",
                    b"abcd",
                )
            } else {
                assert!(lower.contains("range: bytes=4-4194307"), "{request}");
                response("416 Range Not Satisfiable", "Content-Range: bytes */10\r\n", b"")
            }
        });
        let client = reqwest::Client::new();
        let (dir, dest) = temp_download_path("truncated");
        let error = download_to_file(&client, &server.url("/file"), &dest, |_| {})
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("truncated") || message.contains("incomplete"),
            "{message}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!dest.exists());
        let part = dest.with_file_name("track.bin.part");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn content_range_start_mismatch_is_rejected() {
        let server = MockHttp::start(|_| {
            response(
                "206 Partial Content",
                "Content-Range: bytes 1-4/10\r\n",
                b"abcde",
            )
        });
        let client = reqwest::Client::new();
        let (dir, dest) = temp_download_path("range-start");
        let error = download_to_file(&client, &server.url("/file"), &dest, |_| {})
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Content-Range starts at byte 1"), "{message}");
        assert!(!dest.exists());
        assert!(!dest.with_file_name("track.bin.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn http_416_at_offset_zero_is_an_error() {
        let server = MockHttp::start(|_| {
            response("416 Range Not Satisfiable", "Content-Range: bytes */10\r\n", b"")
        });
        let client = reqwest::Client::new();
        let (dir, dest) = temp_download_path("416-start");
        let error = download_to_file(&client, &server.url("/file"), &dest, |_| {})
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("416") && message.contains("without existing data"), "{message}");
        assert!(!dest.exists());
        assert!(!dest.with_file_name("track.bin.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn full_200_and_unknown_total_206_downloads_succeed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let server = MockHttp::start(move |_| {
            if calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                response("200 OK", "", b"abcdef")
            } else {
                response(
                    "206 Partial Content",
                    "Content-Range: bytes 0-3/*\r\n",
                    b"wxyz",
                )
            }
        });
        let client = reqwest::Client::new();

        let (dir, dest) = temp_download_path("200-ok");
        let mut last_progress = None;
        let downloaded = download_to_file(&client, &server.url("/full"), &dest, |p| {
            last_progress = Some(p);
        })
        .await
        .unwrap();
        assert_eq!(downloaded, 6);
        assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef");
        let last = last_progress.unwrap();
        assert_eq!(last.total, Some(6));
        assert_eq!(last.fraction(), Some(1.0));
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, dest) = temp_download_path("206-unknown");
        let downloaded = download_to_file(&client, &server.url("/unknown"), &dest, |_| {})
            .await
            .unwrap();
        assert_eq!(downloaded, 4);
        assert_eq!(std::fs::read(&dest).unwrap(), b"wxyz");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancellation_cleans_partial_file_and_reports_cancelled() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let server = MockHttp::start(|_| response("200 OK", "", b"abcdef"));
        let client = reqwest::Client::new();
        let (dir, dest) = temp_download_path("cancel");
        let flag = Arc::new(AtomicBool::new(false));
        let flag_for_cb = flag.clone();
        let error = download_to_file_cancellable(
            &client,
            &server.url("/full"),
            &dest,
            |_| {
                flag_for_cb.store(true, Ordering::SeqCst);
            },
            Some(flag.as_ref()),
        )
        .await
        .unwrap_err();
        assert!(is_cancel_error(&format!("{error:#}")), "{error:#}");
        assert!(!dest.exists());
        assert!(!dest.with_file_name("track.bin.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn http_416_after_a_full_unknown_total_chunk_is_eof() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let chunk = vec![b'x'; DOWNLOAD_CHUNK_BYTES as usize];
        let chunk_clone = chunk.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let server = MockHttp::start(move |request| {
            if calls_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                let lower = request.to_ascii_lowercase();
                assert!(lower.contains("range: bytes=0-4194303"), "{request}");
                let range = format!(
                    "Content-Range: bytes 0-{}/{}\r\n",
                    DOWNLOAD_CHUNK_BYTES - 1,
                    "*"
                );
                response("206 Partial Content", &range, &chunk_clone)
            } else {
                let lower = request.to_ascii_lowercase();
                assert!(lower.contains("range: bytes=4194304-"), "{request}");
                response("416 Range Not Satisfiable", "Content-Range: bytes */*\r\n", b"")
            }
        });
        let client = reqwest::Client::new();
        let (dir, dest) = temp_download_path("416-eof");
        let downloaded = download_to_file(&client, &server.url("/file"), &dest, |_| {})
            .await
            .unwrap();
        assert_eq!(downloaded, DOWNLOAD_CHUNK_BYTES);
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), DOWNLOAD_CHUNK_BYTES);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
