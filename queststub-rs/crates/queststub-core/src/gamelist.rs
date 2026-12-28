use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::validation::{is_valid_app_id, split_exe_name};
use crate::{StubError, CACHE_TTL_SECS, DETECTABLE_URL};

pub const PARSED_CACHE_VERSION: u32 = 3;
pub const MAX_PAYLOAD_BYTES: usize = 60_000_000;
pub const CONNECT_TIMEOUT_MS: i32 = 5_000;
pub const READ_TIMEOUT_MS: i32 = 30_000;
pub const MAX_ICON_BYTES: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExeEntry {
    pub name: String,
    pub is_launcher: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub exes: Vec<ExeEntry>,
    #[serde(default)]
    pub icon_hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadSource {
    Cache,
    NotModified,
    Discord,
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
    pub connect_timeout_ms: i32,
    pub read_timeout_ms: i32,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_encoding: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub trait HttpTransport {
    fn get(&self, req: &HttpRequest) -> Result<HttpResponse, StubError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct WinHttpTransport;

impl HttpTransport for WinHttpTransport {
    fn get(&self, req: &HttpRequest) -> Result<HttpResponse, StubError> {
        winhttp_get(req)
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn winhttp_get(req: &HttpRequest) -> Result<HttpResponse, StubError> {
    let is_access_check = req.url.ends_with("banlist.json")
        || req.url.contains("/api/check")
        || req.url.contains("/api/wait");
    let mut hdr_lines = if is_access_check {
        String::from("Accept-Encoding: gzip\r\nCache-Control: no-cache\r\n")
    } else {
        String::from("Accept-Encoding: gzip\r\n")
    };
    if let Some(etag) = &req.if_none_match {
        hdr_lines.push_str(&format!("If-None-Match: {etag}\r\n"));
    }
    if let Some(lm) = &req.if_modified_since {
        hdr_lines.push_str(&format!("If-Modified-Since: {lm}\r\n"));
    }
    winhttp_send(
        "GET",
        &req.url,
        &hdr_lines,
        None,
        req.connect_timeout_ms,
        req.read_timeout_ms,
        is_access_check,
    )
}

/// Perform an HTTPS JSON POST via WinHTTP.
#[cfg(windows)]
pub fn winhttp_post_json(url: &str, json_body: &[u8]) -> Result<HttpResponse, StubError> {
    winhttp_send(
        "POST",
        url,
        "Content-Type: application/json\r\nAccept-Encoding: gzip\r\n",
        Some(json_body),
        CONNECT_TIMEOUT_MS,
        10_000,
        true,
    )
}

#[cfg(not(windows))]
pub fn winhttp_post_json(_url: &str, _json_body: &[u8]) -> Result<HttpResponse, StubError> {
    Err(StubError::new("WinHTTP is only supported on Windows"))
}

#[cfg(windows)]
fn winhttp_send(
    verb: &str,
    url: &str,
    hdr_lines: &str,
    body_opt: Option<&[u8]>,
    connect_timeout_ms: i32,
    read_timeout_ms: i32,
    refresh: bool,
) -> Result<HttpResponse, StubError> {
    use std::ptr;
    use windows_sys::Win32::Networking::WinHttp::*;

    struct HandleGuard(*mut core::ffi::c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let url_w = to_wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszScheme: ptr::null_mut(),
        dwSchemeLength: 0,
        nScheme: 0,
        lpszHostName: host_buf.as_mut_ptr(),
        dwHostNameLength: host_buf.len() as u32,
        nPort: 0,
        lpszUserName: ptr::null_mut(),
        dwUserNameLength: 0,
        lpszPassword: ptr::null_mut(),
        dwPasswordLength: 0,
        lpszUrlPath: path_buf.as_mut_ptr(),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: ptr::null_mut(),
        dwExtraInfoLength: 0,
    };

    let ok = unsafe { WinHttpCrackUrl(url_w.as_ptr(), 0, 0, &mut comps) };
    if ok == 0 {
        return Err(StubError::new(format!(
            "invalid URL (WinHTTP error {})",
            std::io::Error::last_os_error()
        )));
    }
    let host_len = comps.dwHostNameLength as usize;
    let path_len = comps.dwUrlPathLength as usize;
    let mut host_w = host_buf[..host_len].to_vec();
    host_w.push(0);
    let mut path_w = path_buf[..path_len].to_vec();
    if path_w.is_empty() {
        path_w.push(b'/' as u16);
    }
    path_w.push(0);

    let agent_w = to_wide("QuestStub/1.0");
    // WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY = 4 (respects Windows system proxy)
    let session = HandleGuard(unsafe {
        WinHttpOpen(agent_w.as_ptr(), 4, ptr::null(), ptr::null(), 0)
    });
    if session.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpOpen failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    unsafe {
        WinHttpSetTimeouts(
            session.0,
            connect_timeout_ms,
            connect_timeout_ms,
            read_timeout_ms,
            read_timeout_ms,
        );
    }

    let port = if comps.nPort == 0 { 443 } else { comps.nPort };
    let conn = HandleGuard(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) });
    if conn.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpConnect failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let verb_w = to_wide(verb);
    let mut flags = if comps.nScheme == 2 {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
    if refresh {
        flags |= WINHTTP_FLAG_REFRESH;
    }
    let hreq = HandleGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    });
    if hreq.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpOpenRequest failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let hdr_w = to_wide(hdr_lines);
    let (post_ptr, post_len) = match body_opt {
        Some(b) if !b.is_empty() => (b.as_ptr().cast::<core::ffi::c_void>(), b.len() as u32),
        _ => (ptr::null(), 0),
    };

    let sent = unsafe {
        WinHttpSendRequest(
            hreq.0,
            hdr_w.as_ptr(),
            u32::MAX,
            post_ptr,
            post_len,
            post_len,
            0,
        )
    };
    if sent == 0 {
        return Err(StubError::new(format!(
            "WinHttpSendRequest failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let recv = unsafe { WinHttpReceiveResponse(hreq.0, ptr::null_mut()) };
    if recv == 0 {
        return Err(StubError::new(format!(
            "WinHttpReceiveResponse failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let mut status_code: u32 = 0;
    let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
    let q_status = unsafe {
        WinHttpQueryHeaders(
            hreq.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&mut status_code as *mut u32).cast(),
            &mut status_len,
            ptr::null_mut(),
        )
    };
    if q_status == 0 {
        return Err(StubError::new("failed to read HTTP status code"));
    }

    let (content_encoding, etag, last_modified) = unsafe {
        (
            query_header(hreq.0, WINHTTP_QUERY_CONTENT_ENCODING),
            query_header(hreq.0, WINHTTP_QUERY_ETAG),
            query_header(hreq.0, WINHTTP_QUERY_LAST_MODIFIED),
        )
    };

    let mut body = Vec::new();
    if status_code != 304 {
        let mut buf = [0u8; 65_536];
        loop {
            let mut read_n: u32 = 0;
            if unsafe {
                WinHttpReadData(
                    hreq.0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut read_n,
                )
            } == 0
            {
                return Err(StubError::new(format!(
                    "WinHttpReadData failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if read_n == 0 {
                break;
            }
            let n = read_n as usize;
            if body.len() + n > MAX_PAYLOAD_BYTES {
                return Err(StubError::new("response exceeds maximum allowed size"));
            }
            body.extend_from_slice(&buf[..n]);
        }
    }

    Ok(HttpResponse {
        status: status_code as u16,
        body,
        content_encoding,
        etag,
        last_modified,
    })
}

#[cfg(windows)]
unsafe fn query_header(hreq: *mut core::ffi::c_void, query_flag: u32) -> Option<String> {
    use windows_sys::Win32::Networking::WinHttp::WinHttpQueryHeaders;
    let mut len_bytes: u32 = 0;
    WinHttpQueryHeaders(
        hreq,
        query_flag,
        std::ptr::null(),
        std::ptr::null_mut(),
        &mut len_bytes,
        std::ptr::null_mut(),
    );
    if len_bytes == 0 {
        return None;
    }
    let mut buf = vec![0u16; (len_bytes as usize) / 2 + 1];
    if WinHttpQueryHeaders(
        hreq,
        query_flag,
        std::ptr::null(),
        buf.as_mut_ptr().cast(),
        &mut len_bytes,
        std::ptr::null_mut(),
    ) == 0
    {
        return None;
    }
    let chars = (len_bytes as usize) / 2;
    let s = String::from_utf16_lossy(&buf[..chars.min(buf.len())]);
    let trimmed = s.trim_end_matches('\0').trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

#[cfg(not(windows))]
fn winhttp_get(_req: &HttpRequest) -> Result<HttpResponse, StubError> {
    Err(StubError::new("WinHTTP is only supported on Windows"))
}

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn parsed_cache_path(cache_path: &Path) -> PathBuf {
    let stem = cache_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("gamelist-cache");
    cache_path.with_file_name(format!("{stem}-parsed.json"))
}

pub fn meta_cache_path(cache_path: &Path) -> PathBuf {
    let stem = cache_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("gamelist-cache");
    cache_path.with_file_name(format!("{stem}-meta.json"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheMeta {
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParsedCache {
    v: u32,
    raw_size: u64,
    raw_mtime_ns: u128,
    games: Vec<Game>,
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), StubError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cache");
    let pid = std::process::id();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(".{name}.{pid}.{nonce}.tmp"));
    let write_res = fs::write(&tmp, data);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(StubError::new(format!("failed writing temp file: {e}")));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(StubError::new(format!("failed replacing {}: {e}", path.display())));
    }
    Ok(())
}

fn read_meta(meta_path: &Path) -> CacheMeta {
    fs::read(meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<CacheMeta>(&b).ok())
        .unwrap_or_default()
}

fn write_meta(
    meta_path: &Path,
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at: f64,
) -> Result<(), StubError> {
    let payload = CacheMeta {
        etag,
        last_modified,
        fetched_at: Some(fetched_at),
    };
    let raw = serde_json::to_vec(&payload).map_err(|e| StubError::new(e.to_string()))?;
    atomic_write_bytes(meta_path, &raw)
}

fn write_parsed(parsed_path: &Path, st: &fs::Metadata, games: &[Game]) -> Result<(), StubError> {
    let payload = ParsedCache {
        v: PARSED_CACHE_VERSION,
        raw_size: st.len(),
        raw_mtime_ns: mtime_ns(st),
        games: games.to_vec(),
    };
    let raw = serde_json::to_vec(&payload).map_err(|e| StubError::new(e.to_string()))?;
    atomic_write_bytes(parsed_path, &raw)
}

fn load_parsed_cache(parsed_path: &Path, st: &fs::Metadata) -> Option<Vec<Game>> {
    let raw = fs::read(parsed_path).ok()?;
    let parsed: ParsedCache = serde_json::from_slice(&raw).ok()?;
    if parsed.v != PARSED_CACHE_VERSION
        || parsed.raw_size != st.len()
        || parsed.raw_mtime_ns != mtime_ns(st)
        || parsed.games.is_empty()
    {
        return None;
    }
    Some(parsed.games)
}

/// Parse Discord's detectable-games JSON array into sorted, validated `Game` entries.
pub fn parse_games(raw_json: &[u8], include_no_exe: bool) -> Result<Vec<Game>, StubError> {
    let val: Value =
        serde_json::from_slice(raw_json).map_err(|e| StubError::new(format!("bad JSON: {e}")))?;
    let arr = val
        .as_array()
        .ok_or_else(|| StubError::new("game list is not a JSON array"))?;

    let mut out = Vec::with_capacity(arr.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(arr.len());

    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id_val) = obj.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_valid_app_id(id_val) || seen.contains(id_val) {
            continue;
        }
        let Some(name_val) = obj.get("name").and_then(|v| v.as_str()) else {
            continue;
        };

        let mut exes = Vec::new();
        if let Some(execs) = obj.get("executables").and_then(|v| v.as_array()) {
            for e in execs {
                let Some(eobj) = e.as_object() else {
                    continue;
                };
                if eobj.get("os").and_then(|v| v.as_str()) != Some("win32") {
                    continue;
                }
                let Some(exe_name) = eobj.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                if split_exe_name(exe_name).is_err() {
                    continue;
                }
                let is_launcher = eobj
                    .get("is_launcher")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                exes.push(ExeEntry {
                    name: exe_name.to_string(),
                    is_launcher,
                });
            }
        }

        if exes.is_empty() && !include_no_exe {
            continue;
        }

        let aliases: Vec<String> = obj
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let icon_hash = obj
            .get("icon_hash")
            .and_then(|v| v.as_str())
            .filter(|h| is_valid_icon_hash(h))
            .map(|h| h.to_string());

        seen.insert(id_val.to_string());
        out.push(Game {
            id: id_val.to_string(),
            name: name_val.to_string(),
            aliases,
            exes,
            icon_hash,
        });
    }

    out.sort_by_cached_key(|g| g.name.to_ascii_lowercase());
    Ok(out)
}

pub fn load_game_file(path: &Path, include_no_exe: bool) -> Result<Vec<Game>, StubError> {
    let raw = fs::read(path)?;
    let games = parse_games(&raw, include_no_exe)?;
    if games.is_empty() {
        return Err(StubError::new("no usable games found in that file"));
    }
    Ok(games)
}

pub fn load_cached_games(cache_path: &Path, now_secs: f64) -> Option<(Vec<Game>, f64)> {
    let st = fs::metadata(cache_path).ok()?;
    if !st.is_file() {
        return None;
    }
    let parsed_path = parsed_cache_path(cache_path);
    let games = match load_parsed_cache(&parsed_path, &st) {
        Some(g) => g,
        None => {
            let g = load_game_file(cache_path, true).ok()?;
            let _ = write_parsed(&parsed_path, &st, &g);
            g
        }
    };

    let meta = read_meta(&meta_cache_path(cache_path));
    let file_mtime = mtime_secs(&st);
    let ts = match meta.fetched_at {
        Some(fa) if file_mtime <= fa + 5.0 => fa,
        _ => file_mtime,
    };
    let age = (now_secs - ts).max(0.0);
    Some((games, age))
}

pub(crate) fn decompress_if_gzip(body: &[u8], content_encoding: Option<&str>) -> Result<Vec<u8>, StubError> {
    let is_gz = content_encoding
        .unwrap_or("")
        .split(',')
        .any(|tok| tok.trim().eq_ignore_ascii_case("gzip"))
        || body.starts_with(&[0x1f, 0x8b]);
    if !is_gz {
        return Ok(body.to_vec());
    }
    let mut decoder = GzDecoder::new(body);
    let mut out = Vec::new();
    let mut buf = [0u8; 32_768];
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| StubError::new(format!("gzip decode failed: {e}")))?;
        if n == 0 {
            break;
        }
        if out.len() + n > MAX_PAYLOAD_BYTES {
            return Err(StubError::new("decompressed payload exceeds max size"));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

pub fn refresh_game_list(
    cache_path: &Path,
    url: &str,
    cached: Option<&[Game]>,
    transport: &dyn HttpTransport,
    now_secs: f64,
) -> Result<(Vec<Game>, LoadSource), StubError> {
    let parsed_path = parsed_cache_path(cache_path);
    let meta_path = meta_cache_path(cache_path);

    let mut meta = if cached.is_some() {
        read_meta(&meta_path)
    } else {
        CacheMeta::default()
    };

    if cached.is_some() {
        if let (Ok(st), Some(fa)) = (fs::metadata(cache_path), meta.fetched_at) {
            if mtime_secs(&st) > fa + 5.0 {
                meta = CacheMeta::default();
            }
        }
    }

    let req = HttpRequest {
        url: url.to_string(),
        if_none_match: if cached.is_some() {
            meta.etag.clone()
        } else {
            None
        },
        if_modified_since: if cached.is_some() {
            meta.last_modified.clone()
        } else {
            None
        },
        connect_timeout_ms: CONNECT_TIMEOUT_MS,
        read_timeout_ms: READ_TIMEOUT_MS,
    };

    let resp = transport.get(&req)?;

    if resp.status == 304 {
        if let Some(cached_games) = cached {
            let etag = resp.etag.or(meta.etag);
            let lm = resp.last_modified.or(meta.last_modified);
            let _ = write_meta(&meta_path, etag, lm, now_secs);
            return Ok((cached_games.to_vec(), LoadSource::NotModified));
        }
        return Err(StubError::new("HTTP 304 received without cached data"));
    }

    if !(200..300).contains(&resp.status) {
        return Err(StubError::new(format!("HTTP error {}", resp.status)));
    }

    let raw = decompress_if_gzip(&resp.body, resp.content_encoding.as_deref())?;
    let games = parse_games(&raw, true)?;
    if games.is_empty() {
        return Err(StubError::new("no usable games found in response"));
    }

    atomic_write_bytes(cache_path, &raw)?;
    let st = fs::metadata(cache_path)?;
    write_parsed(&parsed_path, &st, &games)?;
    write_meta(&meta_path, resp.etag, resp.last_modified, now_secs)?;
    Ok((games, LoadSource::Discord))
}

pub fn load_game_list(
    cache_path: &Path,
    url: &str,
    force: bool,
    transport: &dyn HttpTransport,
    now_secs: f64,
) -> Result<(Vec<Game>, LoadSource), StubError> {
    let cached = load_cached_games(cache_path, now_secs);
    if !force {
        if let Some((ref games, age)) = cached {
            if age < CACHE_TTL_SECS {
                return Ok((games.clone(), LoadSource::Cache));
            }
        }
    }

    match refresh_game_list(
        cache_path,
        url,
        cached.as_ref().map(|(g, _)| g.as_slice()),
        transport,
        now_secs,
    ) {
        Ok(res) => Ok(res),
        Err(err) => {
            if let Some((games, _)) = cached {
                Ok((games, LoadSource::Cache))
            } else {
                Err(StubError::new(format!(
                    "Could not download the game list ({err}). Open {url} in a browser, save the page as {}, then press Reload (or use Load file...).",
                    cache_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gamelist-cache.json")
                )))
            }
        }
    }
}

pub fn search_indices(games: &[Game], query: &str, limit: usize) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return (0..games.len().min(limit)).collect();
    }
    if q.bytes().all(|b| b.is_ascii_digit()) {
        return games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.id.starts_with(&q))
            .map(|(i, _)| i)
            .take(limit)
            .collect();
    }

    let mut hits: Vec<(usize, bool, String)> = games
        .iter()
        .enumerate()
        .filter(|(_, g)| {
            g.name.to_ascii_lowercase().contains(&q)
                || g.aliases
                    .iter()
                    .any(|a| a.to_ascii_lowercase().contains(&q))
        })
        .map(|(i, g)| {
            let lower = g.name.to_ascii_lowercase();
            (i, !lower.starts_with(&q), lower)
        })
        .collect();
    hits.sort_by(|a, b| (a.1, &a.2).cmp(&(b.1, &b.2)));
    hits.truncate(limit);
    hits.into_iter().map(|(i, _, _)| i).collect()
}

pub fn search<'a>(games: &'a [Game], query: &str, limit: usize) -> Vec<&'a Game> {
    search_indices(games, query, limit)
        .into_iter()
        .map(|i| &games[i])
        .collect()
}

pub fn find_by_id<'a>(games: &'a [Game], app_id: &str) -> Option<&'a Game> {
    let id = app_id.trim();
    games.iter().find(|g| g.id == id)
}

pub fn default_url() -> &'static str {
    DETECTABLE_URL
}

pub fn is_valid_icon_hash(hash: &str) -> bool {
    (8..=64).contains(&hash.len())
        && hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Compute lowercase hex SHA-256 digest (pure Rust, FIPS 180-4).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// Parse standard `sha256sum` lines (`<64-hex>  <filename>`) into `(filename, lowercase_hex)`.
pub fn parse_sha256_manifest(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            let fname = file.trim_start_matches('*');
            let base = fname.rsplit(['/', '\\']).next().unwrap_or(fname);
            out.push((base.to_string(), hash.to_ascii_lowercase()));
        }
    }
    out
}

/// Download a binary/text asset over WinHTTP, following redirects and reporting `(downloaded, total)`.
#[cfg(windows)]
pub fn download_url_with_progress(
    url: &str,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(u16, Vec<u8>), StubError> {
    use std::ptr;
    use windows_sys::Win32::Networking::WinHttp::*;

    struct HandleGuard(*mut core::ffi::c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let url_w = to_wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszScheme: ptr::null_mut(),
        dwSchemeLength: 0,
        nScheme: 0,
        lpszHostName: host_buf.as_mut_ptr(),
        dwHostNameLength: host_buf.len() as u32,
        nPort: 0,
        lpszUserName: ptr::null_mut(),
        dwUserNameLength: 0,
        lpszPassword: ptr::null_mut(),
        dwPasswordLength: 0,
        lpszUrlPath: path_buf.as_mut_ptr(),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: ptr::null_mut(),
        dwExtraInfoLength: 0,
    };

    if unsafe { WinHttpCrackUrl(url_w.as_ptr(), 0, 0, &mut comps) } == 0 {
        return Err(StubError::new(format!(
            "invalid URL (WinHTTP error {})",
            std::io::Error::last_os_error()
        )));
    }
    let host_len = comps.dwHostNameLength as usize;
    let path_len = comps.dwUrlPathLength as usize;
    let mut host_w = host_buf[..host_len].to_vec();
    host_w.push(0);
    let mut path_w = path_buf[..path_len].to_vec();
    if path_w.is_empty() {
        path_w.push(b'/' as u16);
    }
    path_w.push(0);

    let agent_w = to_wide("QuestStub-Setup/1.0");
    let session = HandleGuard(unsafe { WinHttpOpen(agent_w.as_ptr(), 4, ptr::null(), ptr::null(), 0) });
    if session.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpOpen failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    unsafe {
        WinHttpSetTimeouts(session.0, 8_000, 8_000, 30_000, 30_000);
    }

    let port = if comps.nPort == 0 {
        if comps.nScheme == 2 { 443 } else { 80 }
    } else {
        comps.nPort
    };
    let conn = HandleGuard(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) });
    if conn.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpConnect failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let verb_w = to_wide("GET");
    let flags = if comps.nScheme == 2 { WINHTTP_FLAG_SECURE } else { 0 };
    let hreq = HandleGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    });
    if hreq.0.is_null() {
        return Err(StubError::new(format!(
            "WinHttpOpenRequest failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    if unsafe { WinHttpSendRequest(hreq.0, ptr::null(), 0, ptr::null(), 0, 0, 0) } == 0 {
        return Err(StubError::new(format!(
            "WinHttpSendRequest failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    if unsafe { WinHttpReceiveResponse(hreq.0, ptr::null_mut()) } == 0 {
        return Err(StubError::new(format!(
            "WinHttpReceiveResponse failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    let mut status_code: u32 = 0;
    let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
    if unsafe {
        WinHttpQueryHeaders(
            hreq.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&mut status_code as *mut u32).cast(),
            &mut status_len,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(StubError::new("failed to read HTTP status code"));
    }

    let total_bytes = unsafe { query_header(hreq.0, WINHTTP_QUERY_CONTENT_LENGTH) }
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0);

    let mut body = Vec::new();
    let mut buf = [0u8; 65_536];
    on_progress(0, total_bytes);
    loop {
        let mut read_n: u32 = 0;
        if unsafe {
            WinHttpReadData(
                hreq.0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read_n,
            )
        } == 0
        {
            return Err(StubError::new(format!(
                "WinHttpReadData failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        if read_n == 0 {
            break;
        }
        let n = read_n as usize;
        if body.len() + n > MAX_PAYLOAD_BYTES {
            return Err(StubError::new("downloaded file exceeds maximum allowed size"));
        }
        body.extend_from_slice(&buf[..n]);
        on_progress(body.len() as u64, total_bytes);
    }

    Ok((status_code as u16, body))
}

#[cfg(not(windows))]
pub fn download_url_with_progress(
    _url: &str,
    _on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(u16, Vec<u8>), StubError> {
    Err(StubError::new("WinHTTP is only supported on Windows"))
}

pub fn fetch_game_icon(
    cache_dir: &Path,
    app_id: &str,
    icon_hash: &str,
    transport: &dyn HttpTransport,
) -> Result<Vec<u8>, StubError> {
    let gid = app_id.trim();
    if !is_valid_app_id(gid) {
        return Err(StubError::new("bad application id"));
    }
    if !is_valid_icon_hash(icon_hash) {
        return Err(StubError::new("bad icon hash"));
    }
    let icons_dir = cache_dir.join("icons");
    let icon_path = icons_dir.join(format!("{gid}_{icon_hash}.png"));
    if let Ok(bytes) = fs::read(&icon_path) {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Ok(bytes);
        }
    }

    let url = format!("https://cdn.discordapp.com/app-icons/{gid}/{icon_hash}.png?size=64");
    let resp = transport.get(&HttpRequest {
        url,
        if_none_match: None,
        if_modified_since: None,
        connect_timeout_ms: CONNECT_TIMEOUT_MS,
        read_timeout_ms: READ_TIMEOUT_MS,
    })?;
    if resp.status != 200 {
        return Err(StubError::new(format!("HTTP {}", resp.status)));
    }
    if resp.body.len() > MAX_ICON_BYTES || !resp.body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(StubError::new("invalid PNG icon response"));
    }
    let _ = atomic_write_bytes(&icon_path, &resp.body);
    Ok(resp.body)
}
