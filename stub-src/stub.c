/*
 * stub.c - placeholder process used by QuestStub.
 *
 * It does nothing except show a small window and wait. QuestStub copies this
 * program to games/<application id>/<exe name> so that a process with the
 * expected executable name exists while it runs.
 *
 * Usage:  stub.exe --title "Window title"
 * Close the window to exit.
 *
 * Build (MinGW-w64):
 *   x86_64-w64-mingw32-gcc -Os -s -mwindows -municode -o stub.exe stub.c -luser32 -lgdi32 -lshell32
 * Build (MSVC, Developer Command Prompt):
 *   cl /O1 /W3 /Fe:stub.exe stub.c user32.lib gdi32.lib shell32.lib /link /SUBSYSTEM:WINDOWS
 */
#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <shellapi.h>

#define TITLE_MAX 200

static wchar_t g_title[TITLE_MAX] = L"QuestStub";

static LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
    switch (msg) {
    case WM_PAINT: {
        PAINTSTRUCT ps;
        HDC dc = BeginPaint(hwnd, &ps);
        RECT r, r2;
        GetClientRect(hwnd, &r);
        r.left += 12;
        r.right -= 12;
        r.top += 16;
        r2 = r;
        r2.top += 40;
        SetBkMode(dc, TRANSPARENT);
        SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
        DrawTextW(dc, g_title, -1, &r, DT_CENTER | DT_WORDBREAK);
        DrawTextW(dc, L"Placeholder process created by QuestStub.\nClose this window to stop it.",
                  -1, &r2, DT_CENTER | DT_WORDBREAK);
        EndPaint(hwnd, &ps);
        return 0;
    }
    case WM_CLOSE:
        DestroyWindow(hwnd);
        return 0;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

int WINAPI wWinMain(HINSTANCE hInst, HINSTANCE hPrev, PWSTR cmd, int show)
{
    int argc = 0;
    LPWSTR *argv = CommandLineToArgvW(GetCommandLineW(), &argc);
    (void)hPrev; (void)cmd; (void)show;

    if (argv) {
        for (int i = 1; i + 1 < argc; i++) {
            if (lstrcmpiW(argv[i], L"--title") == 0) {
                lstrcpynW(g_title, argv[i + 1], TITLE_MAX);
                break;
            }
        }
        LocalFree(argv);
    }

    WNDCLASSW wc;
    ZeroMemory(&wc, sizeof(wc));
    wc.lpfnWndProc = WndProc;
    wc.hInstance = hInst;
    wc.hCursor = LoadCursorW(NULL, IDC_ARROW);
    wc.hIcon = LoadIconW(NULL, IDI_APPLICATION);
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszClassName = L"QuestStubWindow";
    if (!RegisterClassW(&wc)) return 1;

    HWND hwnd = CreateWindowExW(0, wc.lpszClassName, g_title,
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT, CW_USEDEFAULT, 380, 170, NULL, NULL, hInst, NULL);
    if (!hwnd) return 2;

    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    UpdateWindow(hwnd);

    MSG m;
    while (GetMessageW(&m, NULL, 0, 0) > 0) {
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
    return (int)m.wParam;
}
