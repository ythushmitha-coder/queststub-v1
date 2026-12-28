use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::access::{parse_semver, UpdatePolicy};
use crate::gamelist::{atomic_write_bytes, download_url_with_progress, parse_sha256_manifest, sha256_hex};
use crate::{HttpRequest, HttpTransport, StubError};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default)]
    pub seen_latest_version: Option<String>,
    #[serde(default)]
    pub seen_latest_at_unix: Option<f64>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_update: true,
            seen_latest_version: None,
            seen_latest_at_unix: None,
        }
    }
}

pub fn load_settings(path: &Path) -> AppSettings {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<AppSettings>(&b).ok())
        .unwrap_or_default()
}

pub fn save_settings(path: &Path, settings: &AppSettings) -> Result<(), StubError> {
    let raw = serde_json::to_vec_pretty(settings).map_err(|e| StubError::new(e.to_string()))?;
    atomic_write_bytes(path, &raw)
}

/// Parse ISO-8601 (`2026-12-28T09:15:00Z`) or SQLite UTC (`2026-12-28 09:15:00`) into Unix epoch seconds.
pub fn parse_iso8601_utc(s: &str) -> Option<f64> {
    let cleaned = s.trim().trim_end_matches('Z');
    let (date_part, time_part) = cleaned
        .split_once('T')
        .or_else(|| cleaned.split_once(' '))?;
    let mut dp = date_part.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    let time_main = time_part.split('.').next().unwrap_or(time_part);
    let mut tp = time_main.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mm: i64 = tp.next()?.parse().ok()?;
    let ss: i64 = tp.next().unwrap_or("0").parse().ok()?;

    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }

    // Howard Hinnant days-from-civil algorithm
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + hh * 3600 + mm * 60 + ss) as f64)
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateState {
    UpToDate,
    Available {
        latest_version: String,
        release_url: String,
        remaining_secs: f64,
    },
    MandatoryAuto {
        latest_version: String,
        release_url: String,
        overdue: bool,
    },
}

pub fn is_newer_version(current_version: &str, latest_version: &str) -> bool {
    parse_semver(current_version) < parse_semver(latest_version)
}

/// Evaluate whether an update is available, optional (within 2 days), or mandatory/automatic.
pub fn evaluate_update_requirement(
    current_version: &str,
    policy: &UpdatePolicy,
    settings: &mut AppSettings,
    settings_path: &Path,
    now_secs: f64,
) -> UpdateState {
    if !is_newer_version(current_version, &policy.latest_version) {
        return UpdateState::UpToDate;
    }

    if settings.seen_latest_version.as_deref() != Some(policy.latest_version.as_str())
        || settings.seen_latest_at_unix.is_none()
    {
        settings.seen_latest_version = Some(policy.latest_version.clone());
        settings.seen_latest_at_unix = Some(now_secs);
        let _ = save_settings(settings_path, settings);
    }

    let released_at = policy
        .latest_released_at
        .as_deref()
        .and_then(parse_iso8601_utc)
        .or(settings.seen_latest_at_unix)
        .unwrap_or(now_secs);

    let age_secs = (now_secs - released_at).max(0.0);
    let deadline_secs = policy.force_after_days.max(0.0) * 86_400.0;
    let overdue = age_secs >= deadline_secs;

    if settings.auto_update || overdue {
        UpdateState::MandatoryAuto {
            latest_version: policy.latest_version.clone(),
            release_url: policy.release_url.clone(),
            overdue,
        }
    } else {
        UpdateState::Available {
            latest_version: policy.latest_version.clone(),
            release_url: policy.release_url.clone(),
            remaining_secs: (deadline_secs - age_secs).max(0.0),
        }
    }
}

pub fn cleanup_old_updater_files(app_dir: &Path) {
    for name in ["QuestStub.exe.old", "QuestStub.exe.new", "stub.exe.new", "stub.exe.old"] {
        let p = app_dir.join(name);
        if p.exists() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Download `checksums.sha256`, `QuestStub.exe`, and `stub.exe`, verify SHA-256, and stage replacement.
/// Stops cleanly before spawning the new `QuestStub.exe`; caller should stop running stubs first and exit after calling.
pub fn download_and_apply_update(
    app_dir: &Path,
    release_base: &str,
    transport: &dyn HttpTransport,
) -> Result<std::path::PathBuf, StubError> {
    let base = release_base.trim_end_matches('/');
    let manifest_url = format!("{base}/checksums.sha256");
    let manifest_resp = transport.get(&HttpRequest {
        url: manifest_url,
        if_none_match: None,
        if_modified_since: None,
        connect_timeout_ms: 8_000,
        read_timeout_ms: 20_000,
    })?;
    if manifest_resp.status != 200 {
        return Err(StubError::new(format!(
            "Failed to download checksums.sha256 (HTTP {}).",
            manifest_resp.status
        )));
    }
    let manifest_text = std::str::from_utf8(&manifest_resp.body)
        .map_err(|_| StubError::new("checksums.sha256 is not valid UTF-8"))?;
    let expected = parse_sha256_manifest(manifest_text);
    let app_sha = expected
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("QuestStub.exe"))
        .map(|(_, h)| h.as_str())
        .ok_or_else(|| StubError::new("QuestStub.exe missing from checksums.sha256"))?;
    let stub_sha = expected
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("stub.exe"))
        .map(|(_, h)| h.as_str())
        .ok_or_else(|| StubError::new("stub.exe missing from checksums.sha256"))?;

    let app_new = app_dir.join("QuestStub.exe.new");
    let stub_new = app_dir.join("stub.exe.new");
    let app_cur = app_dir.join("QuestStub.exe");
    let app_old = app_dir.join("QuestStub.exe.old");
    let stub_cur = app_dir.join("stub.exe");
    let stub_old = app_dir.join("stub.exe.old");

    let (app_status, app_bytes) = download_url_with_progress(&format!("{base}/QuestStub.exe"), |_, _| {})?;
    if app_status != 200 {
        return Err(StubError::new(format!("Failed to download QuestStub.exe (HTTP {app_status}).")));
    }
    if !sha256_hex(&app_bytes).eq_ignore_ascii_case(app_sha) {
        return Err(StubError::new("SHA-256 verification failed for QuestStub.exe"));
    }
    atomic_write_bytes(&app_new, &app_bytes)?;

    let (stub_status, stub_bytes) = download_url_with_progress(&format!("{base}/stub.exe"), |_, _| {})?;
    if stub_status != 200 {
        let _ = fs::remove_file(&app_new);
        return Err(StubError::new(format!("Failed to download stub.exe (HTTP {stub_status}).")));
    }
    if !sha256_hex(&stub_bytes).eq_ignore_ascii_case(stub_sha) {
        let _ = fs::remove_file(&app_new);
        return Err(StubError::new("SHA-256 verification failed for stub.exe"));
    }
    atomic_write_bytes(&stub_new, &stub_bytes)?;

    let _ = fs::remove_file(&stub_old);
    if stub_cur.exists() {
        let _ = fs::rename(&stub_cur, &stub_old);
    }
    if let Err(e) = fs::rename(&stub_new, &stub_cur) {
        let _ = fs::rename(&stub_old, &stub_cur);
        let _ = fs::remove_file(&app_new);
        return Err(StubError::new(format!("Could not replace stub.exe: {e}")));
    }
    let _ = fs::remove_file(&stub_old);

    let _ = fs::remove_file(&app_old);
    if app_cur.exists() {
        fs::rename(&app_cur, &app_old).map_err(|e| {
            let _ = fs::remove_file(&app_new);
            StubError::new(format!("Could not stage running QuestStub.exe: {e}"))
        })?;
    }
    if let Err(e) = fs::rename(&app_new, &app_cur) {
        let _ = fs::rename(&app_old, &app_cur);
        return Err(StubError::new(format!("Could not activate QuestStub.exe: {e}")));
    }

    Ok(app_cur)
}
