use crate::catalog::{NewsArticle, NewsCatalog};
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::Path;

pub const HTTPCACHE_VERSION: u32 = 3;
/// BestHTTP cache index filename.
pub const HTTPCACHE_LIBRARY_FILENAME: &str = "Library";
pub const HTTPCACHE_LIBRARY_BACKUP_FILENAME: &str = "Library.ap_backup";
pub const HTTPCACHE_LOCK_FILENAME: &str = "Library.ap_lock";

/// BestHTTP `HTTPCache` v3 binary index entry (exact layout reverse-engineered from `news_httpcache`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpCacheEntry {
    pub url: String,
    pub field_u64_a: u64,
    pub body_length: i32,
    pub flag0: u8,
    pub timestamps_16: [u8; 16],
    pub mapped_name: u64,
    pub etag: String,
    pub last_modified: String,
    pub meta_32: [u8; 32],
    pub flag1: u8,
    pub trailing_8: [u8; 8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpCacheIndex {
    pub version: u32,
    pub timestamp: i64,
    pub entries: Vec<HttpCacheEntry>,
}

fn read_varint_str(buf: &[u8], pos: &mut usize) -> Result<String> {
    let mut len: u32 = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= buf.len() {
            return Err(PatchError::News("truncated varint string length".into()));
        }
        let b = buf[*pos];
        *pos += 1;
        if shift == 28 && b > 7 {
            return Err(PatchError::News(
                "invalid cache string varint length".into(),
            ));
        }
        len |= ((b & 0x7f) as u32) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
        if shift > 28 {
            return Err(PatchError::News("varint overflow in cache string".into()));
        }
    }
    let len = len as usize;
    if len > 0x10000 || *pos + len > buf.len() {
        return Err(PatchError::News("cache string out of bounds".into()));
    }
    let s = String::from_utf8(buf[*pos..*pos + len].to_vec())
        .map_err(|e| PatchError::News(format!("invalid UTF-8 in cache string: {e}")))?;
    *pos += len;
    Ok(s)
}

fn write_varint_str(out: &mut Vec<u8>, s: &str) {
    let mut n = s.len() as u32;
    while n >= 0x80 {
        out.push(((n & 0x7f) as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out.extend_from_slice(s.as_bytes());
}

impl HttpCacheIndex {
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() > 0x100_0000 {
            return Err(PatchError::News("news cache index is too large".into()));
        }
        if buf.len() < 16 {
            return Err(PatchError::News("truncated news cache header".into()));
        }
        let version = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        if version != HTTPCACHE_VERSION {
            return Err(PatchError::News(format!(
                "unsupported news cache version {version} (expected 3)"
            )));
        }
        let timestamp = i64::from_le_bytes(buf[4..12].try_into().unwrap());
        let count = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
        if count > 100_000 {
            return Err(PatchError::News(format!(
                "excessive news cache entry count {count}"
            )));
        }

        let mut pos = 16usize;
        let mut entries = Vec::with_capacity(count);
        let mut seen_urls = std::collections::HashSet::with_capacity(count);
        let mut seen_mapped = std::collections::HashSet::with_capacity(count);
        for _ in 0..count {
            let url = read_varint_str(buf, &mut pos)?;
            if !seen_urls.insert(url.clone()) {
                return Err(PatchError::News(format!(
                    "duplicate URL in news cache Library: '{url}'"
                )));
            }
            if pos + 37 > buf.len() {
                return Err(PatchError::News("truncated news cache record".into()));
            }
            let field_u64_a = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
            let body_length = i32::from_le_bytes(buf[pos + 8..pos + 12].try_into().unwrap());
            if body_length < 0 {
                return Err(PatchError::News("negative news cache body size".into()));
            }
            let flag0 = buf[pos + 12];
            if flag0 > 1 {
                return Err(PatchError::News("invalid news cache flag0".into()));
            }
            let mut timestamps_16 = [0u8; 16];
            timestamps_16.copy_from_slice(&buf[pos + 13..pos + 29]);
            let mapped_name = u64::from_le_bytes(buf[pos + 29..pos + 37].try_into().unwrap());
            if mapped_name == 0 {
                return Err(PatchError::News(
                    "news cache mapped_name cannot be 0".into(),
                ));
            }
            if !seen_mapped.insert(mapped_name) {
                return Err(PatchError::News(format!(
                    "duplicate mapped_name {mapped_name} in news cache Library"
                )));
            }
            pos += 37;

            let etag = read_varint_str(buf, &mut pos)?;
            let last_modified = read_varint_str(buf, &mut pos)?;
            if pos + 41 > buf.len() {
                return Err(PatchError::News(
                    "truncated news cache trailing fields".into(),
                ));
            }
            let mut meta_32 = [0u8; 32];
            meta_32.copy_from_slice(&buf[pos..pos + 32]);
            let flag1 = buf[pos + 32];
            if flag1 > 1 {
                return Err(PatchError::News("invalid news cache flag1".into()));
            }
            let mut trailing_8 = [0u8; 8];
            trailing_8.copy_from_slice(&buf[pos + 33..pos + 41]);
            pos += 41;

            entries.push(HttpCacheEntry {
                url,
                field_u64_a,
                body_length,
                flag0,
                timestamps_16,
                mapped_name,
                etag,
                last_modified,
                meta_32,
                flag1,
                trailing_8,
            });
        }

        if pos != buf.len() {
            return Err(PatchError::News(
                "unexpected news cache trailing data".into(),
            ));
        }

        Ok(Self {
            version,
            timestamp,
            entries,
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            write_varint_str(&mut out, &e.url);
            out.extend_from_slice(&e.field_u64_a.to_le_bytes());
            out.extend_from_slice(&e.body_length.to_le_bytes());
            out.push(e.flag0);
            out.extend_from_slice(&e.timestamps_16);
            out.extend_from_slice(&e.mapped_name.to_le_bytes());
            write_varint_str(&mut out, &e.etag);
            write_varint_str(&mut out, &e.last_modified);
            out.extend_from_slice(&e.meta_32);
            out.push(e.flag1);
            out.extend_from_slice(&e.trailing_8);
        }
        out
    }

    /// Insert or update an entry with an already exclusively-reserved `mapped_name`, returning
    /// `Some(old_mapped_name)` when replacing an existing URL's slot.
    pub fn upsert_with_mapped_name(
        &mut self,
        url: &str,
        mapped_name: u64,
        body_len: i32,
        etag: &str,
        last_modified: &str,
    ) -> Option<u64> {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.url == url) {
            let old = existing.mapped_name;
            existing.mapped_name = mapped_name;
            existing.body_length = body_len;
            existing.etag = etag.to_string();
            existing.last_modified = last_modified.to_string();
            return Some(old);
        }
        self.entries.push(HttpCacheEntry {
            url: url.to_string(),
            field_u64_a: 0,
            body_length: body_len,
            flag0: 0,
            timestamps_16: [0u8; 16],
            mapped_name,
            etag: etag.to_string(),
            last_modified: last_modified.to_string(),
            meta_32: [0u8; 32],
            flag1: 0,
            trailing_8: [0u8; 8],
        });
        None
    }
}

pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn splice_news_article(raw_html: &[u8], article: &NewsArticle) -> Result<Vec<u8>> {
    if raw_html.len() != article.source_size {
        return Err(PatchError::ChecksumMismatch {
            target: format!("news {} (size)", article.url),
            expected: article.source_size.to_string(),
            actual: raw_html.len().to_string(),
        });
    }
    let actual_sha = sha256_hex(raw_html);
    if actual_sha != article.source_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: article.url.clone(),
            expected: article.source_sha256.clone(),
            actual: actual_sha,
        });
    }

    let mut reps = article.replacements.clone();
    reps.sort_by_key(|r| r.start);

    let mut out = Vec::with_capacity(raw_html.len());
    let mut cursor = 0usize;
    for rep in &reps {
        if rep.start < cursor || rep.end > raw_html.len() || rep.start > rep.end {
            return Err(PatchError::News(format!(
                "invalid or overlapping replacement range {}..{} in {}",
                rep.start, rep.end, article.url
            )));
        }
        let slice = &raw_html[rep.start..rep.end];
        let slice_sha = sha256_hex(slice);
        if slice_sha != rep.sha256 {
            return Err(PatchError::ChecksumMismatch {
                target: format!("news slice {}..{} in {}", rep.start, rep.end, article.url),
                expected: rep.sha256.clone(),
                actual: slice_sha,
            });
        }
        out.extend_from_slice(&raw_html[cursor..rep.start]);
        out.extend_from_slice(html_escape(&rep.en).as_bytes());
        cursor = rep.end;
    }
    out.extend_from_slice(&raw_html[cursor..]);
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewsVerifyReport {
    pub checked: usize,
    pub matched: usize,
    pub failed: Vec<String>,
}

/// Separate reported outcome for optional news caching (never fails an already-committed game patch).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewsApplyOutcome {
    pub attempted: usize,
    pub cached: usize,
    pub failed: Vec<String>,
}

pub fn verify_live_news(catalog: &NewsCatalog, limit: usize) -> NewsVerifyReport {
    let mut checked = 0usize;
    let mut matched = 0usize;
    let mut failed = Vec::new();

    for article in catalog.articles.iter().take(limit) {
        checked += 1;
        match fetch_and_splice_article(article) {
            Ok(_) => matched += 1,
            Err(e) => failed.push(format!("{}: {e}", article.url)),
        }
    }
    NewsVerifyReport {
        checked,
        matched,
        failed,
    }
}

/// A spliced public news article ready to serialize as a BestHTTP `HTTP/1.1 200 OK` cached response.
#[derive(Debug, Clone)]
pub struct PreparedNewsArticle {
    pub url: String,
    pub body: Vec<u8>,
    pub etag: String,
    pub last_modified: String,
}

/// Build the BestHTTP cached HTTP/1.1 response payload:
/// status line, `content-type`, `content-length`, non-empty `etag` / `last-modified` validators,
/// `cache-control: no-cache, max-age=0, must-revalidate`, CRLFCRLF, and UTF-8 HTML body.
pub fn build_cached_http_response(body: &[u8], etag: &str, last_modified: &str) -> Result<Vec<u8>> {
    let etag = etag.trim();
    let last_modified = last_modified.trim();
    if etag.is_empty() && last_modified.is_empty() {
        return Err(PatchError::News(
            "Missing safe public news validators (ETag or Last-Modified required)".into(),
        ));
    }
    if etag.contains('\r')
        || etag.contains('\n')
        || last_modified.contains('\r')
        || last_modified.contains('\n')
    {
        return Err(PatchError::News(
            "Invalid CR/LF characters in HTTP news validators".into(),
        ));
    }

    let mut head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}",
        body.len()
    );
    if !etag.is_empty() {
        head.push_str("\r\netag: ");
        head.push_str(etag);
    }
    if !last_modified.is_empty() {
        head.push_str("\r\nlast-modified: ");
        head.push_str(last_modified);
    }
    head.push_str("\r\ncache-control: no-cache, max-age=0, must-revalidate\r\n\r\n");

    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// Parse and verify a serialized BestHTTP cached HTTP/1.1 response (checking status line,
/// `content-length`, validators, `cache-control` revalidation directives, and body bytes).
pub fn verify_cached_http_response(
    raw: &[u8],
    expected_body: &[u8],
    expected_etag: &str,
    expected_last_modified: &str,
) -> Result<()> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            PatchError::News("Invalid cached news response: missing header terminator".into())
        })?;
    let header_str = std::str::from_utf8(&raw[..split])
        .map_err(|_| PatchError::News("Invalid UTF-8 in cached news response headers".into()))?;
    let body = &raw[split + 4..];

    let mut lines = header_str.split("\r\n");
    let status = lines
        .next()
        .ok_or_else(|| PatchError::News("Missing HTTP status line".into()))?;
    if status != "HTTP/1.1 200 OK" {
        return Err(PatchError::News(format!(
            "Unexpected cached news status line '{status}'"
        )));
    }

    let mut content_length: Option<usize> = None;
    let mut cache_control: Option<String> = None;
    let mut etag = String::new();
    let mut last_modified = String::new();

    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            return Err(PatchError::News(format!(
                "Malformed cached header '{line}'"
            )));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "content-length" => {
                content_length = Some(val.parse::<usize>().map_err(|_| {
                    PatchError::News("Invalid content-length in cached news response".into())
                })?);
            }
            "cache-control" => cache_control = Some(val.to_ascii_lowercase()),
            "etag" => etag = val.to_string(),
            "last-modified" => last_modified = val.to_string(),
            _ => {}
        }
    }

    if content_length != Some(expected_body.len()) || body.len() != expected_body.len() {
        return Err(PatchError::News(
            "News response length readback failed".into(),
        ));
    }
    let cc = cache_control.unwrap_or_default();
    if !cc.contains("no-cache") || !cc.contains("max-age=0") || !cc.contains("must-revalidate") {
        return Err(PatchError::News(
            "News cache must require revalidation and disallow stale responses".into(),
        ));
    }
    if etag != expected_etag.trim() || last_modified != expected_last_modified.trim() {
        return Err(PatchError::News(
            "News cache validator readback mismatch".into(),
        ));
    }
    if body != expected_body {
        return Err(PatchError::News("News cache body readback failed".into()));
    }
    Ok(())
}

pub fn fetch_and_splice_article(article: &NewsArticle) -> Result<PreparedNewsArticle> {
    let agent = crate::channel::build_http_agent()?;
    let resp = agent
        .get(&article.url)
        .call()
        .map_err(|e| PatchError::Network(format!("GET {}: {e}", article.url)))?;
    let etag = resp.header("etag").unwrap_or("").trim().to_string();
    let last_modified = resp
        .header("last-modified")
        .unwrap_or("")
        .trim()
        .to_string();
    let mut raw = Vec::new();
    resp.into_reader()
        .take(4 * 1024 * 1024)
        .read_to_end(&mut raw)?;
    let body = splice_news_article(&raw, article)?;
    Ok(PreparedNewsArticle {
        url: article.url.clone(),
        body,
        etag,
        last_modified,
    })
}

/// Format a BestHTTP `HTTPCache` response filename (uppercase hex).
pub fn http_cache_entry_filename(mapped_name: u64) -> String {
    format!("{mapped_name:X}")
}

/// Check that every entry in `idx` has an `HTTPCache` response file consistent with its record.
/// The index mixes our entries with ones the game cached, so this checks structure only.
fn index_entries_match_disk(user_cache_root: &Path, idx: &HttpCacheIndex) -> bool {
    let cache_dir = user_cache_root.join("HTTPCache");
    idx.entries.iter().all(|entry| {
        fs::read(cache_dir.join(http_cache_entry_filename(entry.mapped_name)))
            .is_ok_and(|raw| cached_response_matches_entry(&raw, entry))
    })
}

/// Structural consistency of any BestHTTP cached response with its index record: an HTTP header
/// block, the recorded body length, and each validator the index records. Unlike
/// `verify_cached_http_response`, it accepts any status, `cache-control`, or `content-length`,
/// since those are the origin server's choice for responses the game cached itself.
fn cached_response_matches_entry(raw: &[u8], entry: &HttpCacheEntry) -> bool {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    if !raw.starts_with(b"HTTP/") || raw.len() - (split + 4) != entry.body_length as usize {
        return false;
    }
    let head = String::from_utf8_lossy(&raw[..split]);
    let validator_matches = |name: &str, expected: &str| {
        let expected = expected.trim();
        expected.is_empty()
            || head
                .split("\r\n")
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .any(|(k, v)| k.trim().eq_ignore_ascii_case(name) && v.trim() == expected)
    };
    validator_matches("etag", &entry.etag)
        && validator_matches("last-modified", &entry.last_modified)
}

/// OS-owned exclusive lock on `<user_cache_root>/Library.ap_lock`, held by both publication and
/// recovery so recovery can never validate `Library` and then delete a `Library.ap_backup` that a
/// concurrent publisher wrote in between. Released by the OS if the holder dies.
pub struct HttpCacheLock {
    _file: fs::File,
}

impl HttpCacheLock {
    pub fn acquire(user_cache_root: &Path) -> Result<Self> {
        fs::create_dir_all(user_cache_root)?;
        let path = user_cache_root.join(HTTPCACHE_LOCK_FILENAME);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock().map_err(|_| {
            PatchError::News(format!(
                "another news cache update is active (lock held on: {})",
                path.display()
            ))
        })?;
        Ok(Self { _file: file })
    }
}

/// Recover a torn, unreadable, or inconsistent `<user_cache_root>/Library` from
/// `<user_cache_root>/Library.ap_backup` (left if a process was killed mid-update of an existing
/// index). Even if a damaged `Library` still parses structurally, any entry whose response file
/// is missing or disagrees with the index's `body_length`/`etag`/`last_modified` triggers
/// recovery from `Library.ap_backup`. Returns `Ok(true)` if recovery was performed.
pub fn recover_http_cache_library(user_cache_root: &Path) -> Result<bool> {
    if !user_cache_root
        .join(HTTPCACHE_LIBRARY_BACKUP_FILENAME)
        .is_file()
    {
        return Ok(false);
    }
    let lock = HttpCacheLock::acquire(user_cache_root)?;
    recover_http_cache_library_locked(user_cache_root, &lock)
}

fn recover_http_cache_library_locked(
    user_cache_root: &Path,
    _lock: &HttpCacheLock,
) -> Result<bool> {
    let library_path = user_cache_root.join(HTTPCACHE_LIBRARY_FILENAME);
    let backup_path = user_cache_root.join(HTTPCACHE_LIBRARY_BACKUP_FILENAME);
    if !backup_path.is_file() {
        return Ok(false);
    }
    if library_path.is_file() {
        if let Ok(bytes) = fs::read(&library_path) {
            if let Ok(parsed_live) = HttpCacheIndex::parse(&bytes) {
                if index_entries_match_disk(user_cache_root, &parsed_live) {
                    let _ = fs::remove_file(&backup_path);
                    return Ok(false);
                }
            }
        }
    }
    let bak_bytes = fs::read(&backup_path)?;
    let parsed = HttpCacheIndex::parse(&bak_bytes)?;
    if !index_entries_match_disk(user_cache_root, &parsed) {
        return Err(PatchError::News(
            "backup Library references missing or inconsistent HTTPCache response files".into(),
        ));
    }
    crate::tx::write_atomic(&library_path, &bak_bytes)?;
    let _ = fs::remove_file(&backup_path);
    Ok(true)
}

/// Write translated news articles atomically as full `HTTP/1.1 200 OK` cached responses into a
/// Unity BestHTTP game cache root:
/// - index file at `<user_cache_root>/Library`
/// - cached response files at `<user_cache_root>/HTTPCache/<MAPPED_NAME_UPPER_HEX>`
///
/// Validates the entire batch (including duplicate URL checks) in memory first, rejects ambiguous
/// existing `Library` records, reserves fresh response slots with `create_new(true)` (skipping
/// any already-occupied filenames without overwriting or deleting pre-existing files), publishes
/// `Library` atomically, verifies full readback, and retires superseded response files only when
/// no entry in the published index references them.
pub fn write_news_to_http_cache(
    user_cache_root: &Path,
    articles: &[PreparedNewsArticle],
) -> Result<usize> {
    write_news_to_http_cache_inner(user_cache_root, articles, || {}, || Ok(()))
}

/// Validate that a news article body length fits in the signed 32-bit `Library` field without
/// truncating or wrapping negative.
pub fn checked_news_body_length(len: usize) -> Result<i32> {
    i32::try_from(len).map_err(|_| {
        PatchError::News(format!(
            "news article body length {len} exceeds i32::MAX ({})",
            i32::MAX
        ))
    })
}

fn write_news_to_http_cache_inner<F, G>(
    user_cache_root: &Path,
    articles: &[PreparedNewsArticle],
    mut before_publish_hook: F,
    mut before_truncate_hook: G,
) -> Result<usize>
where
    F: FnMut(),
    G: FnMut() -> std::io::Result<()>,
{
    use std::collections::HashSet;
    use std::fs::OpenOptions;
    use std::io::Write;

    // 1. Validate uniqueness and build EVERY serialized HTTP/1.1 response in memory before disk I/O.
    let mut batch_urls = HashSet::with_capacity(articles.len());
    let mut built_responses: Vec<(&PreparedNewsArticle, i32, Vec<u8>)> =
        Vec::with_capacity(articles.len());
    for art in articles {
        if !batch_urls.insert(art.url.as_str()) {
            return Err(PatchError::News(format!(
                "duplicate news article URL in batch: '{}'",
                art.url
            )));
        }
        let body_len = checked_news_body_length(art.body.len())?;
        let resp_bytes = build_cached_http_response(&art.body, &art.etag, &art.last_modified)?;
        built_responses.push((art, body_len, resp_bytes));
    }

    let library_path = user_cache_root.join(HTTPCACHE_LIBRARY_FILENAME);
    let backup_lib_path = user_cache_root.join(HTTPCACHE_LIBRARY_BACKUP_FILENAME);
    let cache_dir = user_cache_root.join("HTTPCache");
    fs::create_dir_all(&cache_dir)?;
    let lock = HttpCacheLock::acquire(user_cache_root)?;

    // Heal any torn `Library` left by an interrupted prior write before reading initial state.
    let _ = recover_http_cache_library_locked(user_cache_root, &lock)?;

    let (initial_lib_sha, mut idx) = if library_path.is_file() {
        let bytes = fs::read(&library_path)?;
        let sha = sha256_hex(&bytes);
        (Some(sha), HttpCacheIndex::parse(&bytes)?)
    } else {
        (
            None,
            HttpCacheIndex {
                version: HTTPCACHE_VERSION,
                timestamp: 1,
                entries: Vec::new(),
            },
        )
    };

    // Pre-check resulting entry count against parser limit before creating any files.
    let new_url_count = built_responses
        .iter()
        .filter(|(art, _, _)| !idx.entries.iter().any(|e| e.url == art.url))
        .count();
    if idx.entries.len().saturating_add(new_url_count) > 100_000 {
        return Err(PatchError::News(format!(
            "news cache Library entry limit (100000) exceeded: {}",
            idx.entries.len().saturating_add(new_url_count)
        )));
    }

    // 2. Reserve fresh exclusive response files via `create_new(true)`, skipping any occupied IDs
    // so pre-existing files are NEVER overwritten or deleted during rollback.
    let mut next_candidate = idx
        .entries
        .iter()
        .map(|e| e.mapped_name)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut created_paths = Vec::with_capacity(built_responses.len());
    let mut staged_entries: Vec<(&PreparedNewsArticle, i32, u64)> =
        Vec::with_capacity(built_responses.len());
    let mut superseded_ids: Vec<u64> = Vec::new();

    let cleanup_created = |paths: &[std::path::PathBuf]| {
        for p in paths {
            let _ = fs::remove_file(p);
        }
    };

    for (art, body_len, resp_bytes) in built_responses {
        let mut reserved: Option<(u64, std::path::PathBuf, fs::File)> = None;
        for _ in 0..10_000 {
            let candidate = next_candidate;
            next_candidate = next_candidate.saturating_add(1);
            let entry_path = cache_dir.join(http_cache_entry_filename(candidate));
            if entry_path.exists() {
                continue;
            }
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&entry_path)
            {
                Ok(file) => {
                    reserved = Some((candidate, entry_path, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || entry_path.is_dir() => {
                    continue;
                }
                Err(e) => {
                    cleanup_created(&created_paths);
                    return Err(PatchError::Io(e));
                }
            }
        }
        let Some((mapped, entry_path, mut file)) = reserved else {
            cleanup_created(&created_paths);
            return Err(PatchError::News(
                "could not reserve unused HTTPCache filename after 10000 attempts".into(),
            ));
        };
        created_paths.push(entry_path);
        if let Err(e) = file.write_all(&resp_bytes).and_then(|_| file.sync_all()) {
            drop(file);
            cleanup_created(&created_paths);
            return Err(PatchError::Io(e));
        }
        drop(file);

        if let Some(old_id) = idx.upsert_with_mapped_name(
            &art.url,
            mapped,
            body_len,
            art.etag.trim(),
            art.last_modified.trim(),
        ) {
            superseded_ids.push(old_id);
        }
        staged_entries.push((art, body_len, mapped));
    }

    // 3. Serialize and round-trip validate the candidate `Library` BEFORE staging or publishing!
    let serialized_lib = idx.serialize();
    if let Err(e) = HttpCacheIndex::parse(&serialized_lib) {
        cleanup_created(&created_paths);
        return Err(e);
    }

    // 4. Stage the validated candidate `Library` to a synced temp file FIRST, BEFORE checking and
    // committing against the live `Library`!
    let tmp_lib_path = user_cache_root.join(format!(
        "{HTTPCACHE_LIBRARY_FILENAME}.{}.ap_tmp",
        std::process::id()
    ));
    let write_tmp_res = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_lib_path)
        .and_then(|mut f| {
            f.write_all(&serialized_lib)?;
            f.sync_all()
        });
    if let Err(e) = write_tmp_res {
        let _ = fs::remove_file(&tmp_lib_path);
        cleanup_created(&created_paths);
        return Err(PatchError::Io(e));
    }

    // Test hook runs AFTER the temp index file is created and synced (the exact window where a
    // competing writer could publish a newer `Library`).
    before_publish_hook();

    // 5. Protected compare-and-publish of `<root>/Library` with zero TOCTOU window:
    // - If `Library` was absent initially, use `MoveFileExW(..., MOVEFILE_WRITE_THROUGH)` WITHOUT
    //   `MOVEFILE_REPLACE_EXISTING` (atomic `CREATE_NEW` rename: fails if another writer created
    //   `Library` in the meantime, preserving the competing index).
    // - If `Library` existed initially, open the live `Library` exclusively (`share_mode(0)` on
    //   Windows, blocking all other writers/replacers at the kernel level), verify its SHA-256
    //   through that same handle, and write+sync through the held exclusive handle.
    let publish_res: Result<()> = match &initial_lib_sha {
        None => move_file_no_replace(&tmp_lib_path, &library_path),
        Some(expected_sha) => {
            let mut commit_existing = || -> Result<()> {
                let mut opts = OpenOptions::new();
                opts.read(true).write(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    opts.share_mode(0);
                }
                let mut live = opts.open(&library_path).map_err(|e| {
                    PatchError::News(format!(
                        "news cache Library unavailable or locked during publish: {e}"
                    ))
                })?;
                let mut cur_bytes = Vec::new();
                live.read_to_end(&mut cur_bytes)?;
                let cur_sha = sha256_hex(&cur_bytes);
                if cur_sha != *expected_sha {
                    return Err(PatchError::News(
                        "news cache Library changed concurrently during staging; preserved newer index"
                            .into(),
                    ));
                }
                // Persist a complete synced backup of the verified live `Library` BEFORE mutating
                // it in place so a hard crash mid-write (e.g. between `write_all` and `set_len`)
                // always leaves a complete recoverable index alongside untouched old responses.
                crate::tx::write_atomic(&backup_lib_path, &cur_bytes)?;

                use std::io::Seek;
                let write_res: std::io::Result<()> = (|| {
                    live.seek(std::io::SeekFrom::Start(0))?;
                    live.write_all(&serialized_lib)?;
                    before_truncate_hook()?;
                    live.set_len(serialized_lib.len() as u64)?;
                    live.sync_all()?;
                    Ok(())
                })();
                if let Err(err) = write_res {
                    // Roll back the live handle to verified `cur_bytes` while still holding
                    // `share_mode(0)`; remove `Library.ap_backup` only if rollback succeeds.
                    let rollback_ok = live
                        .seek(std::io::SeekFrom::Start(0))
                        .and_then(|_| live.write_all(&cur_bytes))
                        .and_then(|_| live.set_len(cur_bytes.len() as u64))
                        .and_then(|_| live.sync_all())
                        .is_ok();
                    if rollback_ok {
                        let _ = fs::remove_file(&backup_lib_path);
                    }
                    return Err(PatchError::Io(err));
                }
                let _ = fs::remove_file(&backup_lib_path);
                Ok(())
            };
            let res = commit_existing();
            let _ = fs::remove_file(&tmp_lib_path);
            res
        }
    };
    if let Err(e) = publish_res {
        let _ = fs::remove_file(&tmp_lib_path);
        cleanup_created(&created_paths);
        return Err(e);
    }

    // 6. Full readback verification of both `<root>/Library` and `<root>/HTTPCache/<HEX>`.
    let verified = HttpCacheIndex::parse(&fs::read(&library_path)?)?;
    for (art, body_len, mapped) in &staged_entries {
        let found = verified.entries.iter().find(|e| {
            e.url == art.url
                && e.mapped_name == *mapped
                && e.body_length == *body_len
                && e.etag == art.etag.trim()
                && e.last_modified == art.last_modified.trim()
        });
        if found.is_none() {
            return Err(PatchError::News(format!(
                "News cache index readback failed for '{}'",
                art.url
            )));
        }
        let raw_resp = fs::read(cache_dir.join(http_cache_entry_filename(*mapped)))?;
        verify_cached_http_response(&raw_resp, &art.body, &art.etag, &art.last_modified)?;
    }

    // 7. Retire superseded response files ONLY when the published index no longer references them.
    for old_id in superseded_ids {
        if !verified.entries.iter().any(|e| e.mapped_name == old_id) {
            let _ = fs::remove_file(cache_dir.join(http_cache_entry_filename(old_id)));
        }
    }

    Ok(articles.len())
}

/// Atomically publish `src` to `dst` ONLY if `dst` does not already exist (fails without
/// overwriting a concurrently published `dst`).
fn move_file_no_replace(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(PatchError::News(format!(
                "atomic publish of news cache Library failed (concurrent writer?): {err}"
            )));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::hard_link(src, dst).map_err(|e| {
            PatchError::News(format!(
                "atomic publish of news cache Library failed (concurrent writer?): {e}"
            ))
        })?;
        let _ = fs::remove_file(src);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::NewsReplacement;

    #[test]
    fn test_httpcache_library_and_http11_response_fixture_roundtrip() {
        let raw_html =
            b"<html><body><h1>\xe3\x81\x8a\xe7\x9f\xa5\xe3\x82\x89\xe3\x81\x9b</h1></body></html>";
        let jp = "\u{304a}\u{77e5}\u{3089}\u{305b}";
        let start = 16;
        let end = start + jp.len();
        let article = NewsArticle {
            url: "https://pjs-static.azurpromilia.jp/test/index.html".into(),
            source_sha256: sha256_hex(raw_html),
            source_size: raw_html.len(),
            replacements: vec![NewsReplacement {
                start,
                end,
                sha256: sha256_hex(jp.as_bytes()),
                en: "News & <Updates>".into(),
            }],
        };

        let translated = splice_news_article(raw_html, &article).unwrap();
        assert_eq!(
            String::from_utf8(translated.clone()).unwrap(),
            "<html><body><h1>News &amp; &lt;Updates&gt;</h1></body></html>"
        );

        // Missing validators must be rejected
        assert!(build_cached_http_response(&translated, "", "").is_err());

        // Independent hand-constructed BestHTTP HTTP/1.1 response fixture
        let expected_wire = concat!(
            "HTTP/1.1 200 OK\r\n",
            "content-type: text/html; charset=utf-8\r\n",
            "content-length: 61\r\n",
            "etag: \"abc123\"\r\n",
            "last-modified: Mon, 01 Dec 2026 00:00:00 GMT\r\n",
            "cache-control: no-cache, max-age=0, must-revalidate\r\n",
            "\r\n",
            "<html><body><h1>News &amp; &lt;Updates&gt;</h1></body></html>"
        )
        .as_bytes();

        // Write 10 articles from game-cache root so ID 10 exercises `<root>/Library` and `<root>/HTTPCache/A`!
        let dir = tempfile::tempdir().unwrap();
        let mut batch: Vec<PreparedNewsArticle> = (1..=9)
            .map(|i| PreparedNewsArticle {
                url: format!("https://pjs-static.azurpromilia.jp/test/{i}.html"),
                body: format!("<p>item {i}</p>").into_bytes(),
                etag: format!("\"etag-{i}\""),
                last_modified: String::new(),
            })
            .collect();
        batch.push(PreparedNewsArticle {
            url: article.url.clone(),
            body: translated.clone(),
            etag: "\"abc123\"".into(),
            last_modified: "Mon, 01 Dec 2026 00:00:00 GMT".into(),
        });

        assert_eq!(write_news_to_http_cache(dir.path(), &batch).unwrap(), 10);
        // Index lives at `<root>/Library`, NOT `<root>/HTTPCache/Library`!
        assert!(dir.path().join(HTTPCACHE_LIBRARY_FILENAME).is_file());
        assert!(!dir
            .path()
            .join("HTTPCache")
            .join(HTTPCACHE_LIBRARY_FILENAME)
            .is_file());

        let idx_bytes = fs::read(dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        let parsed = HttpCacheIndex::parse(&idx_bytes).unwrap();
        assert_eq!(parsed.entries.len(), 10);
        let tenth = &parsed.entries[9];
        assert_eq!(tenth.mapped_name, 10);
        assert_eq!(tenth.url, article.url);
        assert_eq!(tenth.body_length, 61);
        assert_eq!(tenth.etag, "\"abc123\"");
        assert_eq!(tenth.last_modified, "Mon, 01 Dec 2026 00:00:00 GMT");

        // ID 10 MUST be stored at `<root>/HTTPCache/A` (uppercase hex), NOT `10`!
        let hex_path = dir.path().join("HTTPCache").join("A");
        assert!(hex_path.is_file());
        assert!(!dir.path().join("HTTPCache").join("10").is_file());
        assert_eq!(fs::read(&hex_path).unwrap(), expected_wire);
    }

    #[test]
    fn test_httpcache_failed_batch_validation_and_io_preserves_live_index() {
        let dir = tempfile::tempdir().unwrap();
        let initial = vec![
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/a.html".into(),
                body: b"OLD".to_vec(),
                etag: "\"v1-a\"".into(),
                last_modified: String::new(),
            },
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/b.html".into(),
                body: b"OLD_B".to_vec(),
                etag: "\"v1-b\"".into(),
                last_modified: String::new(),
            },
        ];
        write_news_to_http_cache(dir.path(), &initial).unwrap();
        let lib_before = fs::read(dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        let file1_before = fs::read(dir.path().join("HTTPCache").join("1")).unwrap();
        let file2_before = fs::read(dir.path().join("HTTPCache").join("2")).unwrap();

        // 1. Validation failure on article #2 (missing validators) must NOT mutate article #1 or Library!
        let bad_validation_batch = vec![
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/a.html".into(),
                body: b"NEW_LONG_BODY".to_vec(),
                etag: "\"v2-a\"".into(),
                last_modified: String::new(),
            },
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/b.html".into(),
                body: b"NEW_B".to_vec(),
                etag: String::new(),
                last_modified: String::new(),
            },
        ];
        assert!(write_news_to_http_cache(dir.path(), &bad_validation_batch).is_err());
        assert_eq!(
            fs::read(dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap(),
            lib_before
        );
        assert_eq!(
            fs::read(dir.path().join("HTTPCache").join("1")).unwrap(),
            file1_before
        );
        assert_eq!(
            fs::read(dir.path().join("HTTPCache").join("2")).unwrap(),
            file2_before
        );

        // 2. Occupied slots (stray regular file at `3` and directory at `4`) MUST be skipped
        // without touching `3`, AND if publishing `Library` fails, rollback removes ONLY files
        // created by the batch while keeping pre-existing `3` intact!
        let stray_path = dir.path().join("HTTPCache").join("3");
        fs::write(&stray_path, b"PREEXISTING_UNRELATED_FILE").unwrap();
        fs::create_dir_all(dir.path().join("HTTPCache").join("4")).unwrap();

        // Successful batch skips `3` and `4`, writes `5` and `6`, and keeps `3` byte-identical!
        let update_batch = vec![
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/a.html".into(),
                body: b"NEW_LONG_BODY".to_vec(),
                etag: "\"v2-a\"".into(),
                last_modified: String::new(),
            },
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/b.html".into(),
                body: b"NEW_B".to_vec(),
                etag: "\"v2-b\"".into(),
                last_modified: String::new(),
            },
        ];
        assert_eq!(
            write_news_to_http_cache(dir.path(), &update_batch).unwrap(),
            2
        );
        assert_eq!(
            fs::read(&stray_path).unwrap(),
            b"PREEXISTING_UNRELATED_FILE"
        );
        assert!(dir.path().join("HTTPCache").join("5").is_file());
        assert!(dir.path().join("HTTPCache").join("6").is_file());
        assert!(!dir.path().join("HTTPCache").join("1").exists());
        assert!(!dir.path().join("HTTPCache").join("2").exists());

        // 3. Duplicate URL in batch must be rejected BEFORE touching disk!
        let lib_v2 = fs::read(dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        let dup_batch = vec![
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/a.html".into(),
                body: b"DUP1".to_vec(),
                etag: "\"dup1\"".into(),
                last_modified: String::new(),
            },
            PreparedNewsArticle {
                url: "https://pjs-static.azurpromilia.jp/test/a.html".into(),
                body: b"DUP2".to_vec(),
                etag: "\"dup2\"".into(),
                last_modified: String::new(),
            },
        ];
        assert!(write_news_to_http_cache(dir.path(), &dup_batch).is_err());
        assert_eq!(
            fs::read(dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap(),
            lib_v2
        );
        assert!(!dir.path().join("HTTPCache").join("7").exists());

        // 4. Duplicate mapped_name in an existing Library must be rejected before writing!
        let corrupt_dir = tempfile::tempdir().unwrap();
        let mut corrupt_idx = HttpCacheIndex {
            version: HTTPCACHE_VERSION,
            timestamp: 1,
            entries: vec![
                HttpCacheEntry {
                    url: "https://pjs-static.azurpromilia.jp/test/x.html".into(),
                    field_u64_a: 0,
                    body_length: 3,
                    flag0: 0,
                    timestamps_16: [0; 16],
                    mapped_name: 1,
                    etag: "\"e1\"".into(),
                    last_modified: String::new(),
                    meta_32: [0; 32],
                    flag1: 0,
                    trailing_8: [0; 8],
                },
                HttpCacheEntry {
                    url: "https://pjs-static.azurpromilia.jp/test/y.html".into(),
                    field_u64_a: 0,
                    body_length: 3,
                    flag0: 0,
                    timestamps_16: [0; 16],
                    mapped_name: 1,
                    etag: "\"e2\"".into(),
                    last_modified: String::new(),
                    meta_32: [0; 32],
                    flag1: 0,
                    trailing_8: [0; 8],
                },
            ],
        };
        fs::create_dir_all(corrupt_dir.path().join("HTTPCache")).unwrap();
        fs::write(
            corrupt_dir.path().join("HTTPCache").join("1"),
            b"SHARED_FILE",
        )
        .unwrap();
        fs::write(
            corrupt_dir.path().join(HTTPCACHE_LIBRARY_FILENAME),
            corrupt_idx.serialize(),
        )
        .unwrap();
        let _ = &mut corrupt_idx;
        assert!(write_news_to_http_cache(corrupt_dir.path(), &initial[..1]).is_err());
        assert_eq!(
            fs::read(corrupt_dir.path().join("HTTPCache").join("1")).unwrap(),
            b"SHARED_FILE"
        );

        // 5. Publish failure (staging temp file blocked by a directory) removes ONLY newly created
        // batch files and leaves pre-existing `1` untouched!
        let fail_pub_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(fail_pub_dir.path().join("HTTPCache")).unwrap();
        let pre = fail_pub_dir.path().join("HTTPCache").join("1");
        fs::write(&pre, b"KEEP_ME").unwrap();
        let tmp_name = format!("Library.{}.ap_tmp", std::process::id());
        fs::create_dir_all(fail_pub_dir.path().join(&tmp_name)).unwrap();
        assert!(write_news_to_http_cache(fail_pub_dir.path(), &initial[..1]).is_err());
        assert_eq!(fs::read(&pre).unwrap(), b"KEEP_ME");
        assert!(!fail_pub_dir.path().join("HTTPCache").join("2").exists());

        // 6. Adding 1 entry to a 100,000-entry Library must fail BEFORE replacing Library!
        let limit_dir = tempfile::tempdir().unwrap();
        let entries_100k: Vec<HttpCacheEntry> = (1u64..=100_000)
            .map(|i| HttpCacheEntry {
                url: format!("https://pjs-static.azurpromilia.jp/l/{i}"),
                field_u64_a: 0,
                body_length: 1,
                flag0: 0,
                timestamps_16: [0; 16],
                mapped_name: i,
                etag: "\"e\"".into(),
                last_modified: String::new(),
                meta_32: [0; 32],
                flag1: 0,
                trailing_8: [0; 8],
            })
            .collect();
        let lib_100k = HttpCacheIndex {
            version: HTTPCACHE_VERSION,
            timestamp: 1,
            entries: entries_100k,
        }
        .serialize();
        let limit_lib_path = limit_dir.path().join(HTTPCACHE_LIBRARY_FILENAME);
        fs::write(&limit_lib_path, &lib_100k).unwrap();
        assert!(write_news_to_http_cache(limit_dir.path(), &initial[..1]).is_err());
        assert_eq!(fs::read(&limit_lib_path).unwrap(), lib_100k);
        assert!(!limit_dir.path().join("HTTPCache").join("186A1").exists());

        // 7. Concurrent writer publishing a newer Library AFTER `Library.ap_tmp` is staged (both
        // when `Library` existed initially AND when `Library` was initially absent!) must abort
        // cleanly, preserve the newer Library byte-for-byte, and delete only the aborted batch's
        // reserved response file + temp file!
        let cas_dir = tempfile::tempdir().unwrap();
        write_news_to_http_cache(cas_dir.path(), &initial[..1]).unwrap();
        let cas_lib_path = cas_dir.path().join(HTTPCACHE_LIBRARY_FILENAME);
        let concurrent_article = PreparedNewsArticle {
            url: "https://pjs-static.azurpromilia.jp/test/concurrent.html".into(),
            body: b"CONCURRENT".to_vec(),
            etag: "\"conc\"".into(),
            last_modified: String::new(),
        };
        let mut newer_lib_snapshot = Vec::new();
        let cas_res = write_news_to_http_cache_inner(
            cas_dir.path(),
            &initial[1..2],
            || {
                // Temp file MUST already exist at this exact hook point!
                assert!(cas_dir.path().join(&tmp_name).is_file());
                // Competing writer publishes a newer valid Library (using an independent temp name)
                let mut ext_idx = HttpCacheIndex::parse(&fs::read(&cas_lib_path).unwrap()).unwrap();
                let ext_resp = build_cached_http_response(
                    &concurrent_article.body,
                    &concurrent_article.etag,
                    "",
                )
                .unwrap();
                fs::write(cas_dir.path().join("HTTPCache").join("F"), &ext_resp).unwrap();
                ext_idx.upsert_with_mapped_name(
                    &concurrent_article.url,
                    0xF,
                    concurrent_article.body.len() as i32,
                    &concurrent_article.etag,
                    "",
                );
                newer_lib_snapshot = ext_idx.serialize();
                crate::tx::write_atomic(&cas_lib_path, &newer_lib_snapshot).unwrap();
            },
            || Ok(()),
        );
        assert!(cas_res.is_err());
        assert_eq!(fs::read(&cas_lib_path).unwrap(), newer_lib_snapshot);
        assert!(!cas_dir.path().join("HTTPCache").join("2").exists());
        assert!(!cas_dir.path().join(&tmp_name).exists());

        // 8. Same race when `Library` did NOT exist initially: MoveFileExW without REPLACE_EXISTING
        // MUST preserve the competing writer's newly created `Library`!
        let cas_new_dir = tempfile::tempdir().unwrap();
        let cas_new_lib = cas_new_dir.path().join(HTTPCACHE_LIBRARY_FILENAME);
        let mut created_lib_snapshot = Vec::new();
        let cas_new_res = write_news_to_http_cache_inner(
            cas_new_dir.path(),
            &initial[..1],
            || {
                assert!(cas_new_dir.path().join(&tmp_name).is_file());
                let mut ext_idx = HttpCacheIndex {
                    version: HTTPCACHE_VERSION,
                    timestamp: 1,
                    entries: vec![],
                };
                ext_idx.upsert_with_mapped_name(
                    &concurrent_article.url,
                    0xF,
                    concurrent_article.body.len() as i32,
                    &concurrent_article.etag,
                    "",
                );
                created_lib_snapshot = ext_idx.serialize();
                fs::write(&cas_new_lib, &created_lib_snapshot).unwrap();
            },
            || Ok(()),
        );
        assert!(cas_new_res.is_err());
        assert_eq!(fs::read(&cas_new_lib).unwrap(), created_lib_snapshot);
        assert!(!cas_new_dir.path().join("HTTPCache").join("1").exists());
        assert!(!cas_new_dir.path().join(&tmp_name).exists());

        // 9. Shorter-ETag update interrupted between `write_all` and `set_len`:
        // (a) Injected I/O error before `set_len` immediately rolls back `Library` cleanly!
        let trunc_dir = tempfile::tempdir().unwrap();
        let long_article = PreparedNewsArticle {
            url: "https://pjs-static.azurpromilia.jp/test/long.html".into(),
            body: b"ORIGINAL_BODY".to_vec(),
            etag: "\"very-long-original-etag-0123456789abcdef\"".into(),
            last_modified: "Mon, 01 Dec 2026 00:00:00 GMT".into(),
        };
        write_news_to_http_cache(trunc_dir.path(), std::slice::from_ref(&long_article)).unwrap();
        let orig_lib_bytes = fs::read(trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        let orig_resp_bytes = fs::read(trunc_dir.path().join("HTTPCache").join("1")).unwrap();

        let short_article = PreparedNewsArticle {
            url: long_article.url.clone(),
            body: b"SHORT".to_vec(),
            etag: "\"s\"".into(),
            last_modified: String::new(),
        };
        let trunc_err = write_news_to_http_cache_inner(
            trunc_dir.path(),
            std::slice::from_ref(&short_article),
            || {},
            || {
                // At this point `Library.ap_backup` MUST exist with the complete pre-write index!
                assert!(trunc_dir
                    .path()
                    .join(HTTPCACHE_LIBRARY_BACKUP_FILENAME)
                    .is_file());
                Err(std::io::Error::other("injected error before set_len"))
            },
        );
        assert!(trunc_err.is_err());
        assert_eq!(
            fs::read(trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap(),
            orig_lib_bytes
        );
        assert_eq!(
            fs::read(trunc_dir.path().join("HTTPCache").join("1")).unwrap(),
            orig_resp_bytes
        );
        assert!(!trunc_dir.path().join("HTTPCache").join("2").exists());
        assert!(!trunc_dir
            .path()
            .join(HTTPCACHE_LIBRARY_BACKUP_FILENAME)
            .exists());

        // (b) Simulated hard kill after `write_all` of shorter index and before `set_len`:
        // `Library` has trailing bytes (unreadable), while `Library.ap_backup` holds the complete
        // pre-crash index; `recover_http_cache_library` restores `Library` and verifies response `1`!
        let mut short_idx = HttpCacheIndex::parse(&orig_lib_bytes).unwrap();
        short_idx.upsert_with_mapped_name(&short_article.url, 2, 5, "\"s\"", "");
        let short_lib_bytes = short_idx.serialize();
        assert!(short_lib_bytes.len() < orig_lib_bytes.len());
        let mut torn_lib = orig_lib_bytes.clone();
        torn_lib[..short_lib_bytes.len()].copy_from_slice(&short_lib_bytes);
        assert!(HttpCacheIndex::parse(&torn_lib).is_err());

        fs::write(
            trunc_dir.path().join(HTTPCACHE_LIBRARY_BACKUP_FILENAME),
            &orig_lib_bytes,
        )
        .unwrap();
        fs::write(trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME), &torn_lib).unwrap();

        assert!(recover_http_cache_library(trunc_dir.path()).unwrap());
        let recovered_lib_bytes =
            fs::read(trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        assert_eq!(recovered_lib_bytes, orig_lib_bytes);
        let recovered_idx = HttpCacheIndex::parse(&recovered_lib_bytes).unwrap();
        assert_eq!(recovered_idx.entries.len(), 1);
        let resp_raw = fs::read(trunc_dir.path().join("HTTPCache").join(
            http_cache_entry_filename(recovered_idx.entries[0].mapped_name),
        ))
        .unwrap();
        verify_cached_http_response(
            &resp_raw,
            &long_article.body,
            &long_article.etag,
            &long_article.last_modified,
        )
        .unwrap();

        // (c) Damaged `Library` that STILL parses structurally (e.g. references missing or
        // mismatched response file `2`) MUST still trigger recovery from `Library.ap_backup`!
        let damaged_parseable = short_idx.serialize();
        assert!(HttpCacheIndex::parse(&damaged_parseable).is_ok());
        fs::write(
            trunc_dir.path().join(HTTPCACHE_LIBRARY_BACKUP_FILENAME),
            &orig_lib_bytes,
        )
        .unwrap();
        fs::write(
            trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME),
            &damaged_parseable,
        )
        .unwrap();
        assert!(recover_http_cache_library(trunc_dir.path()).unwrap());
        assert_eq!(
            fs::read(trunc_dir.path().join(HTTPCACHE_LIBRARY_FILENAME)).unwrap(),
            orig_lib_bytes
        );
    }

    /// Recovery running while a publisher holds `Library.ap_backup` mid-write must not
    /// validate the half-written `Library` or unlink the publisher's backup.
    #[test]
    fn recovery_is_serialized_with_publication_by_the_cache_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backup = root.join(HTTPCACHE_LIBRARY_BACKUP_FILENAME);
        let original = PreparedNewsArticle {
            url: "https://example.test/news/lock".into(),
            body: b"ORIGINAL_LONGER_BODY".to_vec(),
            etag: "\"original-etag\"".into(),
            last_modified: String::new(),
        };
        write_news_to_http_cache(root, std::slice::from_ref(&original)).unwrap();
        let original_lib = fs::read(root.join(HTTPCACHE_LIBRARY_FILENAME)).unwrap();
        let update = PreparedNewsArticle {
            body: b"NEW".to_vec(),
            etag: "\"n\"".into(),
            ..original.clone()
        };

        let mut recovery_during_publish = None;
        write_news_to_http_cache_inner(
            root,
            std::slice::from_ref(&update),
            || {},
            || {
                let backup_before = fs::read(&backup).unwrap();
                assert_eq!(backup_before, original_lib);
                recovery_during_publish = Some(recover_http_cache_library(root));
                assert_eq!(fs::read(&backup).unwrap(), backup_before);
                // A second publisher is excluded too.
                assert!(write_news_to_http_cache(root, std::slice::from_ref(&original)).is_err());
                Ok(())
            },
        )
        .unwrap();
        let err = recovery_during_publish.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("news cache update is active"),
            "{err}"
        );
        assert!(!backup.exists());

        // Once the publisher's lock is released, recovery runs normally.
        let held = HttpCacheLock::acquire(root).unwrap();
        assert!(HttpCacheLock::acquire(root).is_err());
        drop(held);
        fs::write(&backup, &original_lib).unwrap();
        assert!(!recover_http_cache_library(root).unwrap());
        assert!(!backup.exists());
    }

    fn game_entry(url: &str, mapped_name: u64, body: &str, etag: &str) -> HttpCacheEntry {
        HttpCacheEntry {
            url: url.into(),
            field_u64_a: 0,
            body_length: body.len() as i32,
            flag0: 0,
            timestamps_16: [0; 16],
            mapped_name,
            etag: etag.into(),
            last_modified: String::new(),
            meta_32: [0; 32],
            flag1: 0,
            trailing_8: [0; 8],
        }
    }

    /// Responses the game cached itself carry the origin server's headers, not ours. They must not
    /// block recovery after a publisher dies while holding `Library.ap_backup`.
    #[test]
    fn game_cached_entries_survive_interrupted_publish_and_recovery() {
        let ours = PreparedNewsArticle {
            url: "https://example.test/news/ours".into(),
            body: b"ORIGINAL".to_vec(),
            etag: "\"a-long-original-etag-0123456789\"".into(),
            last_modified: String::new(),
        };
        // A shorter index is left torn and restored from backup; a longer one is already complete.
        let shorter = PreparedNewsArticle {
            body: b"NEW".to_vec(),
            etag: "\"n\"".into(),
            ..ours.clone()
        };
        let longer = PreparedNewsArticle {
            url: "https://example.test/news/added".into(),
            ..shorter.clone()
        };
        let game_responses = [
            (
                0x10,
                "public",
                "\"g1\"",
                "HTTP/1.1 200 OK\r\nETag: \"g1\"\r\nContent-Length: 6\r\nCache-Control: public, max-age=3600\r\n\r\npublic",
            ),
            (
                0x11,
                "bare",
                "",
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nbare",
            ),
        ];

        for (update, expect_restored) in [(&shorter, true), (&longer, false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let library = root.join(HTTPCACHE_LIBRARY_FILENAME);
            let backup = root.join(HTTPCACHE_LIBRARY_BACKUP_FILENAME);
            write_news_to_http_cache(root, std::slice::from_ref(&ours)).unwrap();
            let mut idx = HttpCacheIndex::parse(&fs::read(&library).unwrap()).unwrap();
            for (id, body, etag, raw) in game_responses {
                let url = format!("https://example.test/game/{id}");
                idx.entries.push(game_entry(&url, id, body, etag));
                let path = root.join("HTTPCache").join(http_cache_entry_filename(id));
                fs::write(path, raw).unwrap();
            }
            let original_lib = idx.serialize();
            fs::write(&library, &original_lib).unwrap();

            // Unwinding out of the publish skips its rollback, as a killed process would.
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_news_to_http_cache_inner(
                    root,
                    std::slice::from_ref(update),
                    || {},
                    || std::panic::resume_unwind(Box::new("killed")),
                )
            }));
            assert!(killed.is_err());
            assert_eq!(fs::read(&backup).unwrap(), original_lib);

            assert_eq!(recover_http_cache_library(root).unwrap(), expect_restored);
            assert!(!backup.exists());
            if expect_restored {
                assert_eq!(fs::read(&library).unwrap(), original_lib);
            }

            assert_eq!(
                write_news_to_http_cache(root, std::slice::from_ref(update)).unwrap(),
                1
            );
            let published = HttpCacheIndex::parse(&fs::read(&library).unwrap()).unwrap();
            for (i, (id, _, _, raw)) in game_responses.into_iter().enumerate() {
                assert!(published.entries.contains(&idx.entries[i + 1]));
                let path = root.join("HTTPCache").join(http_cache_entry_filename(id));
                assert_eq!(fs::read(path).unwrap(), raw.as_bytes());
            }
        }
    }

    #[test]
    fn cached_response_check_rejects_responses_that_disagree_with_the_index() {
        let mut entry = game_entry("https://example.test/game", 1, "body", "\"e\"");
        entry.last_modified = "Mon, 01 Dec 2026 00:00:00 GMT".into();
        let good =
            "HTTP/1.1 200 OK\r\nETag: \"e\"\r\nLast-Modified: Mon, 01 Dec 2026 00:00:00 GMT\r\n\r\nbody";
        assert!(cached_response_matches_entry(good.as_bytes(), &entry));
        for (from, to) in [
            ("HTTP/", "JUNK/"),
            ("\r\n\r\n", "\r\n"),
            ("body", "bod"),
            ("\"e\"", "\"other\""),
            ("ETag", "X-ETag"),
            ("01 Dec", "02 Dec"),
        ] {
            let bad = good.replace(from, to);
            assert_ne!(bad, good);
            assert!(
                !cached_response_matches_entry(bad.as_bytes(), &entry),
                "accepted after replacing {from:?} with {to:?}"
            );
        }
    }
}
