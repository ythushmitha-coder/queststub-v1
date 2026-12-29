#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use queststub_core::gamelist::{now_unix_secs, WinHttpTransport};
use queststub_core::{
    cleanup_old_updater_files, default_exe_name, device_id_hash, download_and_apply_update,
    evaluate_update_requirement, fetch_game_icon, find_by_id, is_valid_app_id,
    load_cached_games, load_game_file, load_settings, probe_discord_user, refresh_game_list,
    report_discord_event, save_settings, search_indices, watch_access_full, AccessDenial,
    AccessStatus, AppSettings, DiscordRpc, DiscordUser, ExeEntry, Game, LoadSource, Runner,
    StdPipeConnector, StdProcessSpawner, UpdatePolicy, UpdateState, CACHE_TTL_SECS,
    DEFAULT_BANLIST_URL, DETECTABLE_URL,
};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, VK_RETURN};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static APP_LOGO_PNG: &[u8] = include_bytes!("../../../../Assets/questlogo.png");

const QUEST_SECONDS: u64 = 15 * 60;
const WM_APP_WORKER: u32 = WM_APP + 1;
const TIMER_TICK: usize = 1;
const LOGO_SIZE: i32 = 64;

const SS_LEFT_STYLE: u32 = 0x0000;
const SS_BITMAP_STYLE: u32 = 0x000E;
const SS_CENTERIMAGE_STYLE: u32 = 0x0200;
const SS_ENDELLIPSIS_STYLE: u32 = 0x4000;

// Dark mode palette (Win32 COLORREF = 0x00BBGGRR)
const CLR_BG: u32 = 0x0022_1F1E; // #1E1F22
const CLR_SURFACE: u32 = 0x0031_2D2B; // #2B2D31
const CLR_HEADER: u32 = 0x0028_2423; // #232428
const CLR_BORDER: u32 = 0x0047_413F; // #3F4147
const CLR_TEXT: u32 = 0x00F5_F3F2; // #F2F3F5
const CLR_MUTED: u32 = 0x00C1_BAB5; // #B5BAC1
const CLR_AMBER: u32 = 0x0032_B2F0; // #F0B232
const CLR_GREEN: u32 = 0x005A_A523; // #23A55A

const IDC_SEARCH: i32 = 101;
const IDC_ID_INPUT: i32 = 102;
const IDC_GO: i32 = 103;
const IDC_RELOAD: i32 = 104;
const IDC_LOAD_FILE: i32 = 105;
const IDC_STATUS: i32 = 106;
const IDC_PROGRESS: i32 = 107;
const IDC_GAME_LIST: i32 = 108;
const IDC_GAME_LOGO: i32 = 127;
const IDC_GAME_NAME: i32 = 109;
const IDC_GAME_ID: i32 = 110;
const IDC_EXE_COMBO: i32 = 111;
const IDC_EXE_NOTE: i32 = 112;
const IDC_START: i32 = 113;
const IDC_RPC: i32 = 114;
const IDC_RPC_STATUS: i32 = 115;
const IDC_HINT: i32 = 116;
const IDC_RUN_LABEL: i32 = 117;
const IDC_RUN_LIST: i32 = 118;
const IDC_STOP_SEL: i32 = 119;
const IDC_STOP_ALL: i32 = 120;
const IDC_CLEANUP: i32 = 121;
const IDC_OPEN_GAMES: i32 = 122;
const IDC_COPY_ID: i32 = 128;
const IDC_LOG: i32 = 123;
const IDC_LBL_SEARCH: i32 = 124;
const IDC_LBL_APPID: i32 = 125;
const IDC_LBL_EXE: i32 = 126;

const IDC_TAB_GAMES: i32 = 140;
const IDC_TAB_SETTINGS: i32 = 141;
const IDC_BANNER_VER: i32 = 142;
const IDC_BTN_UPDATE: i32 = 143;

const IDC_SET_TITLE: i32 = 150;
const IDC_SET_AUTO_CHK: i32 = 151;
const IDC_SET_VER_INFO: i32 = 152;
const IDC_SET_POLICY_NOTE: i32 = 153;
const IDC_SET_CHECK_BTN: i32 = 154;
const IDC_SET_APPLY_BTN: i32 = 155;
const IDC_SET_DISC_TITLE: i32 = 156;
const IDC_SET_DISC_INFO: i32 = 157;
const IDC_SET_COPY_BTN: i32 = 158;

const DEFAULT_RELEASE_DOWNLOAD: &str =
    "https://github.com/ythushmitha-coder/queststub-v1/releases/latest/download";
const RECONNECT_GRACE_SECS: u64 = 60;
const STARTUP_GRACE_SECS: u64 = 15;

#[derive(Clone, PartialEq, Eq)]
enum AccessState {
    Checking,
    Allowed,
    Reconnecting {
        since: std::time::Instant,
        reason: String,
        last_shown_secs: u64,
    },
    Denied(String),
}

enum WorkerMsg {
    Cache {
        games: Vec<Game>,
        age: f64,
        updating: bool,
    },
    Downloading,
    Status(String),
    Updated {
        games: Vec<Game>,
        source: LoadSource,
    },
    RefreshError {
        age: Option<f64>,
        err: String,
    },
    Error(String),
    RpcOk {
        id: String,
        name: String,
        user: Option<DiscordUser>,
    },
    RpcErr(String),
    LogoReady {
        gen: u64,
        png_bytes: Option<Vec<u8>>,
    },
    AccessChecked(AccessStatus),
    UpdateApplied(Result<PathBuf, String>),
    DiscordVerified {
        user: DiscordUser,
        banned: bool,
        game_name: String,
    },
}

enum UiEffect {
    SetText(i32, String),
    SetSearchEmpty,
    SetBusy { busy: bool, show_bar: bool },
    SetGameList(Vec<(String, String, usize)>),
    SelectGameRow(usize),
    SetSelectionUi {
        name: String,
        id_label: String,
        combo_items: Vec<String>,
        note: String,
    },
    SetLogo(Option<Vec<u8>>),
    EnableStart(bool),
    UpdateRpcUi {
        btn_text: String,
        btn_enabled: bool,
        status_text: String,
    },
    InsertRunRow {
        game: String,
        exe: String,
        pid: u32,
        elapsed: String,
    },
    UpdateRunElapsed {
        row: usize,
        elapsed: String,
    },
    RemoveRunRow(usize),
    ClearRunRows,
    SetLogText(String),
    ShowAccessDenied {
        reason: String,
        device_id: String,
    },
    SetActiveTab(bool),
    SetUpdateUi {
        show_btn: bool,
        btn_text: String,
        btn_enabled: bool,
        banner_text: String,
        settings_ver_text: String,
    },
    SetAutoUpdateCheck(bool),
    ShowUpdatePrompt {
        version: String,
        msg: String,
    },
    LaunchAndQuit(PathBuf),
}

struct UiHandles {
    font_regular: isize,
    font_bold: isize,
    bg_brush: isize,
    surface_brush: isize,
    hdr_game: usize,
    hdr_run: usize,
    controls: HashMap<i32, usize>,
}

unsafe impl Send for UiHandles {}
unsafe impl Sync for UiHandles {}

impl UiHandles {
    fn ctrl(&self, id: i32) -> HWND {
        *self.controls.get(&id).expect("missing control") as HWND
    }

    fn layout(&self, w: i32, h: i32) {
        let pad = 10;
        let nav_h = 26;
        let top_h = 26;
        let status_h = 20;
        let log_h = 100;
        let btns_h = 28;
        let run_h = 100;
        let run_lbl_h = 18;

        let right_w = 320;
        let split_gap = 12;
        let left_w = (w - pad * 2 - right_w - split_gap).max(260);
        let right_x = pad + left_w + split_gap;

        // Top nav + update banner
        let mut y = pad;
        move_ctrl(self.ctrl(IDC_TAB_GAMES), pad, y, 80, nav_h);
        move_ctrl(self.ctrl(IDC_TAB_SETTINGS), pad + 86, y, 86, nav_h);
        let upd_w = 138;
        move_ctrl(self.ctrl(IDC_BTN_UPDATE), w - pad - upd_w, y, upd_w, nav_h);
        let banner_x = pad + 184;
        move_ctrl(self.ctrl(IDC_BANNER_VER), banner_x, y + 4, (w - pad - upd_w - 10 - banner_x).max(120), 18);

        y += nav_h + 10;

        // Settings panel layout
        let mut sy = y + 4;
        let sw = (w - pad * 2).max(400);
        move_ctrl(self.ctrl(IDC_SET_TITLE), pad, sy, sw, 26);
        sy += 34;
        move_ctrl(self.ctrl(IDC_SET_AUTO_CHK), pad, sy, sw, 24);
        sy += 32;
        move_ctrl(self.ctrl(IDC_SET_VER_INFO), pad, sy, sw, 22);
        sy += 26;
        move_ctrl(self.ctrl(IDC_SET_POLICY_NOTE), pad, sy, sw, 22);
        sy += 32;
        move_ctrl(self.ctrl(IDC_SET_CHECK_BTN), pad, sy, 140, 28);
        move_ctrl(self.ctrl(IDC_SET_APPLY_BTN), pad + 148, sy, 130, 28);
        sy += 48;
        move_ctrl(self.ctrl(IDC_SET_DISC_TITLE), pad, sy, sw, 26);
        sy += 32;
        move_ctrl(self.ctrl(IDC_SET_DISC_INFO), pad, sy, sw, 68);
        sy += 76;
        move_ctrl(self.ctrl(IDC_SET_COPY_BTN), pad, sy, 140, 28);

        let mut x = pad;
        move_ctrl(self.ctrl(IDC_LBL_SEARCH), x, y + 4, 48, 20);
        x += 50;
        let search_w = 190.min((w - 560).max(110));
        move_ctrl(self.ctrl(IDC_SEARCH), x, y + 1, search_w, 24);
        x += search_w + 12;

        move_ctrl(self.ctrl(IDC_LBL_APPID), x, y + 4, 88, 20);
        x += 90;
        move_ctrl(self.ctrl(IDC_ID_INPUT), x, y + 1, 155, 24);
        x += 161;
        move_ctrl(self.ctrl(IDC_GO), x, y, 42, 26);

        move_ctrl(self.ctrl(IDC_LOAD_FILE), w - pad - 82, y, 82, 26);
        move_ctrl(self.ctrl(IDC_RELOAD), w - pad - 82 - 6 - 86, y, 86, 26);

        y += top_h + 6;

        let bar_w = 150;
        move_ctrl(self.ctrl(IDC_STATUS), pad, y + 2, (w - pad * 2 - bar_w - 8).max(100), status_h);
        move_ctrl(self.ctrl(IDC_PROGRESS), w - pad - bar_w, y + 3, bar_w, 16);

        y += status_h + 6;

        let bottom_used = run_lbl_h + 4 + run_h + 8 + btns_h + 8 + log_h + pad;
        let mid_h = (h - y - bottom_used).max(140);

        let lv = self.ctrl(IDC_GAME_LIST);
        move_ctrl(lv, pad, y, left_w, mid_h);
        unsafe {
            let id_col_w = 165;
            let name_col_w = (left_w - id_col_w - 24).max(120);
            SendMessageW(lv, LVM_SETCOLUMNWIDTH, 0, name_col_w as LPARAM);
            SendMessageW(lv, LVM_SETCOLUMNWIDTH, 1, id_col_w as LPARAM);
        }

        // Right details pane: 64x64 logo preview on left, title + ID on right
        let mut ry = y;
        move_ctrl(self.ctrl(IDC_GAME_LOGO), right_x, ry, LOGO_SIZE, LOGO_SIZE);
        let text_x = right_x + LOGO_SIZE + 12;
        let text_w = (right_w - LOGO_SIZE - 12).max(120);
        move_ctrl(self.ctrl(IDC_GAME_NAME), text_x, ry + 2, text_w, 42);
        move_ctrl(self.ctrl(IDC_GAME_ID), text_x, ry + 46, text_w, 18);
        ry += LOGO_SIZE + 12;

        move_ctrl(self.ctrl(IDC_LBL_EXE), right_x, ry, right_w, 18);
        ry += 20;
        move_ctrl(self.ctrl(IDC_EXE_COMBO), right_x, ry, right_w, 220);
        ry += 28;
        move_ctrl(self.ctrl(IDC_EXE_NOTE), right_x, ry, right_w, 34);
        ry += 38;
        move_ctrl(self.ctrl(IDC_START), right_x, ry, 92, 28);
        move_ctrl(self.ctrl(IDC_RPC), right_x + 100, ry, 100, 28);
        ry += 34;
        move_ctrl(self.ctrl(IDC_RPC_STATUS), right_x, ry, right_w, 20);
        ry += 24;
        move_ctrl(self.ctrl(IDC_HINT), right_x, ry, right_w, 42);

        y += mid_h + 10;

        move_ctrl(self.ctrl(IDC_RUN_LABEL), pad, y, 120, run_lbl_h);
        y += run_lbl_h + 4;
        let run_lv = self.ctrl(IDC_RUN_LIST);
        move_ctrl(run_lv, pad, y, w - pad * 2, run_h);
        unsafe {
            let total = w - pad * 2 - 22;
            let pid_w = 70;
            let time_w = 100;
            let game_w = ((total - pid_w - time_w) * 45 / 100).max(120);
            let exe_w = (total - pid_w - time_w - game_w).max(120);
            SendMessageW(run_lv, LVM_SETCOLUMNWIDTH, 0, game_w as LPARAM);
            SendMessageW(run_lv, LVM_SETCOLUMNWIDTH, 1, exe_w as LPARAM);
            SendMessageW(run_lv, LVM_SETCOLUMNWIDTH, 2, pid_w as LPARAM);
            SendMessageW(run_lv, LVM_SETCOLUMNWIDTH, 3, time_w as LPARAM);
        }

        y += run_h + 8;

        move_ctrl(self.ctrl(IDC_STOP_SEL), pad, y, 104, btns_h);
        move_ctrl(self.ctrl(IDC_STOP_ALL), pad + 110, y, 80, btns_h);
        move_ctrl(self.ctrl(IDC_CLEANUP), pad + 206, y, 152, btns_h);
        move_ctrl(self.ctrl(IDC_OPEN_GAMES), pad + 366, y, 130, btns_h);
        move_ctrl(self.ctrl(IDC_COPY_ID), pad + 504, y, 110, btns_h);

        y += btns_h + 8;

        move_ctrl(self.ctrl(IDC_LOG), pad, y, w - pad * 2, log_h);
    }

    fn show_tab(&self, settings: bool) {
        let game_ids = [
            IDC_LBL_SEARCH,
            IDC_SEARCH,
            IDC_LBL_APPID,
            IDC_ID_INPUT,
            IDC_GO,
            IDC_RELOAD,
            IDC_LOAD_FILE,
            IDC_STATUS,
            IDC_GAME_LIST,
            IDC_GAME_LOGO,
            IDC_GAME_NAME,
            IDC_GAME_ID,
            IDC_LBL_EXE,
            IDC_EXE_COMBO,
            IDC_EXE_NOTE,
            IDC_START,
            IDC_RPC,
            IDC_RPC_STATUS,
            IDC_HINT,
            IDC_RUN_LABEL,
            IDC_RUN_LIST,
            IDC_STOP_SEL,
            IDC_STOP_ALL,
            IDC_CLEANUP,
            IDC_OPEN_GAMES,
            IDC_COPY_ID,
            IDC_LOG,
        ];
        let set_ids = [
            IDC_SET_TITLE,
            IDC_SET_AUTO_CHK,
            IDC_SET_VER_INFO,
            IDC_SET_POLICY_NOTE,
            IDC_SET_CHECK_BTN,
            IDC_SET_APPLY_BTN,
            IDC_SET_DISC_TITLE,
            IDC_SET_DISC_INFO,
            IDC_SET_COPY_BTN,
        ];
        let g_cmd = if settings { SW_HIDE } else { SW_SHOW };
        let s_cmd = if settings { SW_SHOW } else { SW_HIDE };
        unsafe {
            for id in game_ids {
                ShowWindow(self.ctrl(id), g_cmd);
            }
            if settings {
                ShowWindow(self.ctrl(IDC_PROGRESS), SW_HIDE);
            }
            for id in set_ids {
                ShowWindow(self.ctrl(id), s_cmd);
            }
            EnableWindow(self.ctrl(IDC_TAB_GAMES), if settings { 1 } else { 0 });
            EnableWindow(self.ctrl(IDC_TAB_SETTINGS), if settings { 0 } else { 1 });
        }
    }
}

struct AppState {
    hwnd: usize,
    app_dir: PathBuf,
    games_dir: PathBuf,
    cache_file: PathBuf,
    runner: Runner,
    rpc: DiscordRpc,
    games: Vec<Game>,
    shown: Vec<usize>,
    selected: Option<Game>,
    exe_choices: Vec<ExeEntry>,
    run_keys: Vec<String>,
    loading: bool,
    rpc_busy: bool,
    pending_go_id: Option<String>,
    icon_gen: u64,
    device_id: String,
    banlist_url: String,
    access: AccessState,
    access_notified: bool,
    startup_since: std::time::Instant,
    startup_retry_logged: bool,
    access_stop: Arc<AtomicBool>,
    settings_file: PathBuf,
    app_settings: AppSettings,
    latest_policy: Option<UpdatePolicy>,
    update_required_lock: bool,
    update_prompted_ver: Option<String>,
    updating: bool,
    discord_user: Option<DiscordUser>,
    log_text: String,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
}

static UI: OnceLock<UiHandles> = OnceLock::new();
static SUPPRESS_NOTIFY: AtomicBool = AtomicBool::new(false);
static RPC_HANDOFF: Mutex<Option<DiscordRpc>> = Mutex::new(None);
static LOGO_HBITMAP: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
    static ORIG_ID_PROC: RefCell<Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>> = const { RefCell::new(None) };
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..(got as usize).min(buf.len())])
    }
}

fn set_text(hwnd: HWND, text: &str) {
    let w = to_wide(text);
    unsafe {
        SetWindowTextW(hwnd, w.as_ptr());
    }
}

fn fmt_mmss(sec: u64) -> String {
    format!("{:02}:{:02}", sec / 60, sec % 60)
}

fn fmt_elapsed(sec: u64) -> String {
    if sec >= QUEST_SECONDS {
        format!("{}  \u{2714}", fmt_mmss(sec))
    } else {
        fmt_mmss(sec)
    }
}

fn fmt_age(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    if s < 60 {
        "just now".to_string()
    } else if s < 3600 {
        format!("{}m old", s / 60)
    } else if s < 86400 {
        format!("{}h old", s / 3600)
    } else {
        format!("{}d old", s / 86400)
    }
}

fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn fmt_cache_status(count: usize, age: f64, updating: bool) -> String {
    let suffix = if updating { ", updating..." } else { "" };
    format!("{} games (cache, {}{})", fmt_count(count), fmt_age(age), suffix)
}

fn local_hhmmss() -> String {
    unsafe {
        let mut st = std::mem::zeroed::<SYSTEMTIME>();
        GetLocalTime(&mut st);
        format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
    }
}

// ---------------------------------------------------------------------------
// Dark mode Win32 helpers
// ---------------------------------------------------------------------------
unsafe fn enable_dark_app() {
    let dll = to_wide("uxtheme.dll");
    let h = LoadLibraryW(dll.as_ptr());
    if h.is_null() {
        return;
    }
    // SetPreferredAppMode (ordinal 135): 2 = ForceDark
    if let Some(p) = GetProcAddress(h, 135usize as *const u8) {
        let func: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(p);
        func(2);
    }
}

unsafe fn allow_dark_window(hwnd: HWND) {
    let dll = to_wide("uxtheme.dll");
    let h = GetModuleHandleW(dll.as_ptr());
    if !h.is_null() {
        if let Some(p) = GetProcAddress(h, 133usize as *const u8) {
            let func: unsafe extern "system" fn(HWND, BOOL) -> BOOL = std::mem::transmute(p);
            func(hwnd, 1);
        }
    }
}

unsafe fn set_dark_title_bar(hwnd: HWND) {
    let dark: i32 = 1;
    // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 (Win11 / Win10 20H1+), fallback 19
    if DwmSetWindowAttribute(hwnd, 20, (&dark as *const i32).cast(), 4) != 0 {
        let _ = DwmSetWindowAttribute(hwnd, 19, (&dark as *const i32).cast(), 4);
    }
}

unsafe fn set_theme(hwnd: HWND, subapp: &str) {
    let dll = to_wide("uxtheme.dll");
    let h = GetModuleHandleW(dll.as_ptr());
    if h.is_null() {
        return;
    }
    if let Some(p) = GetProcAddress(h, b"SetWindowTheme\0".as_ptr()) {
        let func: unsafe extern "system" fn(HWND, *const u16, *const u16) -> i32 =
            std::mem::transmute(p);
        let s = to_wide(subapp);
        func(hwnd, s.as_ptr(), ptr::null());
    }
}

// ---------------------------------------------------------------------------
// PNG -> 64x64 dark-framed HBITMAP
// ---------------------------------------------------------------------------
fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_len = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_len];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 {
        return None;
    }

    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(data),
        png::ColorType::Rgb => {
            for c in data.chunks_exact(3) {
                rgba.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for c in data.chunks_exact(2) {
                rgba.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in data {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    Some((w, h, rgba))
}

fn build_logo_hbitmap(png_bytes: Option<&[u8]>) -> HBITMAP {
    let size = LOGO_SIZE as usize;
    let bg = (0x2Bu32, 0x2Du32, 0x31u32); // #2B2D31 surface
    let border = (0x3Fu32, 0x41u32, 0x47u32); // #3F4147 border
    let mut bgra = vec![0u8; size * size * 4];

    for y in 0..size {
        for x in 0..size {
            let is_border = x == 0 || y == 0 || x + 1 == size || y + 1 == size;
            let (r, g, b) = if is_border { border } else { bg };
            let off = (y * size + x) * 4;
            bgra[off] = b as u8;
            bgra[off + 1] = g as u8;
            bgra[off + 2] = r as u8;
            bgra[off + 3] = 255;
        }
    }

    if let Some((sw, sh, src)) = png_bytes.and_then(decode_png_rgba) {
        let pad = 4usize;
        let inner = size - pad * 2;
        for dy in 0..inner {
            let sy_f = ((dy as f32) + 0.5) * (sh as f32) / (inner as f32) - 0.5;
            let sy0 = sy_f.floor().clamp(0.0, (sh - 1) as f32) as usize;
            let sy1 = (sy0 + 1).min((sh - 1) as usize);
            let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);

            for dx in 0..inner {
                let sx_f = ((dx as f32) + 0.5) * (sw as f32) / (inner as f32) - 0.5;
                let sx0 = sx_f.floor().clamp(0.0, (sw - 1) as f32) as usize;
                let sx1 = (sx0 + 1).min((sw - 1) as usize);
                let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);

                let sample = |x: usize, y: usize| -> [f32; 4] {
                    let o = (y * (sw as usize) + x) * 4;
                    [
                        src[o] as f32,
                        src[o + 1] as f32,
                        src[o + 2] as f32,
                        src[o + 3] as f32,
                    ]
                };
                let c00 = sample(sx0, sy0);
                let c10 = sample(sx1, sy0);
                let c01 = sample(sx0, sy1);
                let c11 = sample(sx1, sy1);
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let r = c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11;
                let g = c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11;
                let b = c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11;
                let a = (c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11) / 255.0;

                let out_r = (r * a + (bg.0 as f32) * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
                let out_g = (g * a + (bg.1 as f32) * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
                let out_b = (b * a + (bg.2 as f32) * (1.0 - a)).round().clamp(0.0, 255.0) as u8;

                let off = ((dy + pad) * size + (dx + pad)) * 4;
                bgra[off] = out_b;
                bgra[off + 1] = out_g;
                bgra[off + 2] = out_r;
                bgra[off + 3] = 255;
            }
        }
    }

    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = LOGO_SIZE;
        bmi.bmiHeader.biHeight = -LOGO_SIZE; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hdc = GetDC(ptr::null_mut());
        let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        ReleaseDC(ptr::null_mut(), hdc);
        if !hbmp.is_null() && !bits.is_null() {
            ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
        }
        hbmp
    }
}

fn set_logo_bitmap(ctrl: HWND, png_bytes: Option<&[u8]>) {
    let new_bmp = build_logo_hbitmap(png_bytes);
    if new_bmp.is_null() {
        return;
    }
    unsafe {
        SendMessageW(ctrl, STM_SETIMAGE, IMAGE_BITMAP as WPARAM, new_bmp as LPARAM);
        InvalidateRect(ctrl, ptr::null(), 0);
    }
    let old = LOGO_HBITMAP.swap(new_bmp as isize, Ordering::SeqCst);
    if old != 0 {
        unsafe {
            DeleteObject(old as HGDIOBJ);
        }
    }
}

impl AppState {
    fn push_log(&mut self, msg: &str, effects: &mut Vec<UiEffect>) {
        if !self.log_text.is_empty() {
            self.log_text.push_str("\r\n");
        }
        self.log_text.push_str(&format!("{}  {}", local_hhmmss(), msg));
        if self.log_text.len() > 32_000 {
            let cut = self.log_text.len() - 24_000;
            if let Some(pos) = self.log_text[cut..].find("\r\n") {
                self.log_text = self.log_text[cut + pos + 2..].to_string();
            }
        }
        effects.push(UiEffect::SetLogText(self.log_text.clone()));
    }

    fn reload_list(&mut self, force: bool, effects: &mut Vec<UiEffect>) {
        if self.loading {
            return;
        }
        self.loading = true;
        effects.push(UiEffect::SetBusy {
            busy: true,
            show_bar: false,
        });
        let have_games = !self.games.is_empty();
        if !have_games {
            effects.push(UiEffect::SetText(IDC_STATUS, "Loading game list...".to_string()));
        }

        let cache_file = self.cache_file.clone();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        let current_count = self.games.len();

        thread::spawn(move || {
            let notify = || unsafe {
                PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
            };
            let now = now_unix_secs();
            let cached = load_cached_games(&cache_file, now);
            let cached_ref = cached.as_ref().map(|(g, _)| g.as_slice());

            if let Some((ref games, age)) = cached {
                let needs_refresh = force || age >= CACHE_TTL_SECS;
                let _ = tx.send(WorkerMsg::Cache {
                    games: games.clone(),
                    age,
                    updating: needs_refresh,
                });
                notify();
                if !needs_refresh {
                    return;
                }
            } else if !have_games {
                let _ = tx.send(WorkerMsg::Downloading);
                notify();
            } else {
                let _ = tx.send(WorkerMsg::Status(format!(
                    "{} games (updating...)",
                    fmt_count(current_count)
                )));
                notify();
            }

            let transport = WinHttpTransport;
            match refresh_game_list(&cache_file, DETECTABLE_URL, cached_ref, &transport, now_unix_secs()) {
                Ok((games, source)) => {
                    let _ = tx.send(WorkerMsg::Updated { games, source });
                }
                Err(e) => {
                    if cached.is_some() || have_games {
                        let age = cached.as_ref().map(|(_, a)| *a);
                        let _ = tx.send(WorkerMsg::RefreshError {
                            age,
                            err: e.to_string(),
                        });
                    } else {
                        let _ = tx.send(WorkerMsg::Error(format!(
                            "Could not download the game list ({e}). Open {DETECTABLE_URL} in a browser, save the page as {}, then press Reload (or use Load file...).",
                            cache_file
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("gamelist-cache.json")
                        )));
                    }
                }
            }
            notify();
        });
    }

    fn set_games(&mut self, games: Vec<Game>, source: &str, query: &str, effects: &mut Vec<UiEffect>) {
        let count = games.len();
        self.games = games;
        effects.push(UiEffect::SetText(
            IDC_STATUS,
            format!("{} games ({})", fmt_count(count), source),
        ));
        self.push_log(&format!("Game list ready: {} games ({}).", fmt_count(count), source), effects);
        self.refresh_list(query, None, effects);
    }

    fn refresh_list(&mut self, query: &str, pin_id: Option<&str>, effects: &mut Vec<UiEffect>) {
        let mut indices = search_indices(&self.games, query, 300);
        if let Some(pid) = pin_id {
            if let Some(pos) = self.games.iter().position(|g| g.id == pid) {
                if !indices.contains(&pos) {
                    indices.insert(0, pos);
                }
            }
        }
        self.shown = indices;
        let rows = self
            .shown
            .iter()
            .map(|&gi| {
                let g = &self.games[gi];
                (g.name.clone(), g.id.clone(), gi)
            })
            .collect();
        effects.push(UiEffect::SetGameList(rows));
    }

    fn select_game_by_id(&mut self, gid: &str, effects: &mut Vec<UiEffect>) {
        effects.push(UiEffect::SetSearchEmpty);
        self.refresh_list("", Some(gid), effects);
        if let Some(row) = self.shown.iter().position(|&idx| self.games[idx].id == gid) {
            effects.push(UiEffect::SelectGameRow(row));
            self.apply_selection(row, effects);
        }
    }

    fn go_id(&mut self, raw_gid: &str, effects: &mut Vec<UiEffect>) {
        let gid = raw_gid.trim().to_string();
        if !is_valid_app_id(&gid) {
            self.push_log("Application ID must be 5 to 25 digits only.", effects);
            return;
        }
        if let Some(g) = find_by_id(&self.games, &gid).cloned() {
            self.select_game_by_id(&g.id, effects);
            return;
        }
        self.pending_go_id = Some(gid.clone());
        if self.loading {
            self.push_log(&format!("ID {gid} not in cached list; waiting for update..."), effects);
        } else {
            self.push_log(&format!("ID {gid} not in cached list; checking Discord for new games..."), effects);
            self.reload_list(true, effects);
        }
    }

    fn finish_pending_go(&mut self, effects: &mut Vec<UiEffect>) {
        let Some(gid) = self.pending_go_id.take() else {
            return;
        };
        if find_by_id(&self.games, &gid).is_some() {
            self.select_game_by_id(&gid, effects);
        } else {
            self.push_log(&format!("ID {gid} is not in Discord's detectable list (checked latest list)."), effects);
        }
    }

    fn apply_selection(&mut self, row: usize, effects: &mut Vec<UiEffect>) {
        let Some(&gi) = self.shown.get(row) else {
            return;
        };
        let g = self.games[gi].clone();
        let mut choices = g.exes.clone();
        choices.sort_by(|a, b| (a.is_launcher, &a.name).cmp(&(b.is_launcher, &b.name)));

        let (combo_items, note) = if !choices.is_empty() {
            let items = choices
                .iter()
                .map(|e| {
                    if e.is_launcher {
                        format!("{}   [launcher]", e.name)
                    } else {
                        e.name.clone()
                    }
                })
                .collect();
            (items, String::new())
        } else {
            (
                vec![default_exe_name(&g.name)],
                "No Windows .exe listed by Discord for this game. Use Start RPC, or type a custom .exe.".to_string(),
            )
        };

        effects.push(UiEffect::SetSelectionUi {
            name: g.name.clone(),
            id_label: format!("Application ID: {}", g.id),
            combo_items,
            note,
        });
        effects.push(UiEffect::EnableStart(self.start_allowed()));
        effects.push(UiEffect::SetLogo(None));

        self.icon_gen = self.icon_gen.wrapping_add(1);
        if let Some(hash) = g.icon_hash.clone() {
            let gen = self.icon_gen;
            let gid = g.id.clone();
            let dir = self.app_dir.clone();
            let tx = self.tx.clone();
            let hwnd_raw = self.hwnd;
            thread::spawn(move || {
                let png_bytes = fetch_game_icon(&dir, &gid, &hash, &WinHttpTransport).ok();
                let _ = tx.send(WorkerMsg::LogoReady { gen, png_bytes });
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
                }
            });
        }

        self.exe_choices = choices;
        self.selected = Some(g);
        self.push_rpc_ui(effects);
    }

    fn start_allowed(&self) -> bool {
        matches!(self.access, AccessState::Allowed | AccessState::Reconnecting { .. })
            && !self.update_required_lock
            && !self.updating
    }

    fn push_rpc_ui(&self, effects: &mut Vec<UiEffect>) {
        let (btn_text, btn_enabled, status_text) = if self.rpc_busy {
            ("Connecting...".to_string(), false, String::new())
        } else if self.rpc.active() {
            let name = self.rpc.game_name.as_deref().unwrap_or("Game");
            (
                "Stop RPC".to_string(),
                true,
                format!("RPC active: {} ({})", name, fmt_elapsed(self.rpc.elapsed_secs())),
            )
        } else {
            (
                "Start RPC".to_string(),
                self.selected.is_some() && self.start_allowed(),
                String::new(),
            )
        };
        effects.push(UiEffect::UpdateRpcUi {
            btn_text,
            btn_enabled,
            status_text,
        });
    }

    fn start_access_watcher(&self) {
        let url = self.banlist_url.clone();
        let dev = self.device_id.clone();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        let stop = self.access_stop.clone();
        thread::spawn(move || {
            let mut known_rev: Option<String> = None;
            let mut first = true;
            while !stop.load(Ordering::Relaxed) {
                let status = watch_access_full(
                    &url,
                    &dev,
                    env!("CARGO_PKG_VERSION"),
                    known_rev.as_deref(),
                    &WinHttpTransport,
                );
                let got_rev = status.rev.is_some();
                let (is_ok, is_transient) = match &status.result {
                    Ok(_) => (true, false),
                    Err(d) => (false, d.is_transient),
                };
                known_rev = if is_transient { None } else { status.rev.clone() };

                let _ = tx.send(WorkerMsg::AccessChecked(status));
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
                }

                if !url.contains("/api/check") || is_transient || (!is_ok && !got_rev) {
                    let delay_ms = if first { 1500 } else { 3000 };
                    for _ in 0..(delay_ms / 250) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(250));
                    }
                }
                first = false;
            }
        });
    }

    fn trigger_manual_access_check(&self) {
        let url = self.banlist_url.clone();
        let dev = self.device_id.clone();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        thread::spawn(move || {
            let status = watch_access_full(
                &url,
                &dev,
                env!("CARGO_PKG_VERSION"),
                None,
                &WinHttpTransport,
            );
            let _ = tx.send(WorkerMsg::AccessChecked(status));
            unsafe {
                PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
            }
        });
    }

    fn begin_self_update(&mut self, release_url: &str, target_ver: &str, effects: &mut Vec<UiEffect>) {
        if self.updating {
            return;
        }
        self.updating = true;
        self.push_log(&format!("Downloading update v{target_ver}..."), effects);
        effects.push(UiEffect::EnableStart(false));
        self.push_rpc_ui(effects);
        effects.push(UiEffect::SetUpdateUi {
            show_btn: true,
            btn_text: "Updating...".to_string(),
            btn_enabled: false,
            banner_text: format!("Downloading QuestStub v{target_ver}..."),
            settings_ver_text: format!(
                "Current version: v{}  |  Latest: v{target_ver}  |  Downloading update...",
                env!("CARGO_PKG_VERSION")
            ),
        });

        let dir = self.app_dir.clone();
        let base = release_url.to_string();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        thread::spawn(move || {
            let res = download_and_apply_update(&dir, &base, &WinHttpTransport)
                .map_err(|e| e.to_string());
            let _ = tx.send(WorkerMsg::UpdateApplied(res));
            unsafe {
                PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
            }
        });
    }

    fn apply_update_policy(&mut self, policy: &UpdatePolicy, effects: &mut Vec<UiEffect>) {
        let cur = env!("CARGO_PKG_VERSION");
        let st = evaluate_update_requirement(
            cur,
            policy,
            &mut self.app_settings,
            &self.settings_file,
            now_unix_secs(),
        );
        match st {
            UpdateState::UpToDate => {
                self.update_required_lock = false;
                if !self.updating {
                    effects.push(UiEffect::SetUpdateUi {
                        show_btn: false,
                        btn_text: "Up to date".to_string(),
                        btn_enabled: false,
                        banner_text: format!("v{cur}"),
                        settings_ver_text: format!("Current version: v{cur}  |  Latest: v{}  |  Up to date", policy.latest_version),
                    });
                }
            }
            UpdateState::Available {
                latest_version,
                release_url: _,
                remaining_secs,
            } => {
                self.update_required_lock = false;
                let hrs = (remaining_secs / 3600.0).ceil() as u64;
                if !self.updating {
                    effects.push(UiEffect::SetUpdateUi {
                        show_btn: true,
                        btn_text: format!("Update v{latest_version}"),
                        btn_enabled: true,
                        banner_text: format!("Update v{latest_version} available (auto-updates in {hrs}h)"),
                        settings_ver_text: format!(
                            "Current version: v{cur}  |  Latest: v{latest_version}  |  Mandatory in ~{hrs}h"
                        ),
                    });
                }
                if self.update_prompted_ver.as_deref() != Some(latest_version.as_str()) {
                    self.update_prompted_ver = Some(latest_version.clone());
                    let msg = format!(
                        "A new QuestStub update (v{latest_version}) is available.\n\nAuto-Update is currently disabled in Settings. Please click 'Update v{latest_version}' within {hrs}h, after which it will update automatically."
                    );
                    self.push_log(&format!("Update v{latest_version} available (mandatory in ~{hrs}h)."), effects);
                    effects.push(UiEffect::ShowUpdatePrompt {
                        version: latest_version,
                        msg,
                    });
                }
            }
            UpdateState::MandatoryAuto {
                latest_version,
                release_url,
                overdue,
            } => {
                self.update_required_lock = overdue;
                if overdue {
                    self.push_log(
                        &format!("Update v{latest_version} is mandatory (>2 days old). Updating automatically..."),
                        effects,
                    );
                }
                self.begin_self_update(&release_url, &latest_version, effects);
            }
        }
    }

    fn spawn_discord_probe_for_game(&self, game_id: String, game_name: String) {
        let url = self.banlist_url.clone();
        let dev = self.device_id.clone();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(350));
            if let Some(user) = probe_discord_user(&game_id, &StdPipeConnector) {
                let banned = report_discord_event(
                    &url,
                    &dev,
                    env!("CARGO_PKG_VERSION"),
                    &user,
                    &game_id,
                    &game_name,
                    "stub",
                )
                .unwrap_or(false);
                let _ = tx.send(WorkerMsg::DiscordVerified {
                    user,
                    banned,
                    game_name,
                });
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
                }
            }
        });
    }

    fn report_rpc_user_async(&self, user: DiscordUser, game_id: String, game_name: String) {
        let url = self.banlist_url.clone();
        let dev = self.device_id.clone();
        let tx = self.tx.clone();
        let hwnd_raw = self.hwnd;
        thread::spawn(move || {
            let banned = report_discord_event(
                &url,
                &dev,
                env!("CARGO_PKG_VERSION"),
                &user,
                &game_id,
                &game_name,
                "rpc",
            )
            .unwrap_or(false);
            let _ = tx.send(WorkerMsg::DiscordVerified {
                user,
                banned,
                game_name,
            });
            unsafe {
                PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
            }
        });
    }

    fn update_discord_settings_label(&self, effects: &mut Vec<UiEffect>) {
        let disc_line = match &self.discord_user {
            Some(u) => format!("Discord Account: @{} (ID: {})", u.username, u.id),
            None => "Discord Account: Not verified yet (run a game or RPC while Discord is open).".to_string(),
        };
        effects.push(UiEffect::SetText(
            IDC_SET_DISC_INFO,
            format!(
                "Device ID: {}\n{disc_line}\nYour Device ID and active Discord username/ID are verified online for access and safety.",
                self.device_id
            ),
        ));
    }

    fn enforce_denial(&mut self, denial: AccessDenial, effects: &mut Vec<UiEffect>) {
        let reason = denial.reason;
        let changed = !matches!(&self.access, AccessState::Denied(prev) if prev == &reason);
        self.access = AccessState::Denied(reason.clone());
        if !self.runner.running.is_empty() {
            self.runner.stop_all();
            self.run_keys.clear();
            effects.push(UiEffect::ClearRunRows);
        }
        if self.rpc.active() {
            self.rpc.stop();
        }
        if denial.is_banned {
            let (killed, removed, errs) = self.runner.purge_on_ban();
            if killed > 0 || !removed.is_empty() {
                self.push_log(
                    &format!(
                        "Ban enforcement: stopped {killed} stub process(es) and deleted {} game folder(s).",
                        removed.len()
                    ),
                    effects,
                );
            }
            for err in errs {
                self.push_log(&format!("Ban cleanup error: {err}"), effects);
            }
        }
        effects.push(UiEffect::EnableStart(false));
        effects.push(UiEffect::SetText(
            IDC_BANNER_VER,
            format!("v{} (Access denied)", env!("CARGO_PKG_VERSION")),
        ));
        self.push_rpc_ui(effects);
        if changed {
            self.push_log(&format!("ACCESS DENIED: {reason}"), effects);
        }
        if !self.access_notified {
            self.access_notified = true;
            effects.push(UiEffect::ShowAccessDenied {
                reason,
                device_id: self.device_id.clone(),
            });
        }
    }

    fn start_selected(&mut self, combo_idx: isize, combo_text: &str, effects: &mut Vec<UiEffect>) {
        match &self.access {
            AccessState::Allowed | AccessState::Reconnecting { .. } => {}
            AccessState::Checking => {
                self.push_log("Verifying access... please wait a moment.", effects);
                return;
            }
            AccessState::Denied(reason) => {
                self.push_log(&format!("Access denied: {reason}"), effects);
                return;
            }
        }
        if self.update_required_lock {
            self.push_log("Update required before starting games. Click Update Now.", effects);
            return;
        }
        let Some(g) = self.selected.clone() else {
            return;
        };
        let exe_name = if !self.exe_choices.is_empty()
            && combo_idx >= 0
            && (combo_idx as usize) < self.exe_choices.len()
        {
            self.exe_choices[combo_idx as usize].name.clone()
        } else {
            combo_text.trim().to_string()
        };

        match self.runner.start(&g.id, &g.name, &exe_name) {
            Ok(s) => {
                let key = s.key.clone();
                let pid = s.pid;
                self.run_keys.push(key);
                effects.push(UiEffect::InsertRunRow {
                    game: g.name.clone(),
                    exe: exe_name.clone(),
                    pid,
                    elapsed: "00:00".to_string(),
                });
                self.push_log(&format!("Started {} for {} (PID {}).", exe_name, g.name, pid), effects);
                self.spawn_discord_probe_for_game(g.id, g.name);
            }
            Err(e) => {
                self.push_log(&format!("Could not start: {e}"), effects);
            }
        }
    }

    fn stop_selected(&mut self, sel_row: isize, effects: &mut Vec<UiEffect>) {
        if sel_row < 0 || (sel_row as usize) >= self.run_keys.len() {
            return;
        }
        let idx = sel_row as usize;
        let key = self.run_keys.remove(idx);
        if self.runner.stop(&key) {
            self.push_log("Stopped.", effects);
        }
        effects.push(UiEffect::RemoveRunRow(idx));
    }

    fn stop_all(&mut self, effects: &mut Vec<UiEffect>) {
        let n = self.runner.stop_all();
        self.run_keys.clear();
        effects.push(UiEffect::ClearRunRows);
        self.push_log(&format!("Stopped {n} process(es)."), effects);
    }

    fn cleanup(&mut self, effects: &mut Vec<UiEffect>) {
        let (removed, errors) = self.runner.cleanup();
        if removed.is_empty() {
            self.push_log("Nothing to clean up.", effects);
        } else {
            self.push_log(&format!("Removed {} unused game folder(s).", removed.len()), effects);
        }
        for e in errors {
            self.push_log(&format!("Could not remove {e}"), effects);
        }
    }

    fn drain_worker(&mut self, query: &str, effects: &mut Vec<UiEffect>) {
        let msgs: Vec<WorkerMsg> = self.rx.try_iter().collect();
        for msg in msgs {
            match msg {
                WorkerMsg::Cache { games, age, updating } => {
                    effects.push(UiEffect::SetText(
                        IDC_STATUS,
                        fmt_cache_status(games.len(), age, updating),
                    ));
                    if self.games.is_empty() {
                        let count = games.len();
                        self.games = games;
                        self.push_log(
                            &format!("Loaded {} games from cache ({}).", fmt_count(count), fmt_age(age)),
                            effects,
                        );
                        self.refresh_list(query, None, effects);
                    }
                    if !updating {
                        self.loading = false;
                        effects.push(UiEffect::SetBusy {
                            busy: false,
                            show_bar: false,
                        });
                    }
                }
                WorkerMsg::Downloading => {
                    effects.push(UiEffect::SetText(IDC_STATUS, "Downloading game list...".to_string()));
                    effects.push(UiEffect::SetBusy {
                        busy: true,
                        show_bar: true,
                    });
                }
                WorkerMsg::Status(s) => {
                    effects.push(UiEffect::SetText(IDC_STATUS, s));
                }
                WorkerMsg::Updated { games, source } => {
                    self.loading = false;
                    effects.push(UiEffect::SetBusy {
                        busy: false,
                        show_bar: false,
                    });
                    if source == LoadSource::NotModified && !self.games.is_empty() {
                        effects.push(UiEffect::SetText(
                            IDC_STATUS,
                            format!("{} games (updated just now)", fmt_count(self.games.len())),
                        ));
                        self.push_log("Game list is up to date (304 Not Modified).", effects);
                    } else {
                        self.set_games(games, "updated just now", query, effects);
                    }
                    self.finish_pending_go(effects);
                }
                WorkerMsg::RefreshError { age, err } => {
                    self.loading = false;
                    effects.push(UiEffect::SetBusy {
                        busy: false,
                        show_bar: false,
                    });
                    let status = if let Some(a) = age {
                        fmt_cache_status(self.games.len(), a, false)
                    } else {
                        format!("{} games", fmt_count(self.games.len()))
                    };
                    effects.push(UiEffect::SetText(IDC_STATUS, status));
                    self.push_log(&format!("Background update failed (using cached list): {err}"), effects);
                    self.finish_pending_go(effects);
                }
                WorkerMsg::Error(err) => {
                    self.loading = false;
                    self.pending_go_id = None;
                    effects.push(UiEffect::SetBusy {
                        busy: false,
                        show_bar: false,
                    });
                    effects.push(UiEffect::SetText(IDC_STATUS, "Game list unavailable".to_string()));
                    self.push_log(&err, effects);
                }
                WorkerMsg::RpcOk { id, name, user } => {
                    self.rpc_busy = false;
                    self.push_rpc_ui(effects);
                    self.push_log(&format!("Discord RPC active for {name} (ID {id})."), effects);
                    if let Some(u) = user {
                        self.discord_user = Some(u.clone());
                        self.update_discord_settings_label(effects);
                        self.report_rpc_user_async(u, id, name);
                    }
                }
                WorkerMsg::RpcErr(err) => {
                    self.rpc_busy = false;
                    self.push_rpc_ui(effects);
                    self.push_log(&format!("Discord RPC failed: {err}"), effects);
                }
                WorkerMsg::LogoReady { gen, png_bytes } => {
                    if gen == self.icon_gen && png_bytes.is_some() {
                        effects.push(UiEffect::SetLogo(png_bytes));
                    }
                }
                WorkerMsg::AccessChecked(status) => match status.result {
                    Ok(policy_opt) => {
                        let was_reconnecting = matches!(self.access, AccessState::Reconnecting { .. });
                        let first = matches!(self.access, AccessState::Checking | AccessState::Denied(_));
                        self.access = AccessState::Allowed;
                        self.access_notified = false;
                        self.startup_retry_logged = false;
                        if was_reconnecting {
                            self.push_log("Reconnected — access verified.", effects);
                            effects.push(UiEffect::SetText(
                                IDC_BANNER_VER,
                                format!("v{}", env!("CARGO_PKG_VERSION")),
                            ));
                        } else if first {
                            self.push_log("Access verified.", effects);
                        }
                        if let Some(policy) = policy_opt {
                            self.latest_policy = Some(policy.clone());
                            self.apply_update_policy(&policy, effects);
                        }
                        effects.push(UiEffect::EnableStart(self.selected.is_some() && self.start_allowed()));
                        self.push_rpc_ui(effects);
                    }
                    Err(denial) => {
                        if !denial.is_banned && denial.is_transient {
                            match &mut self.access {
                                AccessState::Allowed => {
                                    self.push_log(
                                        &format!(
                                            "Connection interrupted ({}). Reconnecting for {RECONNECT_GRACE_SECS}s without stopping running stubs...",
                                            denial.reason
                                        ),
                                        effects,
                                    );
                                    self.access = AccessState::Reconnecting {
                                        since: std::time::Instant::now(),
                                        reason: denial.reason,
                                        last_shown_secs: RECONNECT_GRACE_SECS,
                                    };
                                    effects.push(UiEffect::SetText(
                                        IDC_BANNER_VER,
                                        format!("Reconnecting... ({RECONNECT_GRACE_SECS}s)"),
                                    ));
                                }
                                AccessState::Reconnecting { reason, .. } => {
                                    *reason = denial.reason;
                                }
                                AccessState::Checking => {
                                    if self.startup_since.elapsed().as_secs() < STARTUP_GRACE_SECS {
                                        if !self.startup_retry_logged {
                                            self.startup_retry_logged = true;
                                            self.push_log(
                                                &format!("Access check temporary issue ({}). Retrying automatically...", denial.reason),
                                                effects,
                                            );
                                            effects.push(UiEffect::SetText(
                                                IDC_BANNER_VER,
                                                "Reconnecting...".to_string(),
                                            ));
                                        }
                                    } else {
                                        self.enforce_denial(denial, effects);
                                    }
                                }
                                AccessState::Denied(_) => {
                                    self.enforce_denial(denial, effects);
                                }
                            }
                        } else {
                            self.enforce_denial(denial, effects);
                        }
                    }
                },
                WorkerMsg::UpdateApplied(res) => match res {
                    Ok(new_exe) => {
                        self.runner.stop_all();
                        self.rpc.stop();
                        self.push_log("Update installed. Restarting QuestStub...", effects);
                        effects.push(UiEffect::LaunchAndQuit(new_exe));
                    }
                    Err(err) => {
                        self.updating = false;
                        self.update_required_lock = false;
                        self.push_log(&format!("Auto-update failed: {err}"), effects);
                        if let Some(p) = self.latest_policy.clone() {
                            let cur = env!("CARGO_PKG_VERSION");
                            effects.push(UiEffect::SetUpdateUi {
                                show_btn: true,
                                btn_text: format!("Retry v{}", p.latest_version),
                                btn_enabled: true,
                                banner_text: format!("Update v{} failed (click Retry)", p.latest_version),
                                settings_ver_text: format!(
                                    "Current version: v{cur}  |  Latest: v{}  |  Update failed: {err}",
                                    p.latest_version
                                ),
                            });
                        }
                        effects.push(UiEffect::EnableStart(self.selected.is_some() && self.start_allowed()));
                        self.push_rpc_ui(effects);
                    }
                },
                WorkerMsg::DiscordVerified {
                    user,
                    banned,
                    game_name,
                } => {
                    let first_user = self.discord_user.as_ref().map(|u| u.id.as_str()) != Some(user.id.as_str());
                    self.discord_user = Some(user.clone());
                    self.update_discord_settings_label(effects);
                    if first_user {
                        self.push_log(
                            &format!("Discord profile verified for {game_name}: @{} (ID: {}).", user.username, user.id),
                            effects,
                        );
                    }
                    if banned {
                        self.trigger_manual_access_check();
                    }
                }
            }
        }
    }

    fn tick(&mut self, effects: &mut Vec<UiEffect>) {
        let mut timed_out_reason: Option<String> = None;
        if let AccessState::Reconnecting {
            since,
            reason,
            last_shown_secs,
        } = &mut self.access
        {
            let elapsed = since.elapsed().as_secs();
            if elapsed >= RECONNECT_GRACE_SECS {
                timed_out_reason = Some(format!(
                    "{reason} (reconnect timed out after {RECONNECT_GRACE_SECS}s)"
                ));
            } else {
                let rem = RECONNECT_GRACE_SECS - elapsed;
                if rem != *last_shown_secs {
                    *last_shown_secs = rem;
                    effects.push(UiEffect::SetText(
                        IDC_BANNER_VER,
                        format!("Reconnecting... ({rem}s)"),
                    ));
                }
            }
        }
        if let Some(reason) = timed_out_reason {
            self.enforce_denial(
                AccessDenial {
                    reason,
                    is_banned: false,
                    is_transient: true,
                },
                effects,
            );
        }

        let reaped = self.runner.reap();
        for s in reaped {
            if let Some(pos) = self.run_keys.iter().position(|k| k == &s.key) {
                self.run_keys.remove(pos);
                effects.push(UiEffect::RemoveRunRow(pos));
            }
            self.push_log(&format!("{} exited after {}.", s.exe_name, fmt_mmss(s.elapsed_secs())), effects);
        }
        for (row, key) in self.run_keys.iter().enumerate() {
            if let Some(s) = self.runner.running.get(key) {
                effects.push(UiEffect::UpdateRunElapsed {
                    row,
                    elapsed: fmt_elapsed(s.elapsed_secs()),
                });
            }
        }
        if self.rpc.active() {
            self.push_rpc_ui(effects);
        }
    }
}

fn apply_effects(effects: Vec<UiEffect>) {
    let Some(ui) = UI.get() else {
        return;
    };
    for eff in effects {
        match eff {
            UiEffect::SetText(id, text) => set_text(ui.ctrl(id), &text),
            UiEffect::SetSearchEmpty => {
                SUPPRESS_NOTIFY.store(true, Ordering::SeqCst);
                set_text(ui.ctrl(IDC_SEARCH), "");
                SUPPRESS_NOTIFY.store(false, Ordering::SeqCst);
            }
            UiEffect::SetBusy { busy, show_bar } => unsafe {
                EnableWindow(ui.ctrl(IDC_RELOAD), if busy { 0 } else { 1 });
                let bar = ui.ctrl(IDC_PROGRESS);
                if show_bar {
                    ShowWindow(bar, SW_SHOW);
                    SendMessageW(bar, PBM_SETMARQUEE, 1, 25);
                } else {
                    SendMessageW(bar, PBM_SETMARQUEE, 0, 0);
                    ShowWindow(bar, SW_HIDE);
                }
            },
            UiEffect::SetGameList(rows) => {
                let lv = ui.ctrl(IDC_GAME_LIST);
                unsafe {
                    SendMessageW(lv, WM_SETREDRAW, 0, 0);
                    SendMessageW(lv, LVM_DELETEALLITEMS, 0, 0);
                    for (row, (name, id, gi)) in rows.into_iter().enumerate() {
                        let mut name_w = to_wide(&name);
                        let item = LVITEMW {
                            mask: LVIF_TEXT | LVIF_PARAM,
                            iItem: row as i32,
                            iSubItem: 0,
                            state: 0,
                            stateMask: 0,
                            pszText: name_w.as_mut_ptr(),
                            cchTextMax: 0,
                            iImage: 0,
                            lParam: gi as LPARAM,
                            iIndent: 0,
                            iGroupId: 0,
                            cColumns: 0,
                            puColumns: ptr::null_mut(),
                            piColFmt: ptr::null_mut(),
                            iGroup: 0,
                        };
                        SendMessageW(lv, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as LPARAM);
                        set_lv_sub(lv, row as i32, 1, &id);
                    }
                    SendMessageW(lv, WM_SETREDRAW, 1, 0);
                    InvalidateRect(lv, ptr::null(), 1);
                }
            }
            UiEffect::SelectGameRow(row) => {
                SUPPRESS_NOTIFY.store(true, Ordering::SeqCst);
                let lv = ui.ctrl(IDC_GAME_LIST);
                unsafe {
                    let item = LVITEMW {
                        mask: LVIF_STATE,
                        iItem: row as i32,
                        iSubItem: 0,
                        state: LVIS_SELECTED | LVIS_FOCUSED,
                        stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                        pszText: ptr::null_mut(),
                        cchTextMax: 0,
                        iImage: 0,
                        lParam: 0,
                        iIndent: 0,
                        iGroupId: 0,
                        cColumns: 0,
                        puColumns: ptr::null_mut(),
                        piColFmt: ptr::null_mut(),
                        iGroup: 0,
                    };
                    SendMessageW(lv, LVM_SETITEMSTATE, row as WPARAM, (&item as *const LVITEMW) as LPARAM);
                    SendMessageW(lv, LVM_ENSUREVISIBLE, row as WPARAM, 0);
                }
                SUPPRESS_NOTIFY.store(false, Ordering::SeqCst);
            }
            UiEffect::SetSelectionUi {
                name,
                id_label,
                combo_items,
                note,
            } => {
                set_text(ui.ctrl(IDC_GAME_NAME), &name);
                set_text(ui.ctrl(IDC_GAME_ID), &id_label);
                set_text(ui.ctrl(IDC_EXE_NOTE), &note);
                let cb = ui.ctrl(IDC_EXE_COMBO);
                unsafe {
                    SendMessageW(cb, CB_RESETCONTENT, 0, 0);
                    for s in &combo_items {
                        let w = to_wide(s);
                        SendMessageW(cb, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
                    }
                    if !combo_items.is_empty() {
                        SendMessageW(cb, CB_SETCURSEL, 0, 0);
                    }
                }
            }
            UiEffect::SetLogo(bytes) => {
                set_logo_bitmap(ui.ctrl(IDC_GAME_LOGO), bytes.as_deref());
            }
            UiEffect::EnableStart(on) => unsafe {
                EnableWindow(ui.ctrl(IDC_START), if on { 1 } else { 0 });
            },
            UiEffect::UpdateRpcUi {
                btn_text,
                btn_enabled,
                status_text,
            } => {
                let btn = ui.ctrl(IDC_RPC);
                set_text(btn, &btn_text);
                unsafe {
                    EnableWindow(btn, if btn_enabled { 1 } else { 0 });
                }
                set_text(ui.ctrl(IDC_RPC_STATUS), &status_text);
            }
            UiEffect::InsertRunRow {
                game,
                exe,
                pid,
                elapsed,
            } => {
                let lv = ui.ctrl(IDC_RUN_LIST);
                unsafe {
                    let row = SendMessageW(lv, LVM_GETITEMCOUNT, 0, 0) as i32;
                    let mut g_w = to_wide(&game);
                    let item = LVITEMW {
                        mask: LVIF_TEXT,
                        iItem: row,
                        iSubItem: 0,
                        state: 0,
                        stateMask: 0,
                        pszText: g_w.as_mut_ptr(),
                        cchTextMax: 0,
                        iImage: 0,
                        lParam: 0,
                        iIndent: 0,
                        iGroupId: 0,
                        cColumns: 0,
                        puColumns: ptr::null_mut(),
                        piColFmt: ptr::null_mut(),
                        iGroup: 0,
                    };
                    SendMessageW(lv, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as LPARAM);
                    set_lv_sub(lv, row, 1, &exe);
                    set_lv_sub(lv, row, 2, &pid.to_string());
                    set_lv_sub(lv, row, 3, &elapsed);
                }
            }
            UiEffect::UpdateRunElapsed { row, elapsed } => unsafe {
                set_lv_sub(ui.ctrl(IDC_RUN_LIST), row as i32, 3, &elapsed);
            },
            UiEffect::RemoveRunRow(row) => unsafe {
                SendMessageW(ui.ctrl(IDC_RUN_LIST), LVM_DELETEITEM, row as WPARAM, 0);
            },
            UiEffect::ClearRunRows => unsafe {
                SendMessageW(ui.ctrl(IDC_RUN_LIST), LVM_DELETEALLITEMS, 0, 0);
            },
            UiEffect::SetLogText(text) => {
                let hlog = ui.ctrl(IDC_LOG);
                set_text(hlog, &text);
                unsafe {
                    let len = GetWindowTextLengthW(hlog);
                    SendMessageW(hlog, EM_SETSEL, len as WPARAM, len as LPARAM);
                    SendMessageW(hlog, EM_SCROLLCARET, 0, 0);
                }
            }
            UiEffect::ShowAccessDenied { reason, device_id } => {
                let parent = unsafe { GetParent(ui.ctrl(IDC_LOG)) };
                let msg = to_wide(&format!(
                    "{reason}\n\nDevice ID:\n{device_id}"
                ));
                let cap = to_wide("QuestStub - Access Denied");
                unsafe {
                    MessageBoxW(parent, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
                }
            }
            UiEffect::SetActiveTab(settings) => {
                ui.show_tab(settings);
            }
            UiEffect::SetUpdateUi {
                show_btn,
                btn_text,
                btn_enabled,
                banner_text,
                settings_ver_text,
            } => {
                set_text(ui.ctrl(IDC_BANNER_VER), &banner_text);
                set_text(ui.ctrl(IDC_SET_VER_INFO), &settings_ver_text);
                let top_btn = ui.ctrl(IDC_BTN_UPDATE);
                let set_btn = ui.ctrl(IDC_SET_APPLY_BTN);
                set_text(top_btn, &btn_text);
                set_text(set_btn, &btn_text);
                unsafe {
                    ShowWindow(top_btn, if show_btn { SW_SHOW } else { SW_HIDE });
                    EnableWindow(top_btn, if btn_enabled { 1 } else { 0 });
                    EnableWindow(set_btn, if show_btn && btn_enabled { 1 } else { 0 });
                }
            }
            UiEffect::SetAutoUpdateCheck(checked) => unsafe {
                SendMessageW(
                    ui.ctrl(IDC_SET_AUTO_CHK),
                    BM_SETCHECK,
                    if checked { 1 } else { 0 },
                    0,
                );
            },
            UiEffect::ShowUpdatePrompt { version, msg } => {
                let parent = unsafe { GetParent(ui.ctrl(IDC_LOG)) };
                let w = to_wide(&msg);
                let cap = to_wide(&format!("QuestStub Update Available (v{version})"));
                unsafe {
                    MessageBoxW(parent, w.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONINFORMATION);
                }
            }
            UiEffect::LaunchAndQuit(exe_path) => {
                let _ = std::process::Command::new(&exe_path).spawn();
                let parent = unsafe { GetParent(ui.ctrl(IDC_LOG)) };
                unsafe {
                    DestroyWindow(parent);
                }
            }
        }
    }
}

fn copy_to_clipboard(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    let byte_len = wide.len() * 2;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if !hmem.is_null() {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len);
                GlobalUnlock(hmem);
                // CF_UNICODETEXT = 13
                if SetClipboardData(13, hmem as HANDLE).is_null() {
                    let _ = GlobalFree(hmem);
                }
            }
        }
        CloseClipboard();
    }
}

unsafe fn set_lv_sub(lv: HWND, row: i32, col: i32, text: &str) {
    let mut w = to_wide(text);
    let sub = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row,
        iSubItem: col,
        state: 0,
        stateMask: 0,
        pszText: w.as_mut_ptr(),
        cchTextMax: 0,
        iImage: 0,
        lParam: 0,
        iIndent: 0,
        iGroupId: 0,
        cColumns: 0,
        puColumns: ptr::null_mut(),
        piColFmt: ptr::null_mut(),
        iGroup: 0,
    };
    SendMessageW(lv, LVM_SETITEMTEXTW, row as WPARAM, (&sub as *const LVITEMW) as LPARAM);
}

fn move_ctrl(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        MoveWindow(hwnd, x, y, w, h, 1);
    }
}

fn start_rpc_async(hwnd: HWND, id: String, name: String, tx: Sender<WorkerMsg>) {
    let hwnd_raw = hwnd as usize;
    thread::spawn(move || {
        let mut rpc = DiscordRpc::new(Box::new(StdPipeConnector));
        let msg = match rpc.start(&id, &name) {
            Ok(()) => {
                let user = rpc.user.clone();
                *RPC_HANDOFF.lock().unwrap() = Some(rpc);
                WorkerMsg::RpcOk { id, name, user }
            }
            Err(e) => WorkerMsg::RpcErr(e.to_string()),
        };
        let _ = tx.send(msg);
        unsafe {
            PostMessageW(hwnd_raw as HWND, WM_APP_WORKER, 0, 0);
        }
    });
}

fn open_file_dialog(hwnd: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    let filter: Vec<u16> = "JSON Files (*.json)\0*.json\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = to_wide("Game list (JSON)");
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY;

    if unsafe { GetOpenFileNameW(&mut ofn) } != 0 {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    } else {
        None
    }
}

unsafe extern "system" fn id_edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_KEYDOWN && wp == VK_RETURN as WPARAM {
        let parent = GetParent(hwnd);
        PostMessageW(parent, WM_COMMAND, IDC_GO as WPARAM, 0);
        return 0;
    }
    let orig = ORIG_ID_PROC.with(|c| *c.borrow());
    if let Some(f) = orig {
        CallWindowProcW(Some(f), hwnd, msg, wp, lp)
    } else {
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

unsafe fn create_ctrl(
    parent: HWND,
    hinst: HINSTANCE,
    cls: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    id: i32,
    font: HFONT,
) -> HWND {
    let cls_w = to_wide(cls);
    let txt_w = to_wide(text);
    let h = CreateWindowExW(
        ex_style,
        cls_w.as_ptr(),
        txt_w.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        0,
        0,
        10,
        10,
        parent,
        id as HMENU,
        hinst,
        ptr::null(),
    );
    SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    allow_dark_window(h);
    h
}

unsafe fn add_lv_col(lv: HWND, col: i32, title: &str, width: i32) {
    let mut w = to_wide(title);
    let lvc = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_WIDTH,
        fmt: 0,
        cx: width,
        pszText: w.as_mut_ptr(),
        cchTextMax: 0,
        iSubItem: col,
        iImage: 0,
        iOrder: 0,
        cxMin: 0,
        cxDefault: 0,
        cxIdeal: 0,
    };
    SendMessageW(lv, LVM_INSERTCOLUMNW, col as WPARAM, (&lvc as *const LVCOLUMNW) as LPARAM);
}

unsafe fn setup_dark_listview(lv: HWND) -> usize {
    set_theme(lv, "DarkMode_Explorer");
    SendMessageW(
        lv,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as LPARAM,
    );
    SendMessageW(lv, LVM_SETBKCOLOR, 0, CLR_SURFACE as LPARAM);
    SendMessageW(lv, LVM_SETTEXTBKCOLOR, 0, CLR_SURFACE as LPARAM);
    SendMessageW(lv, LVM_SETTEXTCOLOR, 0, CLR_TEXT as LPARAM);
    let hdr = SendMessageW(lv, LVM_GETHEADER, 0, 0) as HWND;
    if !hdr.is_null() {
        allow_dark_window(hdr);
        set_theme(hdr, "DarkMode_ItemsView");
    }
    hdr as usize
}

unsafe fn init_ui(hwnd: HWND) {
    allow_dark_window(hwnd);
    set_dark_title_bar(hwnd);

    let hinst = GetModuleHandleW(ptr::null());
    let icon = LoadIconW(hinst, 1usize as *const u16);
    if !icon.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, icon as LPARAM);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, icon as LPARAM);
    }

    let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
    ncm.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
    let font_regular = if SystemParametersInfoW(
        SPI_GETNONCLIENTMETRICS,
        ncm.cbSize,
        (&mut ncm as *mut NONCLIENTMETRICSW).cast(),
        0,
    ) != 0
    {
        CreateFontIndirectW(&ncm.lfMessageFont)
    } else {
        GetStockObject(DEFAULT_GUI_FONT) as HFONT
    };

    let mut bold_lf = ncm.lfMessageFont;
    bold_lf.lfWeight = FW_BOLD as i32;
    bold_lf.lfHeight = (bold_lf.lfHeight * 13) / 10;
    let font_bold = CreateFontIndirectW(&bold_lf);
    let bg_brush = CreateSolidBrush(CLR_BG);
    let surface_brush = CreateSolidBrush(CLR_SURFACE);

    let mut ctrls = HashMap::new();
    let mut add = |id: i32, cls: &str, text: &str, style: u32, ex: u32, font: HFONT| -> HWND {
        let h = create_ctrl(hwnd, hinst, cls, text, style, ex, id, font);
        ctrls.insert(id, h as usize);
        h
    };

    for (id, label) in [(IDC_TAB_GAMES, "Games"), (IDC_TAB_SETTINGS, "Settings")] {
        let b = add(id, "BUTTON", label, (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
        set_theme(b, "DarkMode_Explorer");
    }
    add(
        IDC_BANNER_VER,
        "STATIC",
        &format!("v{}", env!("CARGO_PKG_VERSION")),
        SS_LEFT_STYLE | SS_ENDELLIPSIS_STYLE,
        0,
        font_regular,
    );
    let upd_top_btn = add(
        IDC_BTN_UPDATE,
        "BUTTON",
        "Update Now",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP,
        0,
        font_regular,
    );
    set_theme(upd_top_btn, "DarkMode_Explorer");
    ShowWindow(upd_top_btn, SW_HIDE);

    add(IDC_SET_TITLE, "STATIC", "Updates & Preferences", SS_LEFT_STYLE, 0, font_bold);
    let auto_chk = add(
        IDC_SET_AUTO_CHK,
        "BUTTON",
        "Automatically download and install updates when available",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        0,
        font_regular,
    );
    set_theme(auto_chk, "DarkMode_Explorer");
    add(
        IDC_SET_VER_INFO,
        "STATIC",
        &format!("Current version: v{}  |  Status: Checking...", env!("CARGO_PKG_VERSION")),
        SS_LEFT_STYLE,
        0,
        font_regular,
    );
    add(
        IDC_SET_POLICY_NOTE,
        "STATIC",
        "If Auto-Update is off, new releases become mandatory automatically after 2 days.",
        SS_LEFT_STYLE,
        0,
        font_regular,
    );
    let chk_btn = add(IDC_SET_CHECK_BTN, "BUTTON", "Check for Updates", (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
    set_theme(chk_btn, "DarkMode_Explorer");
    let apply_btn = add(IDC_SET_APPLY_BTN, "BUTTON", "Update Now", (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
    set_theme(apply_btn, "DarkMode_Explorer");
    EnableWindow(apply_btn, 0);
    add(IDC_SET_DISC_TITLE, "STATIC", "Account && Device Verification", SS_LEFT_STYLE, 0, font_bold);
    add(IDC_SET_DISC_INFO, "STATIC", "", SS_LEFT_STYLE, 0, font_regular);
    let set_copy_btn = add(IDC_SET_COPY_BTN, "BUTTON", "Copy Device ID", (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
    set_theme(set_copy_btn, "DarkMode_Explorer");

    add(IDC_LBL_SEARCH, "STATIC", "Search:", SS_LEFT_STYLE, 0, font_regular);
    let search_edit = add(IDC_SEARCH, "EDIT", "", (ES_AUTOHSCROLL as u32) | WS_TABSTOP, WS_EX_CLIENTEDGE, font_regular);
    set_theme(search_edit, "DarkMode_Explorer");

    add(IDC_LBL_APPID, "STATIC", "Application ID:", SS_LEFT_STYLE, 0, font_regular);
    let id_edit = add(IDC_ID_INPUT, "EDIT", "", (ES_AUTOHSCROLL as u32) | WS_TABSTOP, WS_EX_CLIENTEDGE, font_regular);
    set_theme(id_edit, "DarkMode_Explorer");
    let prev = SetWindowLongPtrW(id_edit, GWLP_WNDPROC, id_edit_proc as *const () as isize);
    if prev != 0 {
        ORIG_ID_PROC.with(|c| *c.borrow_mut() = Some(std::mem::transmute(prev)));
    }

    for (id, label) in [(IDC_GO, "Go"), (IDC_RELOAD, "Reload list"), (IDC_LOAD_FILE, "Load file...")] {
        let b = add(id, "BUTTON", label, (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
        set_theme(b, "DarkMode_Explorer");
    }

    add(IDC_STATUS, "STATIC", "Loading game list...", SS_LEFT_STYLE | SS_ENDELLIPSIS_STYLE, 0, font_regular);
    let pb = add(
        IDC_PROGRESS,
        "msctls_progress32",
        "",
        PBS_MARQUEE,
        0,
        font_regular,
    );
    ShowWindow(pb, SW_HIDE);

    let lv = add(
        IDC_GAME_LIST,
        "SysListView32",
        "",
        LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_TABSTOP,
        WS_EX_CLIENTEDGE,
        font_regular,
    );
    let hdr_game = setup_dark_listview(lv);
    add_lv_col(lv, 0, "Game", 270);
    add_lv_col(lv, 1, "Application ID", 165);

    let logo_ctrl = add(
        IDC_GAME_LOGO,
        "STATIC",
        "",
        SS_BITMAP_STYLE | SS_CENTERIMAGE_STYLE,
        0,
        font_regular,
    );
    set_logo_bitmap(logo_ctrl, Some(APP_LOGO_PNG));

    add(IDC_GAME_NAME, "STATIC", "Select a game", SS_LEFT_STYLE, 0, font_bold);
    add(IDC_GAME_ID, "STATIC", "", SS_LEFT_STYLE, 0, font_regular);
    add(IDC_LBL_EXE, "STATIC", "Executable (Windows):", SS_LEFT_STYLE, 0, font_regular);
    let combo = add(
        IDC_EXE_COMBO,
        "COMBOBOX",
        "",
        (CBS_DROPDOWN as u32) | (CBS_AUTOHSCROLL as u32) | WS_VSCROLL | WS_TABSTOP,
        0,
        font_regular,
    );
    set_theme(combo, "DarkMode_CFD");

    add(IDC_EXE_NOTE, "STATIC", "", SS_LEFT_STYLE, 0, font_regular);

    let start_btn = add(IDC_START, "BUTTON", "Start", (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
    set_theme(start_btn, "DarkMode_Explorer");
    EnableWindow(start_btn, 0);
    let rpc_btn = add(IDC_RPC, "BUTTON", "Start RPC", (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
    set_theme(rpc_btn, "DarkMode_Explorer");
    EnableWindow(rpc_btn, 0);

    add(IDC_RPC_STATUS, "STATIC", "", SS_LEFT_STYLE, 0, font_regular);
    add(
        IDC_HINT,
        "STATIC",
        "Accept the quest in Discord first, then Start and leave it running until the quest shows complete.",
        SS_LEFT_STYLE,
        0,
        font_regular,
    );

    add(IDC_RUN_LABEL, "STATIC", "Running", SS_LEFT_STYLE, 0, font_regular);
    let run_lv = add(
        IDC_RUN_LIST,
        "SysListView32",
        "",
        LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_TABSTOP,
        WS_EX_CLIENTEDGE,
        font_regular,
    );
    let hdr_run = setup_dark_listview(run_lv);
    add_lv_col(run_lv, 0, "Game", 220);
    add_lv_col(run_lv, 1, "Executable", 260);
    add_lv_col(run_lv, 2, "PID", 70);
    add_lv_col(run_lv, 3, "Elapsed", 100);

    for (id, label) in [
        (IDC_STOP_SEL, "Stop selected"),
        (IDC_STOP_ALL, "Stop all"),
        (IDC_CLEANUP, "Clean up unused stubs"),
        (IDC_OPEN_GAMES, "Open games folder"),
        (IDC_COPY_ID, "Copy Device ID"),
    ] {
        let b = add(id, "BUTTON", label, (BS_PUSHBUTTON as u32) | WS_TABSTOP, 0, font_regular);
        set_theme(b, "DarkMode_Explorer");
    }

    let log_edit = add(
        IDC_LOG,
        "EDIT",
        "",
        (ES_MULTILINE as u32) | (ES_AUTOVSCROLL as u32) | (ES_READONLY as u32) | WS_VSCROLL,
        WS_EX_CLIENTEDGE,
        font_regular,
    );
    set_theme(log_edit, "DarkMode_Explorer");

    let ui = UiHandles {
        font_regular: font_regular as isize,
        font_bold: font_bold as isize,
        bg_brush: bg_brush as isize,
        surface_brush: surface_brush as isize,
        hdr_game,
        hdr_run,
        controls: ctrls,
    };
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    ui.layout(rc.right - rc.left, rc.bottom - rc.top);
    let _ = UI.set(ui);

    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("QuestStub.exe"));
    let app_dir = exe_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    cleanup_old_updater_files(&app_dir);

    let settings_file = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|d| d.join("QuestStub").join("settings.json"))
        .unwrap_or_else(|| app_dir.join("settings.json"));
    let app_settings = load_settings(&settings_file);
    let auto_chk_on = app_settings.auto_update;

    let games_dir = app_dir.join("games");
    let cache_file = app_dir.join("gamelist-cache.json");
    let stub_file = app_dir.join("stub.exe");
    let (tx, rx) = mpsc::channel();

    let banlist_url = std::env::var("QUESTSTUB_BANLIST_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BANLIST_URL.to_string());
    let device_id = device_id_hash();

    let mut st = AppState {
        hwnd: hwnd as usize,
        app_dir: app_dir.clone(),
        games_dir: games_dir.clone(),
        cache_file,
        runner: Runner::new(games_dir, &stub_file, None, Box::new(StdProcessSpawner)),
        rpc: DiscordRpc::new(Box::new(StdPipeConnector)),
        games: Vec::new(),
        shown: Vec::new(),
        selected: None,
        exe_choices: Vec::new(),
        run_keys: Vec::new(),
        loading: false,
        rpc_busy: false,
        pending_go_id: None,
        icon_gen: 0,
        device_id: device_id.clone(),
        banlist_url,
        access: AccessState::Checking,
        access_notified: false,
        startup_since: std::time::Instant::now(),
        startup_retry_logged: false,
        access_stop: Arc::new(AtomicBool::new(false)),
        settings_file,
        app_settings,
        latest_policy: None,
        update_required_lock: false,
        update_prompted_ver: None,
        updating: false,
        discord_user: None,
        log_text: String::new(),
        tx,
        rx,
    };

    let mut effects = Vec::new();
    effects.push(UiEffect::SetActiveTab(false));
    effects.push(UiEffect::SetAutoUpdateCheck(auto_chk_on));
    st.update_discord_settings_label(&mut effects);
    st.push_log(&format!("Folder: {}", app_dir.display()), &mut effects);
    st.push_log(&format!("Device ID: {device_id}"), &mut effects);
    if !stub_file.is_file() {
        st.push_log("WARNING: stub.exe is missing next to QuestStub.exe.", &mut effects);
    }
    st.start_access_watcher();
    st.reload_list(false, &mut effects);

    STATE.with(|c| *c.borrow_mut() = Some(st));
    apply_effects(effects);

    if let Some(ui) = UI.get() {
        SetFocus(ui.ctrl(IDC_SEARCH));
    }
    SetTimer(hwnd, TIMER_TICK, 250, None);
}

unsafe fn draw_dark_header(nmcd: &NMCUSTOMDRAW) -> LRESULT {
    match nmcd.dwDrawStage {
        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as LRESULT,
        CDDS_ITEMPREPAINT => {
            let hdc = nmcd.hdc;
            let hbr = CreateSolidBrush(CLR_HEADER);
            FillRect(hdc, &nmcd.rc, hbr);
            DeleteObject(hbr);

            let pen = CreatePen(PS_SOLID as i32, 1, CLR_BORDER);
            let old_pen = SelectObject(hdc, pen);
            MoveToEx(hdc, nmcd.rc.right - 1, nmcd.rc.top + 3, ptr::null_mut());
            LineTo(hdc, nmcd.rc.right - 1, nmcd.rc.bottom - 3);
            MoveToEx(hdc, nmcd.rc.left, nmcd.rc.bottom - 1, ptr::null_mut());
            LineTo(hdc, nmcd.rc.right, nmcd.rc.bottom - 1);
            SelectObject(hdc, old_pen);
            DeleteObject(pen);

            let mut buf = [0u16; 128];
            let mut hdi: HDITEMW = std::mem::zeroed();
            hdi.mask = HDI_TEXT;
            hdi.pszText = buf.as_mut_ptr();
            hdi.cchTextMax = buf.len() as i32;
            SendMessageW(
                nmcd.hdr.hwndFrom,
                HDM_GETITEMW,
                nmcd.dwItemSpec,
                (&mut hdi as *mut HDITEMW) as LPARAM,
            );

            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, CLR_TEXT);
            let mut tr = nmcd.rc;
            tr.left += 8;
            tr.right -= 4;
            DrawTextW(hdc, buf.as_ptr(), -1, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            CDRF_SKIPDEFAULT as LRESULT
        }
        _ => CDRF_DODEFAULT as LRESULT,
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            init_ui(hwnd);
            0
        }
        WM_SIZE => {
            if let Some(ui) = UI.get() {
                let w = (lp & 0xFFFF) as i16 as i32;
                let h = ((lp >> 16) & 0xFFFF) as i16 as i32;
                ui.layout(w, h);
            }
            0
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lp as *mut MINMAXINFO);
            mmi.ptMinTrackSize.x = 760;
            mmi.ptMinTrackSize.y = 560;
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wp as HDC;
            let ctrl = lp as HWND;
            let mut color = CLR_TEXT;
            let mut bg = ptr::null_mut();
            if let Some(ui) = UI.get() {
                if ctrl == ui.ctrl(IDC_LOG) {
                    bg = ui.surface_brush as HBRUSH;
                    SetBkColor(hdc, CLR_SURFACE);
                } else {
                    bg = ui.bg_brush as HBRUSH;
                    SetBkColor(hdc, CLR_BG);
                    if ctrl == ui.ctrl(IDC_STATUS)
                        || ctrl == ui.ctrl(IDC_GAME_ID)
                        || ctrl == ui.ctrl(IDC_HINT)
                        || ctrl == ui.ctrl(IDC_SET_POLICY_NOTE)
                    {
                        color = CLR_MUTED;
                    } else if ctrl == ui.ctrl(IDC_EXE_NOTE) || ctrl == ui.ctrl(IDC_BANNER_VER) {
                        color = CLR_AMBER;
                    } else if ctrl == ui.ctrl(IDC_RPC_STATUS) {
                        color = CLR_GREEN;
                    }
                }
            }
            SetTextColor(hdc, color);
            bg as LRESULT
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let hdc = wp as HDC;
            SetTextColor(hdc, CLR_TEXT);
            SetBkColor(hdc, CLR_SURFACE);
            UI.get().map(|u| u.surface_brush).unwrap_or(0) as LRESULT
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            if id == IDC_SEARCH && code == EN_CHANGE && SUPPRESS_NOTIFY.load(Ordering::SeqCst) {
                return 0;
            }

            if id == IDC_LOAD_FILE {
                if let Some(path) = open_file_dialog(hwnd) {
                    let query = UI.get().map(|u| get_text(u.ctrl(IDC_SEARCH))).unwrap_or_default();
                    match load_game_file(&path, true) {
                        Ok(games) => {
                            let fname = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file")
                                .to_string();
                            let mut effects = Vec::new();
                            STATE.with(|c| {
                                if let Some(st) = c.borrow_mut().as_mut() {
                                    st.set_games(games, &format!("file {fname}"), &query, &mut effects);
                                }
                            });
                            apply_effects(effects);
                        }
                        Err(e) => {
                            let msg = to_wide(&format!("Could not read that file:\n{e}"));
                            let cap = to_wide("QuestStub");
                            MessageBoxW(hwnd, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
                        }
                    }
                }
                return 0;
            }

            if id == IDC_OPEN_GAMES {
                let games_dir = STATE.with(|c| {
                    c.borrow().as_ref().map(|st| st.games_dir.clone())
                });
                if let Some(dir) = games_dir {
                    let _ = std::fs::create_dir_all(&dir);
                    let verb = to_wide("open");
                    let path_w = to_wide(&dir.to_string_lossy());
                    ShellExecuteW(
                        hwnd,
                        verb.as_ptr(),
                        path_w.as_ptr(),
                        ptr::null(),
                        ptr::null(),
                        SW_SHOWNORMAL,
                    );
                }
                return 0;
            }

            let mut effects = Vec::new();
            let ui = UI.get();
            STATE.with(|c| {
                let mut borrow = c.borrow_mut();
                let Some(st) = borrow.as_mut() else { return; };
                match (id, code) {
                    (IDC_SEARCH, EN_CHANGE) => {
                        let q = ui.map(|u| get_text(u.ctrl(IDC_SEARCH))).unwrap_or_default();
                        st.refresh_list(&q, None, &mut effects);
                    }
                    (IDC_GO, _) => {
                        let raw_gid = ui.map(|u| get_text(u.ctrl(IDC_ID_INPUT))).unwrap_or_default();
                        st.go_id(&raw_gid, &mut effects);
                    }
                    (IDC_RELOAD, _) => st.reload_list(true, &mut effects),
                    (IDC_START, _) => {
                        if let Some(u) = ui {
                            let cb = u.ctrl(IDC_EXE_COMBO);
                            let idx = SendMessageW(cb, CB_GETCURSEL, 0, 0) as isize;
                            let txt = get_text(cb);
                            st.start_selected(idx, &txt, &mut effects);
                        }
                    }
                    (IDC_TAB_GAMES, _) => effects.push(UiEffect::SetActiveTab(false)),
                    (IDC_TAB_SETTINGS, _) => effects.push(UiEffect::SetActiveTab(true)),
                    (IDC_BTN_UPDATE, _) | (IDC_SET_APPLY_BTN, _) => {
                        let (url, ver) = st
                            .latest_policy
                            .as_ref()
                            .map(|p| (p.release_url.clone(), p.latest_version.clone()))
                            .unwrap_or_else(|| (DEFAULT_RELEASE_DOWNLOAD.to_string(), "latest".to_string()));
                        st.begin_self_update(&url, &ver, &mut effects);
                    }
                    (IDC_SET_CHECK_BTN, _) => {
                        st.push_log("Checking server for updates...", &mut effects);
                        st.trigger_manual_access_check();
                    }
                    (IDC_SET_AUTO_CHK, _) => {
                        let checked = ui
                            .map(|u| SendMessageW(u.ctrl(IDC_SET_AUTO_CHK), BM_GETCHECK, 0, 0) == 1)
                            .unwrap_or(true);
                        st.app_settings.auto_update = checked;
                        let _ = save_settings(&st.settings_file, &st.app_settings);
                        st.push_log(
                            if checked {
                                "Auto-update enabled."
                            } else {
                                "Auto-update disabled (updates remain mandatory after 2 days)."
                            },
                            &mut effects,
                        );
                        if let Some(p) = st.latest_policy.clone() {
                            st.apply_update_policy(&p, &mut effects);
                        }
                    }
                    (IDC_COPY_ID, _) | (IDC_SET_COPY_BTN, _) => {
                        copy_to_clipboard(hwnd, &st.device_id);
                        st.push_log(&format!("Copied Device ID: {}", st.device_id), &mut effects);
                    }
                    (IDC_RPC, _) => {
                        if st.rpc_busy {
                            return;
                        }
                        if st.rpc.active() {
                            let name = st.rpc.game_name.clone().unwrap_or_default();
                            st.rpc.stop();
                            st.push_rpc_ui(&mut effects);
                            st.push_log(&format!("Stopped Discord RPC ({name})."), &mut effects);
                        } else if !st.start_allowed() {
                            st.push_log("Access and update checks must pass before starting RPC.", &mut effects);
                        } else if let Some(g) = st.selected.clone() {
                            st.rpc_busy = true;
                            st.push_rpc_ui(&mut effects);
                            start_rpc_async(hwnd, g.id, g.name, st.tx.clone());
                        }
                    }
                    (IDC_STOP_SEL, _) => {
                        let sel = ui
                            .map(|u| SendMessageW(u.ctrl(IDC_RUN_LIST), LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM))
                            .unwrap_or(-1);
                        st.stop_selected(sel, &mut effects);
                    }
                    (IDC_STOP_ALL, _) => st.stop_all(&mut effects),
                    (IDC_CLEANUP, _) => st.cleanup(&mut effects),
                    _ => {}
                }
            });
            apply_effects(effects);
            0
        }
        WM_NOTIFY => {
            let nm = &*(lp as *const NMHDR);
            if nm.code == NM_CUSTOMDRAW {
                if let Some(ui) = UI.get() {
                    let from = nm.hwndFrom as usize;
                    if from == ui.hdr_game || from == ui.hdr_run {
                        let nmcd = &*(lp as *const NMCUSTOMDRAW);
                        return draw_dark_header(nmcd);
                    }
                }
            }
            if SUPPRESS_NOTIFY.load(Ordering::SeqCst) {
                return 0;
            }
            if nm.idFrom == IDC_GAME_LIST as usize && nm.code == LVN_ITEMCHANGED {
                let nmlv = &*(lp as *const NMLISTVIEW);
                if (nmlv.uChanged & LVIF_STATE) != 0 && (nmlv.uNewState & LVIS_SELECTED) != 0 {
                    let mut effects = Vec::new();
                    STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            st.apply_selection(nmlv.iItem as usize, &mut effects);
                        }
                    });
                    apply_effects(effects);
                }
            }
            0
        }
        WM_APP_WORKER => {
            let query = UI.get().map(|u| get_text(u.ctrl(IDC_SEARCH))).unwrap_or_default();
            let mut effects = Vec::new();
            STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    if let Some(rpc) = RPC_HANDOFF.lock().unwrap().take() {
                        st.rpc = rpc;
                    }
                    st.drain_worker(&query, &mut effects);
                }
            });
            apply_effects(effects);
            0
        }
        WM_TIMER => {
            if wp == TIMER_TICK {
                let mut effects = Vec::new();
                STATE.with(|c| {
                    if let Some(st) = c.borrow_mut().as_mut() {
                        st.tick(&mut effects);
                    }
                });
                apply_effects(effects);
            }
            0
        }
        WM_CLOSE => {
            let should_prompt = STATE.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|st| !st.runner.running.is_empty() || st.rpc.active())
                    .unwrap_or(false)
            });
            if should_prompt {
                let msg = to_wide("Stop all running stubs and quit?");
                let cap = to_wide("QuestStub");
                if MessageBoxW(hwnd, msg.as_ptr(), cap.as_ptr(), MB_YESNO | MB_ICONQUESTION) != IDYES {
                    return 0;
                }
                STATE.with(|c| {
                    if let Some(st) = c.borrow_mut().as_mut() {
                        st.runner.stop_all();
                        st.rpc.stop();
                    }
                });
            }
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_TICK);
            STATE.with(|c| {
                if let Some(st) = c.borrow_mut().take() {
                    st.access_stop.store(true, Ordering::Relaxed);
                }
            });
            let old = LOGO_HBITMAP.swap(0, Ordering::SeqCst);
            if old != 0 {
                DeleteObject(old as HGDIOBJ);
            }
            if let Some(ui) = UI.get() {
                DeleteObject(ui.font_regular as HGDIOBJ);
                DeleteObject(ui.font_bold as HGDIOBJ);
                DeleteObject(ui.bg_brush as HGDIOBJ);
                DeleteObject(ui.surface_brush as HGDIOBJ);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    unsafe {
        enable_dark_app();
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);

        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide("QuestStubMainWindow");
        let title_w = to_wide("QuestStub");
        let bg_brush = CreateSolidBrush(CLR_BG);
        let icon = LoadIconW(hinst, 1usize as *const u16);

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: if icon.is_null() { LoadIconW(ptr::null_mut(), IDI_APPLICATION) } else { icon },
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: bg_brush,
            lpszMenuName: ptr::null(),
            lpszClassName: cls_w.as_ptr(),
        };
        if RegisterClassW(&wc) == 0 {
            return;
        }

        let hwnd = CreateWindowExW(
            0,
            cls_w.as_ptr(),
            title_w.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            660,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &mut msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
