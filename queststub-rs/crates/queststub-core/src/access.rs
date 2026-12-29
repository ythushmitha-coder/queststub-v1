use serde::Deserialize;

use crate::gamelist::{sha256_hex, CONNECT_TIMEOUT_MS};
use crate::{HttpRequest, HttpTransport, StubError};

pub const DEFAULT_BANLIST_URL: &str =
    "https://queststub-admin.yasiruthushmitha.workers.dev/api/check";

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BannedEntry {
    Id(String),
    Detailed {
        id: String,
        #[serde(default)]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct Banlist {
    #[serde(default)]
    pub kill_switch: bool,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub latest_released_at: Option<String>,
    #[serde(default)]
    pub force_update_after_days: Option<f64>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub banned_ids: Vec<BannedEntry>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePolicy {
    pub latest_version: String,
    pub latest_released_at: Option<String>,
    pub force_after_days: f64,
    pub release_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccessStatus {
    pub rev: Option<String>,
    pub result: Result<Option<UpdatePolicy>, AccessDenial>,
}

/// Read Windows MachineGuid from HKLM\SOFTWARE\Microsoft\Cryptography and return a one-way SHA-256 hash.
#[cfg(windows)]
pub fn device_id_hash() -> String {
    use std::ptr;
    use windows_sys::Win32::System::Registry::*;

    let subkey: Vec<u16> = r"SOFTWARE\Microsoft\Cryptography"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let val_name: Vec<u16> = "MachineGuid"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    let mut guid = String::new();
    if rc == 0 {
        let mut buf = [0u16; 128];
        let mut bytes_len = (buf.len() * 2) as u32;
        let mut kind: u32 = 0;
        let q = unsafe {
            RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                ptr::null(),
                &mut kind,
                buf.as_mut_ptr().cast(),
                &mut bytes_len,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        if q == 0 && kind == REG_SZ {
            let n = (bytes_len as usize) / 2;
            let s = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
            guid = s.trim_end_matches('\0').trim().to_ascii_lowercase();
        }
    }

    if guid.is_empty() {
        let user = std::env::var("USERNAME").unwrap_or_default();
        let comp = std::env::var("COMPUTERNAME").unwrap_or_default();
        guid = format!("{comp}:{user}");
    }
    sha256_hex(format!("queststub-device:{guid}").as_bytes())
}

#[cfg(not(windows))]
pub fn device_id_hash() -> String {
    let user = std::env::var("USER").unwrap_or_default();
    sha256_hex(format!("queststub-device:{user}").as_bytes())
}

pub(crate) fn parse_semver(v: &str) -> (u64, u64, u64) {
    let mut parts = v.trim().trim_start_matches('v').split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessDenial {
    pub reason: String,
    pub is_banned: bool,
    pub is_transient: bool,
}

fn check_banlist_struct(list: &Banlist, device_id: &str, app_version: &str) -> Result<(), AccessDenial> {
    let default_msg = list
        .message
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Your access to QuestStub has been suspended.");

    if list.kill_switch {
        return Err(AccessDenial {
            reason: default_msg.to_string(),
            is_banned: true,
            is_transient: false,
        });
    }

    if let Some(min_v) = list.min_version.as_deref().filter(|s| !s.trim().is_empty()) {
        if parse_semver(app_version) < parse_semver(min_v) {
            return Err(AccessDenial {
                reason: format!(
                    "QuestStub v{app_version} is no longer supported (minimum required: v{min_v}). Please update."
                ),
                is_banned: false,
                is_transient: false,
            });
        }
    }

    let dev = device_id.trim();
    for entry in &list.banned_ids {
        let (id, reason) = match entry {
            BannedEntry::Id(s) => (s.as_str(), None),
            BannedEntry::Detailed { id, reason } => (id.as_str(), reason.as_deref()),
        };
        if id.trim().eq_ignore_ascii_case(dev) {
            let msg = reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(default_msg);
            return Err(AccessDenial {
                reason: msg.to_string(),
                is_banned: true,
                is_transient: false,
            });
        }
    }

    Ok(())
}

/// Evaluate a parsed banlist against `(device_id, app_version)`.
pub fn evaluate_banlist(
    raw_json: &[u8],
    device_id: &str,
    app_version: &str,
) -> Result<(), StubError> {
    let list: Banlist = serde_json::from_slice(raw_json)
        .map_err(|_| StubError::new("Access verification failed (invalid banlist format)."))?;
    check_banlist_struct(&list, device_id, app_version).map_err(|d| StubError::new(d.reason))
}

fn sanitize_query_val(s: &str, allow_dot: bool) -> String {
    s.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || (allow_dot && *c == '.'))
        .collect()
}

fn build_access_url(
    base_url: &str,
    device_id: &str,
    app_version: &str,
    known_rev: Option<&str>,
) -> (String, i32) {
    if !base_url.contains("/api/check") {
        return (base_url.to_string(), 10_000);
    }
    let clean_id = sanitize_query_val(device_id, false);
    let clean_ver = sanitize_query_val(app_version, true);
    if let Some(rev) = known_rev {
        let wait_base = base_url.replacen("/api/check", "/api/wait", 1);
        let sep = if wait_base.contains('?') { '&' } else { '?' };
        let clean_rev = sanitize_query_val(rev, false);
        return (
            format!("{wait_base}{sep}device_id={clean_id}&version={clean_ver}&rev={clean_rev}"),
            35_000,
        );
    }
    let sep = if base_url.contains('?') { '&' } else { '?' };
    (
        format!("{base_url}{sep}device_id={clean_id}&version={clean_ver}"),
        10_000,
    )
}

fn extract_update_policy(list: &Banlist) -> Option<UpdatePolicy> {
    let latest = list
        .latest_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let released_at = list
        .latest_released_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let force_after_days = list.force_update_after_days.unwrap_or(2.0).max(0.0);
    let release_url = list
        .release_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://github.com/ythushmitha-coder/queststub-v1/releases/latest/download")
        .to_string();
    Some(UpdatePolicy {
        latest_version: latest,
        latest_released_at: released_at,
        force_after_days,
        release_url,
    })
}

/// Run a single fail-closed access check or long-poll watch step, including update policy metadata.
pub fn watch_access_full(
    banlist_url: &str,
    device_id: &str,
    app_version: &str,
    known_rev: Option<&str>,
    transport: &dyn HttpTransport,
) -> AccessStatus {
    let (url, read_timeout_ms) = build_access_url(banlist_url, device_id, app_version, known_rev);
    let fallback_rev = known_rev.map(str::to_string);
    let resp = match transport.get(&HttpRequest {
        url,
        if_none_match: None,
        if_modified_since: None,
        connect_timeout_ms: CONNECT_TIMEOUT_MS,
        read_timeout_ms,
    }) {
        Ok(r) => r,
        Err(e) => {
            return AccessStatus {
                rev: fallback_rev,
                result: Err(AccessDenial {
                    reason: format!("Access check failed (internet connection required): {e}"),
                    is_banned: false,
                    is_transient: true,
                }),
            };
        }
    };

    if resp.status != 200 {
        let transient = resp.status >= 500 || resp.status == 429;
        return AccessStatus {
            rev: fallback_rev,
            result: Err(AccessDenial {
                reason: format!("Access check failed (server returned HTTP {}).", resp.status),
                is_banned: false,
                is_transient: transient,
            }),
        };
    }

    let decoded = match crate::gamelist::decompress_if_gzip(&resp.body, resp.content_encoding.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            return AccessStatus {
                rev: fallback_rev,
                result: Err(AccessDenial {
                    reason: e.to_string(),
                    is_banned: false,
                    is_transient: true,
                }),
            };
        }
    };

    let list: Banlist = match serde_json::from_slice(&decoded) {
        Ok(l) => l,
        Err(_) => {
            return AccessStatus {
                rev: fallback_rev,
                result: Err(AccessDenial {
                    reason: "Access verification failed (invalid banlist format).".to_string(),
                    is_banned: false,
                    is_transient: true,
                }),
            };
        }
    };

    let next_rev = list.rev.clone().or(fallback_rev);
    let res = check_banlist_struct(&list, device_id, app_version)
        .map(|()| extract_update_policy(&list));
    AccessStatus {
        rev: next_rev,
        result: res,
    }
}

/// Run a single fail-closed access check or long-poll watch step, preserving whether denial is a server ban.
pub fn watch_access_status(
    banlist_url: &str,
    device_id: &str,
    app_version: &str,
    known_rev: Option<&str>,
    transport: &dyn HttpTransport,
) -> (Option<String>, Result<(), AccessDenial>) {
    let st = watch_access_full(banlist_url, device_id, app_version, known_rev, transport);
    (st.rev, st.result.map(|_| ()))
}

/// Run a single fail-closed access check or long-poll watch step.
/// Returns `(updated_rev, access_result)`.
pub fn watch_access_step(
    banlist_url: &str,
    device_id: &str,
    app_version: &str,
    known_rev: Option<&str>,
    transport: &dyn HttpTransport,
) -> (Option<String>, Result<(), StubError>) {
    let st = watch_access_full(banlist_url, device_id, app_version, known_rev, transport);
    (st.rev, st.result.map(|_| ()).map_err(|d| StubError::new(d.reason)))
}

/// Report a verified Discord RPC profile and active game run to the admin verification endpoint.
/// Returns `Ok(true)` if the server reports the device is banned.
pub fn report_discord_event(
    banlist_url: &str,
    device_id: &str,
    app_version: &str,
    user: &crate::rpc::DiscordUser,
    game_id: &str,
    game_name: &str,
    source: &str,
) -> Result<bool, StubError> {
    if !banlist_url.contains("/api/check") {
        return Ok(false);
    }
    let url = banlist_url
        .split('?')
        .next()
        .unwrap_or(banlist_url)
        .replacen("/api/check", "/api/discord-report", 1);
    let body = serde_json::to_vec(&serde_json::json!({
        "device_id": device_id,
        "version": app_version,
        "discord_id": user.id,
        "discord_username": user.username,
        "discord_global_name": user.global_name,
        "game_id": game_id,
        "game_name": game_name,
        "source": source,
    }))
    .map_err(|e| StubError::new(e.to_string()))?;

    let resp = crate::gamelist::winhttp_post_json(&url, &body)?;
    Ok(resp.status == 403)
}

/// Fail-closed remote access check. Rejects if unreachable, invalid JSON, or banned.
pub fn check_access(
    banlist_url: &str,
    device_id: &str,
    app_version: &str,
    transport: &dyn HttpTransport,
) -> Result<(), StubError> {
    watch_access_step(banlist_url, device_id, app_version, None, transport).1
}
