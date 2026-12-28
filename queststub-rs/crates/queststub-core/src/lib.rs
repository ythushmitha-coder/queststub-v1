//! QuestStub core logic (no GUI).
//!
//! All disk, network (WinHTTP), process, and local Discord IPC operations live here.
//! Untrusted game/executable names from the detectable list are strictly validated so
//! nothing is ever written outside `games/<id>/`.

pub mod access;
pub mod gamelist;
pub mod rpc;
pub mod runner;
pub mod updater;
pub mod validation;

use std::fmt;

pub const DETECTABLE_URL: &str = "https://discord.com/api/applications/detectable";
pub const CACHE_TTL_SECS: f64 = 24.0 * 3600.0;
pub const MAX_PATH_LEN: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubError(pub String);

impl StubError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for StubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StubError {}

impl From<std::io::Error> for StubError {
    fn from(err: std::io::Error) -> Self {
        Self(err.to_string())
    }
}

pub use access::{
    check_access, device_id_hash, evaluate_banlist, report_discord_event, watch_access_full,
    watch_access_status, watch_access_step, AccessDenial, AccessStatus, Banlist, BannedEntry,
    UpdatePolicy, DEFAULT_BANLIST_URL,
};
pub use gamelist::{
    download_url_with_progress, fetch_game_icon, find_by_id, is_valid_icon_hash,
    load_cached_games, load_game_file, load_game_list, meta_cache_path, parse_games,
    parse_sha256_manifest, parsed_cache_path, refresh_game_list, search, search_indices,
    sha256_hex, winhttp_post_json, ExeEntry, Game, HttpRequest, HttpResponse, HttpTransport,
    LoadSource, WinHttpTransport,
};
pub use rpc::{probe_discord_user, DiscordRpc, DiscordUser, PipeConnector, StdPipeConnector};
pub use runner::{ProcessHandle, ProcessSpawner, Runner, Session, StdProcessSpawner};
pub use updater::{
    cleanup_old_updater_files, download_and_apply_update, evaluate_update_requirement,
    is_newer_version, load_settings, parse_iso8601_utc, save_settings, AppSettings, UpdateState,
};
pub use validation::{default_exe_name, is_valid_app_id, split_exe_name, stub_target};
