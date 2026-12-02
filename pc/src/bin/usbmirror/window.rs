//! A plain Win32 window. Discord and OBS can capture it with ordinary window
//! capture. Window messages are collected into a list the main loop drains.
//!
//! The volume slider is a small separate window owned by the viewer, so it
//! stays on top of it but doesn't show up in a capture of the viewer window.

use std::sync::Mutex;

use windows::core::PCWSTR;
use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, GetSysColorBrush, MonitorFromPoint, MonitorFromWindow, ValidateRect,
    COLOR_BTNFACE, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, TBM_SETPAGESIZE, TBM_SETPOS,
    TBM_SETRANGE, TBM_SETTICFREQ, TBS_AUTOTICKS, TBS_TOOLTIPS, TRACKBAR_CLASSW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_DOWN, VK_ESCAPE, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;

/// TBM_GETPOS (WM_USER): the slider's position.
const TBM_GETPOS: u32 = WM_USER;

pub enum WindowEvent {
    Resized(u32, u32),
    Key(u16),
    /// Right-click (or the keyboard's menu key): show the settings menu.
    Menu,
    /// The volume slider moved (percent).
    Volume(u32),
    /// Mouse wheel turned; 120 per notch, positive away from the user.
    Wheel(i32),
    Redraw,
    Close,
}

static EVENTS: Mutex<Vec<WindowEvent>> = Mutex::new(Vec::new());

fn push(event: WindowEvent) {
    EVENTS.lock().unwrap().push(event);
}

/// One entry of a right-click menu.
pub enum MenuItem {
    Command {
        id: u32,
        text: String,
        checked: bool,
        enabled: bool,
    },
    Separator,
    Submenu {
        text: String,
        items: Vec<MenuItem>,
    },
}

impl MenuItem {
    pub fn command(id: u32, text: impl Into<String>) -> MenuItem {
        MenuItem::Command {
            id,
            text: text.into(),
            checked: false,
            enabled: true,
        }
    }

    pub fn checked(self, on: bool) -> MenuItem {
        match self {
            MenuItem::Command {
                id, text, enabled, ..
            } => MenuItem::Command {
                id,
                text,
                checked: on,
                enabled,
            },
            other => other,
        }
    }

    pub fn enabled(self, on: bool) -> MenuItem {
        match self {
            MenuItem::Command {
                id, text, checked, ..
            } => MenuItem::Command {
                id,
                text,
                checked,
                enabled: on,
            },
            other => other,
        }
    }

    /// A greyed-out line of information.
    pub fn note(text: impl Into<String>) -> MenuItem {
        MenuItem::command(0, text).enabled(false)
    }
}

/// Menu text: a lone `&` would underline the next letter, and a tab splits
/// off the right-aligned shortcut column.
fn menu_text(text: &str) -> HSTRING {
    let (label, shortcut) = text.split_once('\t').unwrap_or((text, ""));
    let label = label.replace('&', "&&");
    if shortcut.is_empty() {
        HSTRING::from(label)
    } else {
        HSTRING::from(format!("{label}\t{shortcut}"))
    }
}

unsafe fn build_menu(items: &[MenuItem]) -> Result<HMENU> {
    let menu = CreatePopupMenu()?;
    for item in items {
        match item {
            MenuItem::Command {
                id,
                text,
                checked,
                enabled,
            } => {
                let mut flags = MF_STRING;
                if *checked {
                    flags |= MF_CHECKED;
                }
                if !*enabled {
                    flags |= MF_GRAYED;
                }
                AppendMenuW(menu, flags, *id as usize, &menu_text(text))?;
            }
            MenuItem::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?,
            MenuItem::Submenu { text, items } => {
                let sub = build_menu(items)?;
                AppendMenuW(menu, MF_POPUP, sub.0 as usize, &menu_text(text))?;
            }
        }
    }
    Ok(menu)
}

pub struct Window {
    pub hwnd: HWND,
    /// Saved style and position while in borderless fullscreen.
    windowed: Option<(isize, RECT)>,
    volume: Option<VolumeSlider>,
}

/// The volume window and the slider inside it.
struct VolumeSlider {
    window: HWND,
    slider: HWND,
}

impl VolumeSlider {
    /// The user can close it at any time; then the handles are stale.
    fn is_open(&self) -> bool {
        unsafe { IsWindow(Some(self.window)).as_bool() }
    }
}

fn volume_title(percent: u32) -> HSTRING {
    HSTRING::from(format!("Volume {percent}%"))
}

impl Window {
    pub fn create(title: &str, client_width: i32, client_height: i32) -> Result<Window> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: w!("UsbMirrorViewer"),
                ..Default::default()
            };
            RegisterClassExW(&class);

            let style = WS_OVERLAPPEDWINDOW;
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: client_width,
                bottom: client_height,
            };
            let _ = AdjustWindowRect(&mut rect, style, false);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("UsbMirrorViewer"),
                &HSTRING::from(title),
                style | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            Ok(Window {
                hwnd,
                windowed: None,
                volume: None,
            })
        }
    }

    /// Handles pending window messages and returns what happened.
    pub fn pump(&self) -> Vec<WindowEvent> {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    push(WindowEvent::Close);
                    break;
                }
                if let Some(v) = self.volume.as_ref().filter(|v| v.is_open()) {
                    if msg.hwnd == v.slider || msg.hwnd == v.window {
                        // Esc closes the volume window.
                        if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize {
                            let _ = PostMessageW(Some(v.window), WM_CLOSE, WPARAM(0), LPARAM(0));
                            continue;
                        }
                        // A sideways slider treats wheel-up and the Up key
                        // as "lower"; make them raise the volume, as they
                        // do over the picture.
                        if msg.message == WM_MOUSEWHEEL {
                            push(WindowEvent::Wheel(wheel_delta(msg.wParam)));
                            continue;
                        }
                        let key = msg.wParam.0 as u16;
                        if msg.message == WM_KEYDOWN && (key == VK_UP.0 || key == VK_DOWN.0) {
                            push(WindowEvent::Key(key));
                            continue;
                        }
                    }
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::mem::take(&mut *EVENTS.lock().unwrap())
    }

    pub fn set_title(&self, title: &str) {
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
        }
    }

    pub fn client_size(&self) -> (u32, u32) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rect);
        }
        (
            (rect.right - rect.left).max(1) as u32,
            (rect.bottom - rect.top).max(1) as u32,
        )
    }

    /// Shows a menu at the mouse pointer and returns the chosen command id.
    /// Popup menus are separate windows, so window capture (Discord, OBS)
    /// doesn't show them, but the picture pauses while the menu is open.
    pub fn popup_menu(&self, items: &[MenuItem]) -> Option<u32> {
        unsafe {
            let menu = match build_menu(items) {
                Ok(menu) => menu,
                Err(e) => {
                    eprintln!("cannot show the menu: {e}");
                    return None;
                }
            };
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            // Without this the menu doesn't close when you click elsewhere.
            let _ = SetForegroundWindow(self.hwnd);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                at.x,
                at.y,
                None,
                self.hwnd,
                None,
            );
            // Destroys the submenus too.
            let _ = DestroyMenu(menu);
            (chosen.0 > 0).then_some(chosen.0 as u32)
        }
    }

    /// Opens the volume window near the mouse pointer (or brings it back
    /// to the front if it's already open).
    pub fn show_volume_slider(&mut self, percent: u32) {
        unsafe {
            if let Some(v) = self.volume.as_ref().filter(|v| v.is_open()) {
                let _ = SetForegroundWindow(v.window);
                let _ = SetFocus(Some(v.slider));
                return;
            }
            match create_volume_slider(self.hwnd, percent) {
                Ok(v) => self.volume = Some(v),
                Err(e) => eprintln!("cannot open the volume slider: {e}"),
            }
        }
    }

    /// Moves the volume slider, if it's open, after a change from elsewhere.
    pub fn set_volume_slider(&self, percent: u32) {
        if let Some(v) = self.volume.as_ref().filter(|v| v.is_open()) {
            unsafe {
                SendMessageW(
                    v.slider,
                    TBM_SETPOS,
                    Some(WPARAM(1)),
                    Some(LPARAM(percent as isize)),
                );
                let _ = SetWindowTextW(v.window, &volume_title(percent));
            }
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.windowed.is_some()
    }

    /// Borderless fullscreen on the window's current monitor, and back.
    pub fn toggle_fullscreen(&mut self) {
        unsafe {
            match self.windowed.take() {
                Some((style, rect)) => {
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER,
                    );
                }
                None => {
                    let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                    let mut rect = RECT::default();
                    let _ = GetWindowRect(self.hwnd, &mut rect);
                    let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut info = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                        return;
                    }
                    self.windowed = Some((style, rect));
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
                    let m = info.rcMonitor;
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOP),
                        m.left,
                        m.top,
                        m.right - m.left,
                        m.bottom - m.top,
                        SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
                    );
                }
            }
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SIZE => {
                let width = (lparam.0 & 0xffff) as u32;
                let height = ((lparam.0 >> 16) & 0xffff) as u32;
                if width > 0 && height > 0 {
                    push(WindowEvent::Resized(width, height));
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                push(WindowEvent::Redraw);
                LRESULT(0)
            }
            // Direct3D covers the whole client area; skipping the erase avoids flicker.
            WM_ERASEBKGND => LRESULT(1),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                push(WindowEvent::Key(wparam.0 as u16));
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            // Handled here rather than via WM_CONTEXTMENU so a right-click
            // on the title bar still opens Windows' own window menu.
            WM_RBUTTONUP => {
                push(WindowEvent::Menu);
                LRESULT(0)
            }
            // From the keyboard (menu key / Shift+F10) the position is -1, -1.
            WM_CONTEXTMENU if lparam.0 as u32 == u32::MAX => {
                push(WindowEvent::Menu);
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                push(WindowEvent::Key(VK_DOUBLE_CLICK));
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                push(WindowEvent::Wheel(wheel_delta(wparam)));
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Pseudo key code for a double click (toggles fullscreen like F11).
pub const VK_DOUBLE_CLICK: u16 = 0xFFFF;

fn wheel_delta(wparam: WPARAM) -> i32 {
    ((wparam.0 >> 16) & 0xffff) as u16 as i16 as i32
}

unsafe fn create_volume_slider(owner: HWND, percent: u32) -> Result<VolumeSlider> {
    let instance = GetModuleHandleW(None)?;
    let controls = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_BAR_CLASSES,
    };
    let _ = InitCommonControlsEx(&controls);
    // Registering twice fails harmlessly.
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(volume_wndproc),
        hInstance: instance.into(),
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
        lpszClassName: w!("UsbMirrorVolume"),
        ..Default::default()
    };
    RegisterClassExW(&class);

    // Sizes in pixels at 100% scaling, scaled for the monitor.
    let dpi = GetDpiForWindow(owner).max(96);
    let px = |v: i32| v * dpi as i32 / 96;
    let (client_w, client_h, margin) = (px(340), px(48), px(8));
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_TOOLWINDOW;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    let _ = AdjustWindowRectExForDpi(&mut rect, style, false, ex_style, dpi);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);

    // Just above the mouse pointer, kept on its monitor.
    let mut at = POINT::default();
    let _ = GetCursorPos(&mut at);
    let mut x = at.x - w / 2;
    let mut y = at.y - h - px(12);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
        let work = info.rcWork;
        x = x.clamp(work.left, (work.right - w).max(work.left));
        y = y.clamp(work.top, (work.bottom - h).max(work.top));
    }

    let window = CreateWindowExW(
        ex_style,
        w!("UsbMirrorVolume"),
        &volume_title(percent),
        style,
        x,
        y,
        w,
        h,
        Some(owner),
        None,
        Some(instance.into()),
        None,
    )?;
    let slider = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        TRACKBAR_CLASSW,
        None,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(TBS_AUTOTICKS | TBS_TOOLTIPS),
        margin,
        margin / 2,
        client_w - 2 * margin,
        client_h - margin,
        Some(window),
        None,
        Some(instance.into()),
        None,
    )?;
    // Range 0-100 (MAKELONG(min, max)), a tick every 10, Page Up/Down by 10.
    SendMessageW(
        slider,
        TBM_SETRANGE,
        Some(WPARAM(1)),
        Some(LPARAM(100 << 16)),
    );
    SendMessageW(slider, TBM_SETTICFREQ, Some(WPARAM(10)), None);
    SendMessageW(slider, TBM_SETPAGESIZE, None, Some(LPARAM(10)));
    SendMessageW(
        slider,
        TBM_SETPOS,
        Some(WPARAM(1)),
        Some(LPARAM(percent as isize)),
    );
    let _ = ShowWindow(window, SW_SHOW);
    let _ = SetFocus(Some(slider));
    Ok(VolumeSlider { window, slider })
}

extern "system" fn volume_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            // The slider reports every move (dragging, clicks, arrow keys).
            WM_HSCROLL if lparam.0 != 0 => {
                let slider = HWND(lparam.0 as *mut _);
                let percent = SendMessageW(slider, TBM_GETPOS, None, None).0.clamp(0, 100) as u32;
                let _ = SetWindowTextW(hwnd, &volume_title(percent));
                push(WindowEvent::Volume(percent));
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
