#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::thread;

use queststub_core::gamelist::WinHttpTransport;
use queststub_core::{
    check_access, device_id_hash, download_url_with_progress, parse_sha256_manifest, sha256_hex,
    DEFAULT_BANLIST_URL,
};
use windows::core::{Interface, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FileOpenDialog, IFileOpenDialog, IShellLinkW,
    SHGetKnownFolderPath, ShellLink, FOS_PICKFOLDERS, KNOWN_FOLDER_FLAG,
};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static APP_LOGO_PNG: &[u8] = include_bytes!("../../../../Assets/questlogo.png");

const DEFAULT_RELEASE_BASE: &str = match option_env!("QUESTSTUB_RELEASE_BASE") {
    Some(v) => v,
    None => "https://github.com/ythushmitha-coder/queststub-v1/releases/latest/download",
};

const UNINSTALL_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\QuestStub";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WM_APP_PROGRESS: u32 = WM_APP + 10;

const CLIENT_W: i32 = 840;
const CLIENT_H: i32 = 590;
const SIDEBAR_W: i32 = 276;

// Win32 COLORREF (0x00BBGGRR)
const CLR_SIDEBAR: u32 = 0x000A_0C08; // #080C0A
const CLR_BG: u32 = 0x000F_110D;      // #0D110F
const CLR_INPUT: u32 = 0x0015_1914;   // #141915
const CLR_BTN: u32 = 0x001B_201A;     // #1A201B
const CLR_BTN_HOV: u32 = 0x0024_2C23; // #232C24
const CLR_BORDER: u32 = 0x002C_3429;  // #29342C
const CLR_EMERALD: u32 = 0x006C_D61F; // #1FD66C
const CLR_EMERALD_HOV: u32 = 0x007C_EA2B;
const CLR_TEXT: u32 = 0x00F3_F5F2;    // #F2F5F3
const CLR_MUTED: u32 = 0x0094_9B8E;   // #8E9B94
const CLR_DARK_TEXT: u32 = 0x000E_1A09;

const IDC_EDIT_DIR: i32 = 204;
const IDC_BROWSE: i32 = 205;
const IDC_CHK_DESKTOP: i32 = 206;
const IDC_CHK_STARTMENU: i32 = 207;
const IDC_CHK_LAUNCH: i32 = 208;
const IDC_INSTALL: i32 = 211;
const IDC_CANCEL: i32 = 212;

enum SetupMsg {
    Progress { pct: i32, status: String },
    Done { launched: bool, install_dir: PathBuf },
    Failed(String),
}

struct SetupUi {
    backdrop: isize,
    bg_brush: isize,
    input_brush: isize,
    font_title: isize,
    font_brand: isize,
    font_bold: isize,
    font_regular: isize,
    font_small: isize,
    edit_dir: usize,
    btn_browse: usize,
    chk_desktop: usize,
    chk_startmenu: usize,
    chk_launch: usize,
    btn_install: usize,
}

unsafe impl Send for SetupUi {}
unsafe impl Sync for SetupUi {}

struct SetupRuntime {
    installing: bool,
    progress_pct: i32,
    status_text: String,
    desktop_checked: bool,
    startmenu_checked: bool,
    launch_checked: bool,
    hover_id: i32,
    source_base: String,
    banlist_url: String,
    tx: Sender<SetupMsg>,
    rx: Receiver<SetupMsg>,
}

static UI: OnceLock<SetupUi> = OnceLock::new();

thread_local! {
    static RT: RefCell<Option<SetupRuntime>> = const { RefCell::new(None) };
    static BTN_ORIG_PROCS: RefCell<HashMap<usize, isize>> = RefCell::new(HashMap::new());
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

fn msg_box(hwnd: HWND, text: &str, flags: u32) -> i32 {
    let t = to_wide(text);
    let c = to_wide("QuestStub Setup");
    unsafe { MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), flags) }
}

fn default_install_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("Programs").join("QuestStub")
    } else if let Ok(profile) = std::env::var("USERPROFILE") {
        PathBuf::from(profile).join("QuestStub")
    } else {
        PathBuf::from(r"C:\QuestStub")
    }
}

fn normalize_source_base(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

fn resolve_release_base(args: &[String]) -> String {
    let mut i = 1;
    while i < args.len() {
        if args[i].eq_ignore_ascii_case("--source") && i + 1 < args.len() {
            return normalize_source_base(&args[i + 1]);
        }
        if args[i].eq_ignore_ascii_case("--repo") && i + 1 < args.len() {
            let repo = args[i + 1]
                .trim()
                .trim_start_matches("https://github.com/")
                .trim_start_matches("http://github.com/")
                .trim_end_matches(".git")
                .trim_matches('/');
            return format!("https://github.com/{repo}/releases/latest/download");
        }
        i += 1;
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cfg = dir.join("installer-source.txt");
            if let Ok(txt) = fs::read_to_string(cfg) {
                let first = txt.lines().find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
                if let Some(line) = first {
                    return normalize_source_base(line);
                }
            }
        }
    }

    normalize_source_base(DEFAULT_RELEASE_BASE)
}

fn resolve_banlist_url(args: &[String]) -> String {
    let mut i = 1;
    while i < args.len() {
        if args[i].eq_ignore_ascii_case("--banlist") && i + 1 < args.len() {
            return args[i + 1].trim().to_string();
        }
        i += 1;
    }
    std::env::var("QUESTSTUB_BANLIST_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BANLIST_URL.to_string())
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0.cast()));
        s.map(PathBuf::from)
    }
}

fn create_shortcut(lnk_path: &Path, target: &Path, work_dir: &Path, desc: &str) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("ShellLink error: {e}"))?;
        let target_w = to_wide(&target.to_string_lossy());
        let dir_w = to_wide(&work_dir.to_string_lossy());
        let desc_w = to_wide(desc);
        link.SetPath(PCWSTR(target_w.as_ptr())).map_err(|e| e.to_string())?;
        link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr())).map_err(|e| e.to_string())?;
        link.SetDescription(PCWSTR(desc_w.as_ptr())).map_err(|e| e.to_string())?;
        link.SetIconLocation(PCWSTR(target_w.as_ptr()), 0).map_err(|e| e.to_string())?;

        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let lnk_w = to_wide(&lnk_path.to_string_lossy());
        pf.Save(PCWSTR(lnk_w.as_ptr()), true).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn write_uninstall_reg(install_dir: &Path) -> Result<(), String> {
    let key_w = to_wide(UNINSTALL_REG_KEY);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, key_w.as_ptr(), &mut hkey) };
    if rc != 0 {
        return Err(format!("RegCreateKeyW failed ({rc})"));
    }

    let set_sz = |name: &str, val: &str| -> Result<(), String> {
        let name_w = to_wide(name);
        let val_w = to_wide(val);
        let bytes = unsafe {
            std::slice::from_raw_parts(val_w.as_ptr().cast::<u8>(), val_w.len() * 2)
        };
        let r = unsafe {
            RegSetValueExW(hkey, name_w.as_ptr(), 0, REG_SZ, bytes.as_ptr(), bytes.len() as u32)
        };
        if r != 0 {
            Err(format!("RegSetValueExW({name}) failed ({r})"))
        } else {
            Ok(())
        }
    };

    let set_dword = |name: &str, val: u32| -> Result<(), String> {
        let name_w = to_wide(name);
        let bytes = val.to_le_bytes();
        let r = unsafe {
            RegSetValueExW(hkey, name_w.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4)
        };
        if r != 0 {
            Err(format!("RegSetValueExW({name}) failed ({r})"))
        } else {
            Ok(())
        }
    };

    let exe_path = install_dir.join("QuestStub.exe");
    let uninst_path = install_dir.join("Uninstall.exe");
    let res = (|| {
        set_sz("DisplayName", "QuestStub")?;
        set_sz("DisplayVersion", "1.0.0")?;
        set_sz("InstallLocation", &install_dir.to_string_lossy())?;
        set_sz("DisplayIcon", &format!("{},0", exe_path.display()))?;
        set_sz("UninstallString", &format!("\"{}\" --uninstall", uninst_path.display()))?;
        set_dword("NoModify", 1)?;
        set_dword("NoRepair", 1)?;
        Ok(())
    })();

    unsafe {
        RegCloseKey(hkey);
    }
    res
}

fn delete_uninstall_reg() {
    let key_w = to_wide(UNINSTALL_REG_KEY);
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, key_w.as_ptr());
    }
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.2} MB", (bytes as f64) / (1024.0 * 1024.0))
}

fn download_release_file(
    base_url: &str,
    filename: &str,
    expected_sha256: Option<&str>,
    pct_start: i32,
    pct_span: i32,
    mut on_progress: impl FnMut(i32, String),
) -> Result<Vec<u8>, String> {
    let url = format!("{base_url}/{filename}");
    on_progress(pct_start, format!("Connecting to download {filename}..."));

    let (status, bytes) = download_url_with_progress(&url, |got, total| {
        let frac = match total {
            Some(t) if t > 0 => (got as f64 / t as f64).min(1.0),
            _ => 0.5,
        };
        let pct = pct_start + ((frac * pct_span as f64) as i32);
        let msg = match total {
            Some(t) if t > 0 => format!("Downloading {filename} ({} / {})...", fmt_mb(got), fmt_mb(t)),
            _ => format!("Downloading {filename} ({})...", fmt_mb(got)),
        };
        on_progress(pct, msg);
    })
    .map_err(|e| format!("Failed downloading {filename}: {e}"))?;

    if status != 200 {
        return Err(format!("Server returned HTTP {status} for {filename} ({url})"));
    }
    if bytes.len() < 1024 || !bytes.starts_with(b"MZ") {
        return Err(format!("Downloaded {filename} is not a valid Windows executable"));
    }
    if let Some(expected) = expected_sha256 {
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "SHA-256 verification failed for {filename} (expected {expected}, got {actual})"
            ));
        }
    }
    Ok(bytes)
}

fn perform_install(
    source_base: &str,
    banlist_url: &str,
    install_dir: &Path,
    desktop_shortcut: bool,
    startmenu_shortcut: bool,
    launch_after: bool,
    mut on_progress: impl FnMut(i32, String),
) -> Result<(), String> {
    if source_base.contains("OWNER/REPO") || (!source_base.starts_with("https://") && !source_base.starts_with("http://127.0.0.1")) {
        return Err(
            "No release server URL configured. Rebuild with QUESTSTUB_RELEASE_BASE=https://github.com/<owner>/<repo>/releases/latest/download or pass --repo <owner/repo>."
                .to_string(),
        );
    }

    on_progress(2, "Verifying access...".to_string());
    let dev_id = device_id_hash();
    check_access(banlist_url, &dev_id, env!("CARGO_PKG_VERSION"), &WinHttpTransport)
        .map_err(|e| format!("{e}\n\nDevice ID: {dev_id}"))?;

    on_progress(5, "Checking release checksums...".to_string());
    let mut checksums: HashMap<String, String> = HashMap::new();
    if let Ok((200, raw)) = download_url_with_progress(&format!("{source_base}/checksums.sha256"), |_, _| {}) {
        if let Ok(txt) = String::from_utf8(raw) {
            for (name, hex) in parse_sha256_manifest(&txt) {
                checksums.insert(name, hex);
            }
        }
    }

    let app_bytes = download_release_file(
        source_base,
        "QuestStub.exe",
        checksums.get("QuestStub.exe").map(String::as_str),
        10,
        50,
        &mut on_progress,
    )?;

    let stub_bytes = download_release_file(
        source_base,
        "stub.exe",
        checksums.get("stub.exe").map(String::as_str),
        60,
        22,
        &mut on_progress,
    )?;

    on_progress(85, "Writing application files...".to_string());
    fs::create_dir_all(install_dir)
        .map_err(|e| format!("Could not create {}: {e}", install_dir.display()))?;

    let dst_app = install_dir.join("QuestStub.exe");
    let dst_stub = install_dir.join("stub.exe");
    let dst_uninst = install_dir.join("Uninstall.exe");

    fs::write(&dst_app, &app_bytes).map_err(|e| format!("Could not write QuestStub.exe: {e}"))?;
    fs::write(&dst_stub, &stub_bytes).map_err(|e| format!("Could not write stub.exe: {e}"))?;

    if let Ok(self_exe) = std::env::current_exe() {
        if self_exe != dst_uninst {
            fs::copy(&self_exe, &dst_uninst)
                .map_err(|e| format!("Could not write Uninstall.exe: {e}"))?;
        }
    }

    on_progress(93, "Creating shortcuts & Windows registration...".to_string());
    if desktop_shortcut {
        if let Some(desktop) = known_folder(&FOLDERID_Desktop) {
            create_shortcut(
                &desktop.join("QuestStub.lnk"),
                &dst_app,
                install_dir,
                "Run placeholder processes for Discord Quests",
            )?;
        }
    }
    if startmenu_shortcut {
        if let Some(programs) = known_folder(&FOLDERID_Programs) {
            let folder = programs.join("QuestStub");
            create_shortcut(
                &folder.join("QuestStub.lnk"),
                &dst_app,
                install_dir,
                "Run placeholder processes for Discord Quests",
            )?;
            create_shortcut(
                &folder.join("Uninstall QuestStub.lnk"),
                &dst_uninst,
                install_dir,
                "Uninstall QuestStub",
            )?;
        }
    }

    write_uninstall_reg(install_dir)?;
    on_progress(100, "Installation complete!".to_string());

    if launch_after {
        Command::new(&dst_app)
            .current_dir(install_dir)
            .spawn()
            .map_err(|e| format!("Installed, but failed to launch QuestStub.exe: {e}"))?;
    }
    Ok(())
}

fn perform_uninstall(silent: bool) {
    let Ok(self_exe) = std::env::current_exe() else {
        return;
    };
    let install_dir = self_exe
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    if !silent {
        let prompt = format!(
            "Uninstall QuestStub and remove files from:\n{}\n\nContinue?",
            install_dir.display()
        );
        if msg_box(ptr::null_mut(), &prompt, MB_YESNO | MB_ICONQUESTION) != IDYES {
            return;
        }
    }

    if let Some(desktop) = known_folder(&FOLDERID_Desktop) {
        let _ = fs::remove_file(desktop.join("QuestStub.lnk"));
    }
    if let Some(programs) = known_folder(&FOLDERID_Programs) {
        let _ = fs::remove_dir_all(programs.join("QuestStub"));
    }
    delete_uninstall_reg();

    for f in [
        "QuestStub.exe",
        "stub.exe",
        "gamelist-cache.json",
        "gamelist-cache-parsed.json",
        "gamelist-cache-meta.json",
    ] {
        let _ = fs::remove_file(install_dir.join(f));
    }
    let _ = fs::remove_dir_all(install_dir.join("icons"));
    let _ = fs::remove_dir_all(install_dir.join("games"));

    if self_exe
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase().starts_with("uninstall"))
        .unwrap_or(false)
    {
        let raw_cmd = format!(
            "/C \"ping -n 3 127.0.0.1 >nul & rmdir /S /Q \"{}\"\"",
            install_dir.display()
        );
        let _ = Command::new("cmd.exe")
            .raw_arg(&raw_cmd)
            .current_dir(std::env::temp_dir())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    if !silent {
        msg_box(
            ptr::null_mut(),
            "QuestStub has been uninstalled.",
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn browse_folder(hwnd: HWND, current: &str) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS).ok()?;
        if !current.is_empty() {
            let cur_w = to_wide(current);
            if let Ok(item) = windows::Win32::UI::Shell::SHCreateItemFromParsingName::<
                _,
                _,
                windows::Win32::UI::Shell::IShellItem,
            >(PCWSTR(cur_w.as_ptr()), None)
            {
                let _ = dlg.SetFolder(&item);
            }
        }
        if dlg.Show(Some(windows::Win32::Foundation::HWND(hwnd.cast()))).is_err() {
            return None;
        }
        let item = dlg.GetResult().ok()?;
        let pwstr = item.GetDisplayName(windows::Win32::UI::Shell::SIGDN_FILESYSPATH).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0.cast()));
        s.map(PathBuf::from)
    }
}

// ---------------------------------------------------------------------------
// Software rasterizer for sleek dark emerald backdrop + logo + badges
// ---------------------------------------------------------------------------
fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_len = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_len];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    Some((info.width, info.height, data.to_vec()))
}

struct Canvas {
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            bgra: vec![0u8; w * h * 4],
        }
    }

    fn blend_px(&mut self, x: i32, y: i32, r: f32, g: f32, b: f32, a: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || a <= 0.0 {
            return;
        }
        let a = a.clamp(0.0, 1.0);
        let off = ((y as usize) * self.w + (x as usize)) * 4;
        let ob = self.bgra[off] as f32;
        let og = self.bgra[off + 1] as f32;
        let or = self.bgra[off + 2] as f32;
        self.bgra[off] = (b * a + ob * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
        self.bgra[off + 1] = (g * a + og * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
        self.bgra[off + 2] = (r * a + or * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
        self.bgra[off + 3] = 255;
    }

    fn fill_rect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, r: u8, g: u8, b: u8) {
        for y in y0..y1.min(self.h) {
            for x in x0..x1.min(self.w) {
                let off = (y * self.w + x) * 4;
                self.bgra[off] = b;
                self.bgra[off + 1] = g;
                self.bgra[off + 2] = r;
                self.bgra[off + 3] = 255;
            }
        }
    }

    fn draw_ring(&mut self, cx: f32, cy: f32, radius: f32, thick: f32, r: f32, g: f32, b: f32, a: f32) {
        let min_x = (cx - radius - thick - 2.0).floor() as i32;
        let max_x = (cx + radius + thick + 2.0).ceil() as i32;
        let min_y = (cy - radius - thick - 2.0).floor() as i32;
        let max_y = (cy + radius + thick + 2.0).ceil() as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                let dist = (d - radius).abs();
                if dist < thick + 1.0 {
                    let cov = (1.0 - (dist - thick * 0.5).max(0.0)).clamp(0.0, 1.0);
                    self.blend_px(x, y, r, g, b, a * cov);
                }
            }
        }
    }

    fn draw_disc(&mut self, cx: f32, cy: f32, radius: f32, r: f32, g: f32, b: f32, a: f32) {
        let min_x = (cx - radius - 2.0).floor() as i32;
        let max_x = (cx + radius + 2.0).ceil() as i32;
        let min_y = (cy - radius - 2.0).floor() as i32;
        let max_y = (cy + radius + 2.0).ceil() as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, r, g, b, a * cov);
                }
            }
        }
    }

    fn draw_rounded_box(
        &mut self,
        x0: i32,
        y0: i32,
        w: i32,
        h: i32,
        rad: f32,
        fill: (u8, u8, u8, f32),
        border: (u8, u8, u8, f32),
    ) {
        for y in y0..(y0 + h) {
            for x in x0..(x0 + w) {
                let rx = (x as f32) - (x0 as f32) - 0.5;
                let ry = (y as f32) - (y0 as f32) - 0.5;
                let dx = (rx - rad).min((w as f32 - 1.0 - rad) - rx).min(0.0);
                let dy = (ry - rad).min((h as f32 - 1.0 - rad) - ry).min(0.0);
                let dist_in = rad - (dx * dx + dy * dy).sqrt();
                let outer_cov = (dist_in + 0.5).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                if dist_in < 1.2 {
                    self.blend_px(x, y, border.0 as f32, border.1 as f32, border.2 as f32, border.3 * outer_cov);
                } else {
                    self.blend_px(x, y, fill.0 as f32, fill.1 as f32, fill.2 as f32, fill.3 * outer_cov);
                }
            }
        }
    }

    fn blit_png(&mut self, png_bytes: &[u8], dst_x: usize, dst_y: usize, dst_size: usize) {
        let Some((sw, sh, src)) = decode_png_rgba(png_bytes) else { return; };
        for dy in 0..dst_size {
            let sy_f = ((dy as f32) + 0.5) * (sh as f32) / (dst_size as f32) - 0.5;
            let sy0 = sy_f.floor().clamp(0.0, (sh - 1) as f32) as usize;
            let sy1 = (sy0 + 1).min((sh - 1) as usize);
            let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);

            for dx in 0..dst_size {
                let sx_f = ((dx as f32) + 0.5) * (sw as f32) / (dst_size as f32) - 0.5;
                let sx0 = sx_f.floor().clamp(0.0, (sw - 1) as f32) as usize;
                let sx1 = (sx0 + 1).min((sw - 1) as usize);
                let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);

                let s = |x: usize, y: usize| -> [f32; 4] {
                    let o = (y * (sw as usize) + x) * 4;
                    [src[o] as f32, src[o + 1] as f32, src[o + 2] as f32, src[o + 3] as f32]
                };
                let c00 = s(sx0, sy0);
                let c10 = s(sx1, sy0);
                let c01 = s(sx0, sy1);
                let c11 = s(sx1, sy1);
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;
                let r = c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11;
                let g = c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11;
                let b = c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11;
                let a = (c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11) / 255.0;
                self.blend_px((dst_x + dx) as i32, (dst_y + dy) as i32, r, g, b, a);
            }
        }
    }
}

fn build_backdrop_dib() -> HBITMAP {
    let w = CLIENT_W as usize;
    let h = CLIENT_H as usize;
    let mut c = Canvas::new(w, h);

    // Base fills
    c.fill_rect(0, 0, SIDEBAR_W as usize, h, 0x08, 0x0C, 0x0A);
    c.fill_rect(SIDEBAR_W as usize, 0, w, h, 0x0D, 0x11, 0x0F);

    // Radial emerald aura in sidebar behind logo
    let lx = 138.0f32;
    let ly = 114.0f32;
    for y in 0..275 {
        for x in 0..SIDEBAR_W {
            let d = (((x as f32) - lx).powi(2) + ((y as f32) - ly).powi(2)).sqrt();
            let glow = (1.0 - d / 165.0).max(0.0).powf(2.2) * 0.24;
            if glow > 0.002 {
                c.blend_px(x, y, 31.0, 214.0, 108.0, glow);
            }
        }
    }

    // Concentric rings & sparkle dots around logo
    c.draw_ring(lx, ly, 66.0, 1.0, 31.0, 214.0, 108.0, 0.22);
    c.draw_ring(lx, ly, 92.0, 1.0, 31.0, 214.0, 108.0, 0.12);
    c.draw_ring(lx, ly, 122.0, 1.0, 31.0, 214.0, 108.0, 0.07);
    for (dx, dy, rad, a) in [
        (48.0, 56.0, 2.0, 0.55),
        (222.0, 74.0, 1.6, 0.40),
        (210.0, 168.0, 2.2, 0.65),
        (60.0, 174.0, 1.5, 0.35),
        (138.0, 26.0, 1.5, 0.45),
    ] {
        c.draw_disc(dx, dy, rad, 55.0, 235.0, 130.0, a);
    }

    // Blit QuestStub logo (92x92 centered at lx, ly)
    c.blit_png(APP_LOGO_PNG, (lx as usize) - 46, (ly as usize) - 46, 92);

    // Subtle divider between sidebar & right content
    c.fill_rect(SIDEBAR_W as usize, 0, (SIDEBAR_W + 1) as usize, h, 0x18, 0x33, 0x24);

    // 3 Feature circular badges in sidebar
    for cy in [326.0f32, 390.0, 454.0] {
        c.draw_disc(44.0, cy, 16.0, 14.0, 42.0, 26.0, 1.0);
        c.draw_ring(44.0, cy, 16.0, 1.0, 31.0, 214.0, 108.0, 0.35);
    }
    // 1. Shield icon at (44, 326)
    for dy in -6..=6i32 {
        let half_w = if dy <= 1 { 5 } else { (6 - dy).max(1) };
        for dx in -half_w..=half_w {
            c.blend_px(44 + dx, 326 + dy, 31.0, 214.0, 108.0, 0.92);
        }
    }
    // 2. Lightning bolt at (44, 390)
    for dy in -6..=6i32 {
        let (x0, x1) = if dy < 0 {
            (-dy / 2 - 2, -dy / 2 + 1)
        } else if dy == 0 {
            (-3, 3)
        } else {
            (-dy / 2 - 1, -dy / 2 + 2)
        };
        for dx in x0..=x1 {
            c.blend_px(44 + dx, 390 + dy, 31.0, 214.0, 108.0, 0.95);
        }
    }
    // 3. Gear icon at (44, 454)
    c.draw_ring(44.0, 454.0, 4.8, 2.2, 31.0, 214.0, 108.0, 0.95);
    for a in 0..8 {
        let ang = (a as f32) * std::f32::consts::FRAC_PI_4;
        c.draw_disc(44.0 + ang.cos() * 6.8, 454.0 + ang.sin() * 6.8, 1.4, 31.0, 214.0, 108.0, 0.95);
    }

    // Horizontal glowing divider on right side (y = 118)
    for x in 312..804 {
        let t = 1.0 - (((x as f32) - 558.0).abs() / 246.0);
        c.blend_px(x, 118, 31.0, 214.0, 108.0, t.max(0.05) * 0.65);
    }
    c.draw_disc(558.0, 118.0, 3.5, 65.0, 240.0, 140.0, 0.95);

    // Rounded box around Installation Location input (x=312, y=166, w=384, h=38)
    c.draw_rounded_box(312, 166, 384, 38, 7.0, (0x14, 0x19, 0x15, 1.0), (0x29, 0x34, 0x2C, 1.0));

    // "You're in good hands" rounded card (x=312, y=384, w=492, h=116)
    c.draw_rounded_box(312, 384, 492, 116, 10.0, (0x10, 0x19, 0x14, 1.0), (0x1E, 0x45, 0x30, 1.0));
    // Decorative glowing shield platform on right of card + mini shield beside heading
    c.draw_ring(732.0, 444.0, 38.0, 1.2, 31.0, 214.0, 108.0, 0.25);
    c.draw_ring(732.0, 444.0, 25.0, 1.5, 31.0, 214.0, 108.0, 0.45);
    c.draw_disc(732.0, 444.0, 16.0, 31.0, 214.0, 108.0, 0.18);
    for dy in -12..=12i32 {
        let half_w = if dy <= 2 { 10 } else { (13 - dy).max(1) };
        for dx in -half_w..=half_w {
            c.blend_px(732 + dx, 442 + dy, 31.0, 214.0, 108.0, 0.85);
        }
    }
    for dy in -5..=5i32 {
        let half_w = if dy <= 1 { 4 } else { (5 - dy).max(1) };
        for dx in -half_w..=half_w {
            c.blend_px(340 + dx, 412 + dy, 31.0, 214.0, 108.0, 0.95);
        }
    }

    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = CLIENT_W;
        bmi.bmiHeader.biHeight = -CLIENT_H;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hdc = GetDC(ptr::null_mut());
        let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        ReleaseDC(ptr::null_mut(), hdc);
        if !hbmp.is_null() && !bits.is_null() {
            ptr::copy_nonoverlapping(c.bgra.as_ptr(), bits.cast::<u8>(), c.bgra.len());
        }
        hbmp
    }
}

// ---------------------------------------------------------------------------
// Win32 UI painting & owner-draw controls
// ---------------------------------------------------------------------------
unsafe fn enable_dark_app() {
    let dll = to_wide("uxtheme.dll");
    let h = LoadLibraryW(dll.as_ptr());
    if !h.is_null() {
        if let Some(p) = GetProcAddress(h, 135usize as *const u8) {
            let func: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(p);
            func(2);
        }
    }
}

unsafe fn set_dark_title_bar(hwnd: HWND) {
    let dark: i32 = 1;
    if DwmSetWindowAttribute(hwnd, 20, (&dark as *const i32).cast(), 4) != 0 {
        let _ = DwmSetWindowAttribute(hwnd, 19, (&dark as *const i32).cast(), 4);
    }
    // DWMWA_CAPTION_COLOR = 35 (Win11)
    let caption_clr: u32 = CLR_SIDEBAR;
    let _ = DwmSetWindowAttribute(hwnd, 35, (&caption_clr as *const u32).cast(), 4);
}

unsafe fn draw_round_button(dis: &DRAWITEMSTRUCT, hovered: bool, disabled: bool) {
    let id = dis.CtlID as i32;
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let pressed = (dis.itemState & ODS_SELECTED) != 0;

    // Clear background behind rounded corners
    let parent_bg = CreateSolidBrush(CLR_BG);
    FillRect(hdc, &rc, parent_bg);
    DeleteObject(parent_bg);

    let (fill_clr, border_clr, text_clr) = if id == IDC_INSTALL {
        if disabled {
            (0x002B_543C, 0x0033_6648, CLR_MUTED)
        } else if pressed {
            (0x0058_B317, 0x0058_B317, CLR_DARK_TEXT)
        } else if hovered {
            (CLR_EMERALD_HOV, CLR_EMERALD_HOV, CLR_DARK_TEXT)
        } else {
            (CLR_EMERALD, CLR_EMERALD, CLR_DARK_TEXT)
        }
    } else if pressed || hovered {
        (CLR_BTN_HOV, 0x003E_4A3B, CLR_TEXT)
    } else {
        (CLR_BTN, CLR_BORDER, CLR_TEXT)
    };

    let pen = CreatePen(PS_SOLID as i32, 1, border_clr);
    let brush = CreateSolidBrush(fill_clr);
    let old_pen = SelectObject(hdc, pen);
    let old_br = SelectObject(hdc, brush);
    RoundRect(hdc, rc.left, rc.top, rc.right - 1, rc.bottom - 1, 10, 10);
    SelectObject(hdc, old_br);
    SelectObject(hdc, old_pen);
    DeleteObject(brush);
    DeleteObject(pen);

    if let Some(ui) = UI.get() {
        let f = if id == IDC_INSTALL { ui.font_bold } else { ui.font_regular };
        SelectObject(hdc, f as HGDIOBJ);
    }
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, text_clr);
    let label = get_text(dis.hwndItem);
    let w = to_wide(&label);
    let mut tr = rc;
    DrawTextW(hdc, w.as_ptr(), -1, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
}

unsafe fn draw_checkbox(dis: &DRAWITEMSTRUCT, checked: bool) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let bg = CreateSolidBrush(CLR_BG);
    FillRect(hdc, &rc, bg);
    DeleteObject(bg);

    let box_sz = 16;
    let bx0 = rc.left;
    let by0 = rc.top + ((rc.bottom - rc.top - box_sz) / 2);
    let bx1 = bx0 + box_sz;
    let by1 = by0 + box_sz;

    let (fill, border) = if checked {
        (0x001D_3B27, CLR_EMERALD)
    } else {
        (CLR_INPUT, CLR_BORDER)
    };
    let pen = CreatePen(PS_SOLID as i32, 1, border);
    let br = CreateSolidBrush(fill);
    let op = SelectObject(hdc, pen);
    let ob = SelectObject(hdc, br);
    RoundRect(hdc, bx0, by0, bx1, by1, 5, 5);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    DeleteObject(br);
    DeleteObject(pen);

    if checked {
        let ck_pen = CreatePen(PS_SOLID as i32, 2, CLR_EMERALD);
        let ocp = SelectObject(hdc, ck_pen);
        MoveToEx(hdc, bx0 + 3, by0 + 8, ptr::null_mut());
        LineTo(hdc, bx0 + 6, by0 + 12);
        LineTo(hdc, bx0 + 12, by0 + 4);
        SelectObject(hdc, ocp);
        DeleteObject(ck_pen);
    }

    if let Some(ui) = UI.get() {
        SelectObject(hdc, ui.font_regular as HGDIOBJ);
    }
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, CLR_TEXT);
    let label = get_text(dis.hwndItem);
    let w = to_wide(&label);
    let mut tr = RECT {
        left: bx1 + 10,
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
    };
    DrawTextW(hdc, w.as_ptr(), -1, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
}

unsafe fn paint_window(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let Some(ui) = UI.get() else {
        EndPaint(hwnd, &ps);
        return;
    };

    let mem_dc = CreateCompatibleDC(hdc);
    let back_bmp = CreateCompatibleBitmap(hdc, CLIENT_W, CLIENT_H);
    let old_back = SelectObject(mem_dc, back_bmp as HGDIOBJ);

    // Blit pre-rendered backdrop
    let src_dc = CreateCompatibleDC(hdc);
    let old_src = SelectObject(src_dc, ui.backdrop as HGDIOBJ);
    BitBlt(mem_dc, 0, 0, CLIENT_W, CLIENT_H, src_dc, 0, 0, SRCCOPY);
    SelectObject(src_dc, old_src);
    DeleteDC(src_dc);

    SetBkMode(mem_dc, TRANSPARENT as i32);

    // Sidebar text: "QuestStub" centered
    let draw_str = |dc: HDC, font: isize, clr: u32, text: &str, x0: i32, y0: i32, x1: i32, y1: i32, fmt: u32| {
        SelectObject(dc, font as HGDIOBJ);
        SetTextColor(dc, clr);
        let w = to_wide(text);
        let mut r = RECT { left: x0, top: y0, right: x1, bottom: y1 };
        DrawTextW(dc, w.as_ptr(), -1, &mut r, fmt | DT_NOPREFIX);
    };

    // Centered "Quest" + "Stub"
    SelectObject(mem_dc, ui.font_brand as HGDIOBJ);
    let q_w = to_wide("Quest");
    let s_w = to_wide("Stub");
    let mut rq = RECT { left: 0, top: 0, right: 200, bottom: 50 };
    let mut rs = RECT { left: 0, top: 0, right: 200, bottom: 50 };
    DrawTextW(mem_dc, q_w.as_ptr(), -1, &mut rq, DT_CALCRECT);
    DrawTextW(mem_dc, s_w.as_ptr(), -1, &mut rs, DT_CALCRECT);
    let tot_w = (rq.right - rq.left) + (rs.right - rs.left);
    let bx = (SIDEBAR_W - tot_w) / 2;
    draw_str(mem_dc, ui.font_brand, CLR_TEXT, "Quest", bx, 174, bx + (rq.right - rq.left) + 2, 214, DT_LEFT);
    draw_str(mem_dc, ui.font_brand, CLR_EMERALD, "Stub", bx + (rq.right - rq.left), 174, bx + tot_w + 4, 214, DT_LEFT);
    draw_str(mem_dc, ui.font_regular, CLR_MUTED, "Ultimate Questtool", 16, 214, SIDEBAR_W - 16, 236, DT_CENTER);

    // 3 sidebar features
    let features = [
        (308, "Secure & Trusted", "Built with security in mind to\nkeep you safe."),
        (372, "Fast & Lightweight", "Optimized for performance\nand quick setup."),
        (436, "Easy to Use", "Simple installation. Powerful\nexperience."),
    ];
    for (fy, title, desc) in features {
        draw_str(mem_dc, ui.font_bold, CLR_TEXT, title, 72, fy, SIDEBAR_W - 12, fy + 20, DT_LEFT);
        draw_str(mem_dc, ui.font_small, CLR_MUTED, desc, 72, fy + 20, SIDEBAR_W - 12, fy + 56, DT_LEFT | DT_WORDBREAK);
    }
    draw_str(mem_dc, ui.font_small, CLR_MUTED, "\u{00A9} 2026 QuestStub Team", 24, 540, SIDEBAR_W - 16, 565, DT_LEFT);

    // Right header: "Welcome to QuestStub Setup"
    let wx = 312;
    SelectObject(mem_dc, ui.font_title as HGDIOBJ);
    let p1 = to_wide("Welcome to ");
    let p2 = to_wide("QuestStub");
    let mut r1 = RECT { left: 0, top: 0, right: 400, bottom: 50 };
    let mut r2 = RECT { left: 0, top: 0, right: 400, bottom: 50 };
    DrawTextW(mem_dc, p1.as_ptr(), -1, &mut r1, DT_CALCRECT);
    DrawTextW(mem_dc, p2.as_ptr(), -1, &mut r2, DT_CALCRECT);
    let w1 = r1.right - r1.left;
    let w2 = r2.right - r2.left;
    draw_str(mem_dc, ui.font_title, CLR_TEXT, "Welcome to ", wx, 36, wx + w1 + 4, 72, DT_LEFT);
    draw_str(mem_dc, ui.font_title, CLR_EMERALD, "QuestStub", wx + w1, 36, wx + w1 + w2 + 4, 72, DT_LEFT);
    draw_str(mem_dc, ui.font_title, CLR_TEXT, " Setup", wx + w1 + w2, 36, 804, 72, DT_LEFT);

    draw_str(
        mem_dc,
        ui.font_regular,
        CLR_MUTED,
        "This will install QuestStub on your computer.\nIt's recommended to close all other applications before continuing.",
        wx,
        74,
        804,
        112,
        DT_LEFT | DT_WORDBREAK,
    );

    draw_str(mem_dc, ui.font_bold, CLR_TEXT, "Installation Location", wx, 140, 804, 162, DT_LEFT);
    draw_str(mem_dc, ui.font_small, CLR_MUTED, "At least 25 MB of free disk space is required.", wx, 212, 804, 232, DT_LEFT);
    draw_str(mem_dc, ui.font_bold, CLR_TEXT, "Additional Tasks", wx, 246, 804, 268, DT_LEFT);

    // Info card / live progress inside (312, 384, 804, 500)
    let (installing, pct, status) = RT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|r| (r.installing, r.progress_pct, r.status_text.clone()))
            .unwrap_or((false, 0, String::new()))
    });

    if installing {
        // Cover the decorative shield art inside the card cleanly while downloading
        let card_br = CreateSolidBrush(0x0014_1910);
        let card_pen = CreatePen(PS_SOLID as i32, 1, 0x0030_451E);
        let ob = SelectObject(mem_dc, card_br);
        let op = SelectObject(mem_dc, card_pen);
        RoundRect(mem_dc, 312, 384, 804, 500, 14, 14);
        SelectObject(mem_dc, op);
        SelectObject(mem_dc, ob);
        DeleteObject(card_br);
        DeleteObject(card_pen);

        draw_str(mem_dc, ui.font_bold, CLR_EMERALD, "Installing QuestStub...", 336, 404, 780, 428, DT_LEFT);
        draw_str(mem_dc, ui.font_regular, CLR_TEXT, &status, 336, 430, 780, 452, DT_LEFT | DT_END_ELLIPSIS);

        // Sleek emerald progress bar
        let bar_x0 = 336;
        let bar_y0 = 462;
        let bar_x1 = 780;
        let bar_y1 = 476;
        let track_br = CreateSolidBrush(CLR_INPUT);
        let track_pen = CreatePen(PS_SOLID as i32, 1, CLR_BORDER);
        let ob = SelectObject(mem_dc, track_br);
        let op = SelectObject(mem_dc, track_pen);
        RoundRect(mem_dc, bar_x0, bar_y0, bar_x1, bar_y1, 8, 8);
        SelectObject(mem_dc, op);
        SelectObject(mem_dc, ob);
        DeleteObject(track_br);
        DeleteObject(track_pen);

        let fill_w = (((bar_x1 - bar_x0 - 2) as f32) * (pct.clamp(0, 100) as f32) / 100.0) as i32;
        if fill_w > 4 {
            let fbr = CreateSolidBrush(CLR_EMERALD);
            let fpen = CreatePen(PS_SOLID as i32, 1, CLR_EMERALD);
            let ob2 = SelectObject(mem_dc, fbr);
            let op2 = SelectObject(mem_dc, fpen);
            RoundRect(mem_dc, bar_x0 + 1, bar_y0 + 1, bar_x0 + 1 + fill_w, bar_y1 - 1, 7, 7);
            SelectObject(mem_dc, op2);
            SelectObject(mem_dc, ob2);
            DeleteObject(fbr);
            DeleteObject(fpen);
        }
    } else {
        draw_str(mem_dc, ui.font_bold, CLR_EMERALD, "You're in good hands", 354, 404, 675, 426, DT_LEFT);
        draw_str(
            mem_dc,
            ui.font_regular,
            CLR_MUTED,
            "QuestStub is regularly updated and maintained\nto give you the best experience.",
            334,
            432,
            680,
            482,
            DT_LEFT | DT_WORDBREAK,
        );
    }

    BitBlt(hdc, 0, 0, CLIENT_W, CLIENT_H, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_back);
    DeleteObject(back_bmp as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn btn_hover_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let key = hwnd as usize;
    match msg {
        WM_MOUSEMOVE => {
            let id = GetDlgCtrlID(hwnd);
            let changed = RT.with(|c| {
                c.borrow_mut().as_mut().map(|r| {
                    let prev = r.hover_id;
                    r.hover_id = id;
                    prev != id
                }).unwrap_or(false)
            });
            if changed {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                InvalidateRect(hwnd, ptr::null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            RT.with(|c| {
                if let Some(r) = c.borrow_mut().as_mut() {
                    r.hover_id = 0;
                }
            });
            InvalidateRect(hwnd, ptr::null(), 0);
        }
        _ => {}
    }
    let orig = BTN_ORIG_PROCS.with(|m| m.borrow().get(&key).copied());
    if let Some(p) = orig {
        let f: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = std::mem::transmute(p);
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
    ex: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    font: HFONT,
    subclass_hover: bool,
) -> HWND {
    let cls_w = to_wide(cls);
    let txt_w = to_wide(text);
    let ctrl = CreateWindowExW(
        ex,
        cls_w.as_ptr(),
        txt_w.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        w,
        h,
        parent,
        id as HMENU,
        hinst,
        ptr::null(),
    );
    SendMessageW(ctrl, WM_SETFONT, font as WPARAM, 1);
    if subclass_hover {
        let prev = SetWindowLongPtrW(ctrl, GWLP_WNDPROC, btn_hover_proc as *const () as isize);
        if prev != 0 {
            BTN_ORIG_PROCS.with(|m| {
                m.borrow_mut().insert(ctrl as usize, prev);
            });
        }
    }
    ctrl
}

unsafe fn make_font(base: &LOGFONTW, pt_scale_num: i32, pt_scale_den: i32, bold: bool) -> HFONT {
    let mut lf = *base;
    lf.lfHeight = (lf.lfHeight * pt_scale_num) / pt_scale_den;
    lf.lfWeight = if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 };
    lf.lfQuality = CLEARTYPE_QUALITY as u8;
    CreateFontIndirectW(&lf)
}

unsafe fn init_ui(hwnd: HWND, source_base: String, banlist_url: String) {
    set_dark_title_bar(hwnd);
    let hinst = GetModuleHandleW(ptr::null());
    let icon = LoadIconW(hinst, 1usize as *const u16);
    if !icon.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, icon as LPARAM);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, icon as LPARAM);
    }

    let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
    ncm.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
    SystemParametersInfoW(
        SPI_GETNONCLIENTMETRICS,
        ncm.cbSize,
        (&mut ncm as *mut NONCLIENTMETRICSW).cast(),
        0,
    );
    let base_lf = ncm.lfMessageFont;
    let font_regular = make_font(&base_lf, 11, 10, false);
    let font_small = make_font(&base_lf, 95, 100, false);
    let font_bold = make_font(&base_lf, 115, 100, true);
    let font_title = make_font(&base_lf, 18, 10, true);
    let font_brand = make_font(&base_lf, 20, 10, true);

    let bg_brush = CreateSolidBrush(CLR_BG);
    let input_brush = CreateSolidBrush(CLR_INPUT);
    let backdrop = build_backdrop_dib();

    let def_dir = default_install_dir();
    let edit_dir = create_ctrl(
        hwnd,
        hinst,
        "EDIT",
        &def_dir.to_string_lossy(),
        (ES_AUTOHSCROLL as u32) | WS_TABSTOP,
        0,
        322,
        176,
        364,
        20,
        IDC_EDIT_DIR,
        font_regular,
        false,
    );
    let btn_browse = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Browse...",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        708,
        166,
        96,
        38,
        IDC_BROWSE,
        font_regular,
        true,
    );

    let chk_desktop = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Create a desktop shortcut",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        312,
        274,
        280,
        24,
        IDC_CHK_DESKTOP,
        font_regular,
        false,
    );
    let chk_startmenu = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Create a Start Menu shortcut",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        312,
        304,
        280,
        24,
        IDC_CHK_STARTMENU,
        font_regular,
        false,
    );
    let chk_launch = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Start QuestStub after installation",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        312,
        334,
        280,
        24,
        IDC_CHK_LAUNCH,
        font_regular,
        false,
    );

    let _btn_cancel = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Cancel",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        312,
        526,
        98,
        38,
        IDC_CANCEL,
        font_regular,
        true,
    );
    let btn_install = create_ctrl(
        hwnd,
        hinst,
        "BUTTON",
        "Install   >",
        (BS_OWNERDRAW as u32) | WS_TABSTOP,
        0,
        668,
        526,
        136,
        38,
        IDC_INSTALL,
        font_bold,
        true,
    );

    let _ = UI.set(SetupUi {
        backdrop: backdrop as isize,
        bg_brush: bg_brush as isize,
        input_brush: input_brush as isize,
        font_title: font_title as isize,
        font_brand: font_brand as isize,
        font_bold: font_bold as isize,
        font_regular: font_regular as isize,
        font_small: font_small as isize,
        edit_dir: edit_dir as usize,
        btn_browse: btn_browse as usize,
        chk_desktop: chk_desktop as usize,
        chk_startmenu: chk_startmenu as usize,
        chk_launch: chk_launch as usize,
        btn_install: btn_install as usize,
    });

    let (tx, rx) = mpsc::channel();
    RT.with(|c| {
        *c.borrow_mut() = Some(SetupRuntime {
            installing: false,
            progress_pct: 0,
            status_text: String::new(),
            desktop_checked: true,
            startmenu_checked: true,
            launch_checked: true,
            hover_id: 0,
            source_base,
            banlist_url,
            tx,
            rx,
        });
    });
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            let (source_base, banlist_url) = if !cs.lpCreateParams.is_null() {
                let s = &*(cs.lpCreateParams as *const (String, String));
                s.clone()
            } else {
                (DEFAULT_RELEASE_BASE.to_string(), DEFAULT_BANLIST_URL.to_string())
            };
            init_ui(hwnd, source_base, banlist_url);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_window(hwnd);
            0
        }
        WM_CTLCOLOREDIT => {
            let hdc = wp as HDC;
            SetTextColor(hdc, CLR_TEXT);
            SetBkColor(hdc, CLR_INPUT);
            UI.get().map(|u| u.input_brush).unwrap_or(0) as LRESULT
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wp as HDC;
            SetTextColor(hdc, CLR_TEXT);
            SetBkColor(hdc, CLR_BG);
            UI.get().map(|u| u.bg_brush).unwrap_or(0) as LRESULT
        }
        WM_DRAWITEM => {
            let dis = &*(lp as *const DRAWITEMSTRUCT);
            let id = dis.CtlID as i32;
            let (hovered, d, s, l, installing) = RT.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|r| (r.hover_id == id, r.desktop_checked, r.startmenu_checked, r.launch_checked, r.installing))
                    .unwrap_or((false, true, true, true, false))
            });
            match id {
                IDC_CHK_DESKTOP => draw_checkbox(dis, d),
                IDC_CHK_STARTMENU => draw_checkbox(dis, s),
                IDC_CHK_LAUNCH => draw_checkbox(dis, l),
                IDC_BROWSE | IDC_CANCEL | IDC_INSTALL => {
                    let disabled = installing && id == IDC_INSTALL;
                    draw_round_button(dis, hovered, disabled);
                }
                _ => {}
            }
            1
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            match id {
                IDC_CHK_DESKTOP | IDC_CHK_STARTMENU | IDC_CHK_LAUNCH => {
                    RT.with(|c| {
                        if let Some(r) = c.borrow_mut().as_mut() {
                            if r.installing { return; }
                            match id {
                                IDC_CHK_DESKTOP => r.desktop_checked = !r.desktop_checked,
                                IDC_CHK_STARTMENU => r.startmenu_checked = !r.startmenu_checked,
                                IDC_CHK_LAUNCH => r.launch_checked = !r.launch_checked,
                                _ => {}
                            }
                        }
                    });
                    if let Some(ui) = UI.get() {
                        let ctrl = match id {
                            IDC_CHK_DESKTOP => ui.chk_desktop as HWND,
                            IDC_CHK_STARTMENU => ui.chk_startmenu as HWND,
                            _ => ui.chk_launch as HWND,
                        };
                        InvalidateRect(ctrl, ptr::null(), 0);
                    }
                }
                IDC_BROWSE => {
                    if let Some(ui) = UI.get() {
                        let cur = get_text(ui.edit_dir as HWND);
                        if let Some(chosen) = browse_folder(hwnd, &cur) {
                            let final_dir = if chosen
                                .file_name()
                                .and_then(|s| s.to_str())
                                .map(|s| s.eq_ignore_ascii_case("QuestStub"))
                                .unwrap_or(false)
                            {
                                chosen
                            } else {
                                chosen.join("QuestStub")
                            };
                            set_text(ui.edit_dir as HWND, &final_dir.to_string_lossy());
                        }
                    }
                }
                IDC_INSTALL => {
                    let Some(ui) = UI.get() else { return 0; };
                    let dir = PathBuf::from(get_text(ui.edit_dir as HWND).trim());
                    if dir.as_os_str().is_empty() {
                        msg_box(hwnd, "Please choose an install location.", MB_OK | MB_ICONWARNING);
                        return 0;
                    }
                    let start_args = RT.with(|c| {
                        let mut b = c.borrow_mut();
                        let Some(r) = b.as_mut() else { return None; };
                        if r.installing { return None; }
                        r.installing = true;
                        r.progress_pct = 2;
                        r.status_text = "Starting download...".to_string();
                        Some((r.source_base.clone(), r.banlist_url.clone(), r.desktop_checked, r.startmenu_checked, r.launch_checked, r.tx.clone()))
                    });
                    if let Some((source_base, banlist_url, d, s, l, tx)) = start_args {
                        EnableWindow(ui.btn_install as HWND, 0);
                        EnableWindow(ui.btn_browse as HWND, 0);
                        EnableWindow(ui.edit_dir as HWND, 0);
                        InvalidateRect(hwnd, ptr::null(), 0);
                        let hwnd_raw = hwnd as usize;
                        thread::spawn(move || {
                            let res = perform_install(&source_base, &banlist_url, &dir, d, s, l, |pct, status| {
                                let _ = tx.send(SetupMsg::Progress { pct, status });
                                unsafe {
                                    PostMessageW(hwnd_raw as HWND, WM_APP_PROGRESS, 0, 0);
                                }
                            });
                            match res {
                                Ok(()) => {
                                    let _ = tx.send(SetupMsg::Done {
                                        launched: l,
                                        install_dir: dir,
                                    });
                                }
                                Err(e) => {
                                    let _ = tx.send(SetupMsg::Failed(e));
                                }
                            }
                            unsafe {
                                PostMessageW(hwnd_raw as HWND, WM_APP_PROGRESS, 0, 0);
                            }
                        });
                    }
                }
                IDC_CANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_APP_PROGRESS => {
            let msgs: Vec<SetupMsg> = RT.with(|c| {
                c.borrow().as_ref().map(|r| r.rx.try_iter().collect()).unwrap_or_default()
            });
            for m in msgs {
                match m {
                    SetupMsg::Progress { pct, status } => {
                        RT.with(|c| {
                            if let Some(r) = c.borrow_mut().as_mut() {
                                r.progress_pct = pct;
                                r.status_text = status;
                            }
                        });
                        let card = RECT { left: 312, top: 384, right: 804, bottom: 500 };
                        InvalidateRect(hwnd, &card, 0);
                    }
                    SetupMsg::Done { launched, install_dir } => {
                        if !launched {
                            msg_box(
                                hwnd,
                                &format!("QuestStub has been installed to:\n{}", install_dir.display()),
                                MB_OK | MB_ICONINFORMATION,
                            );
                        }
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    SetupMsg::Failed(err) => {
                        RT.with(|c| {
                            if let Some(r) = c.borrow_mut().as_mut() {
                                r.installing = false;
                                r.progress_pct = 0;
                                r.status_text.clear();
                            }
                        });
                        if let Some(ui) = UI.get() {
                            EnableWindow(ui.btn_install as HWND, 1);
                            EnableWindow(ui.btn_browse as HWND, 1);
                            EnableWindow(ui.edit_dir as HWND, 1);
                        }
                        InvalidateRect(hwnd, ptr::null(), 0);
                        msg_box(hwnd, &format!("Installation failed:\n{err}"), MB_OK | MB_ICONERROR);
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            RT.with(|c| {
                c.borrow_mut().take();
            });
            if let Some(ui) = UI.get() {
                DeleteObject(ui.backdrop as HGDIOBJ);
                DeleteObject(ui.bg_brush as HGDIOBJ);
                DeleteObject(ui.input_brush as HGDIOBJ);
                DeleteObject(ui.font_title as HGDIOBJ);
                DeleteObject(ui.font_brand as HGDIOBJ);
                DeleteObject(ui.font_bold as HGDIOBJ);
                DeleteObject(ui.font_regular as HGDIOBJ);
                DeleteObject(ui.font_small as HGDIOBJ);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let args: Vec<String> = std::env::args().collect();
    let exe_is_uninstall = std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase().starts_with("uninstall"))
        })
        .unwrap_or(false);
    let silent = args.iter().any(|a| a.eq_ignore_ascii_case("--silent"));

    if exe_is_uninstall || args.iter().any(|a| a.eq_ignore_ascii_case("--uninstall")) {
        perform_uninstall(silent);
        unsafe { CoUninitialize(); }
        return;
    }

    let source_base = resolve_release_base(&args);
    let banlist_url = resolve_banlist_url(&args);

    if args.iter().any(|a| a.eq_ignore_ascii_case("--install")) {
        let mut dir = default_install_dir();
        let mut i = 1;
        while i < args.len() {
            if args[i].eq_ignore_ascii_case("--dir") && i + 1 < args.len() {
                dir = PathBuf::from(&args[i + 1]);
                i += 2;
                continue;
            }
            i += 1;
        }
        let no_shortcuts = args.iter().any(|a| a.eq_ignore_ascii_case("--no-shortcuts"));
        let no_launch = args.iter().any(|a| a.eq_ignore_ascii_case("--no-launch"));
        if let Err(e) = perform_install(&source_base, &banlist_url, &dir, !no_shortcuts, !no_shortcuts, !no_launch, |_, _| {}) {
            if !silent {
                msg_box(ptr::null_mut(), &e, MB_OK | MB_ICONERROR);
            }
            unsafe { CoUninitialize(); }
            std::process::exit(1);
        }
        unsafe { CoUninitialize(); }
        return;
    }

    unsafe {
        enable_dark_app();
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);

        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide("QuestStubSetupWindowV2");
        let title_w = to_wide("QuestStub Setup");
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
            CoUninitialize();
            return;
        }

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: CLIENT_W,
            bottom: CLIENT_H,
        };
        AdjustWindowRectEx(&mut wr, style, 0, 0);

        let init_params = (source_base, banlist_url);
        let hwnd = CreateWindowExW(
            0,
            cls_w.as_ptr(),
            title_w.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            wr.right - wr.left,
            wr.bottom - wr.top,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            (&init_params as *const (String, String)).cast(),
        );
        if hwnd.is_null() {
            CoUninitialize();
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &mut msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        CoUninitialize();
    }
}
