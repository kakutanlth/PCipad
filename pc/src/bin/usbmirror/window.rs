//! A plain Win32 window. Discord and OBS can capture it with ordinary window
//! capture. Window messages are collected into a list the main loop drains.

use std::sync::Mutex;

use windows::core::PCWSTR;
use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, ValidateRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

pub enum WindowEvent {
    Resized(u32, u32),
    Key(u16),
    /// Right-click (or the keyboard's menu key): show the settings menu.
    Menu,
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
