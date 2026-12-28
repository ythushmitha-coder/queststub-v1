#![windows_subsystem = "windows"]

use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static TITLE_WIDE: OnceLock<Vec<u16>> = OnceLock::new();

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut r = std::mem::zeroed::<RECT>();
            GetClientRect(hwnd, &mut r);
            r.left += 12;
            r.right -= 12;
            r.top += 16;
            let mut r2 = r;
            r2.top += 40;
            SetBkMode(dc, TRANSPARENT as i32);
            SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
            let title = TITLE_WIDE.get().unwrap();
            DrawTextW(
                dc,
                title.as_ptr(),
                -1,
                &mut r,
                DT_CENTER | DT_WORDBREAK,
            );
            let sub = to_wide("Placeholder process created by QuestStub.\nClose this window to stop it.");
            DrawTextW(
                dc,
                sub.as_ptr(),
                -1,
                &mut r2,
                DT_CENTER | DT_WORDBREAK,
            );
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    let mut title = String::from("QuestStub");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg.eq_ignore_ascii_case("--title") {
            if let Some(val) = args.next() {
                let clipped: String = val.chars().take(199).collect();
                if !clipped.is_empty() {
                    title = clipped;
                }
            }
            break;
        }
    }
    let title_w = to_wide(&title);
    let _ = TITLE_WIDE.set(title_w.clone());

    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide("QuestStubWindow");
        let icon = LoadIconW(hinst, 1 as *const u16);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: if icon.is_null() { LoadIconW(ptr::null_mut(), IDI_APPLICATION) } else { icon },
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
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
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            380,
            170,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        UpdateWindow(hwnd);

        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
