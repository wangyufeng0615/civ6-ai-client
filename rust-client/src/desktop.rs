//! Native Windows desktop host: standalone Edge WebView2 window + Windows System Tray +
//! single-instance Win32 mutex with existing-window focus restore + close-to-tray.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayImg, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::{WebContext, WebViewBuilder};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};

use crate::asset_loader::app_icon;
use crate::controller::{open_external_url, DesktopController};
use crate::local_spectator::SpectatorHttpServer;
use crate::settings::settings_dir;
use crate::{APP_NAME_ZH, VERSION};

#[derive(Debug, Clone)]
enum UserEvent {
    TrayClick,
    MenuOpenWindow,
    MenuStopSession,
    MenuQuit,
    Shutdown,
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// Acquire per-user Windows named mutex. Returns `(Some(guard), false)` if primary instance,
    /// or `(None, true)` if another instance is already running.
    pub fn acquire(port: u16) -> (Option<Self>, bool) {
        if port == 0 {
            return (None, false);
        }
        let name: Vec<u16> = OsStr::new(&format!("Local\\H2OCiv6AIClient_Port_{port}"))
            .encode_wide()
            .chain(Some(0))
            .collect();
        unsafe {
            let h = CreateMutexW(ptr::null(), 0, name.as_ptr());
            if h.is_null() {
                return (None, false);
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return (None, true);
            }
            (Some(Self { handle: h }), false)
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                CloseHandle(self.handle);
                self.handle = ptr::null_mut();
            }
        }
    }
}

/// Find an already-running native window of our client (even if hidden in the system tray)
/// and bring it smoothly to the foreground.
pub fn focus_existing_window() -> bool {
    let title: Vec<u16> = OsStr::new(APP_NAME_ZH)
        .encode_wide()
        .chain(Some(0))
        .collect();
    unsafe {
        let hwnd = FindWindowW(ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
        true
    }
}

/// Run the native Windows desktop UI event loop (blocking on main thread until clean exit).
pub fn run_native_desktop(
    url: String,
    ctrl: Arc<DesktopController>,
    httpd: SpectatorHttpServer,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Wire controller shutdown (e.g. from UI "安全退出" or auto-update apply) into event loop exit
    let shutdown_proxy = proxy.clone();
    ctrl.set_on_shutdown(Arc::new(move || {
        let p = shutdown_proxy.clone();
        thread::spawn(move || {
            // Brief grace so the HTTP 200 JSON reply flushes to WebView before tearing down
            thread::sleep(Duration::from_millis(120));
            let _ = p.send_event(UserEvent::Shutdown);
        });
    }));

    let win_icon = WindowIcon::from_rgba(
        app_icon::APP_ICON_32_RGBA.to_vec(),
        app_icon::APP_ICON_32_SIZE,
        app_icon::APP_ICON_32_SIZE,
    )
    .ok();

    let mut wb = WindowBuilder::new()
        .with_title(APP_NAME_ZH)
        .with_inner_size(LogicalSize::new(1180.0, 820.0))
        .with_min_inner_size(LogicalSize::new(860.0, 620.0))
        .with_resizable(true)
        .with_maximized(true)
        .with_visible(true);
    if let Some(icon) = win_icon {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("创建原生桌面窗口失败: {e}"))?;

    // Keep WebView2 user data cleanly under %LOCALAPPDATA%\h2o-civ6-ai\webview2
    // so the folder containing the .exe stays 100% clean.
    let wv_data_dir = settings_dir().join("webview2");
    let _ = std::fs::create_dir_all(&wv_data_dir);
    let mut web_context = WebContext::new(Some(wv_data_dir));

    let local_origin = url.trim_end_matches('/').to_string();
    let nav_origin = local_origin.clone();
    let new_win_origin = local_origin.clone();

    let _webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&url)
        .with_background_color((248, 250, 252, 255))
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |target_url| {
            if target_url.starts_with(&nav_origin) || target_url == "about:blank" {
                return true;
            }
            if target_url.starts_with("https://") || target_url.starts_with("http://") {
                let _ = open_external_url(&target_url);
            }
            false
        })
        .with_new_window_req_handler(move |target_url| {
            if target_url.starts_with(&new_win_origin) {
                return true;
            }
            if target_url.starts_with("https://") || target_url.starts_with("http://") {
                let _ = open_external_url(&target_url);
            }
            false
        })
        .build(&window)
        .map_err(|e| format!("初始化 Edge WebView2 组件失败: {e}"))?;

    // Build native Windows System Tray icon + right-click context menu
    let menu = Menu::new();
    let item_show = MenuItem::new("打开控制台主窗口", true, None);
    let item_stop = MenuItem::new("停止当前 AI 托管", true, None);
    let item_quit = MenuItem::new("安全退出客户端", true, None);
    let id_show = item_show.id().clone();
    let id_stop = item_stop.id().clone();
    let id_quit = item_quit.id().clone();
    let _ = menu.append(&item_show);
    let _ = menu.append(&item_stop);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_quit);

    let tray_icon = TrayImg::from_rgba(
        app_icon::APP_ICON_32_RGBA.to_vec(),
        app_icon::APP_ICON_32_SIZE,
        app_icon::APP_ICON_32_SIZE,
    )
    .ok()
    .and_then(|img| {
        TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(format!("{APP_NAME_ZH} v{VERSION}"))
            .with_icon(img)
            .build()
            .ok()
    });

    // Forward tray & menu clicks cleanly into the tao event loop
    let proxy_tray = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = ev
        {
            let _ = proxy_tray.send_event(UserEvent::TrayClick);
        }
    }));

    let proxy_menu = proxy.clone();
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        if ev.id == id_show {
            let _ = proxy_menu.send_event(UserEvent::MenuOpenWindow);
        } else if ev.id == id_stop {
            let _ = proxy_menu.send_event(UserEvent::MenuStopSession);
        } else if ev.id == id_quit {
            let _ = proxy_menu.send_event(UserEvent::MenuQuit);
        }
    }));

    // Keep tray_icon, webview, and HTTP server alive until Exit / LoopDestroyed
    let mut tray_holder = tray_icon;
    let mut webview_holder = Some(_webview);
    let mut httpd_holder = Some(httpd);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // While actively hosting an AI match, minimize to the Windows System Tray so the match
                // isn't killed accidentally; when idle, exit cleanly right away so clicking X feels natural.
                window.set_visible(false);
                if !ctrl.is_session_active() {
                    ctrl.stop_event.store(true, Ordering::SeqCst);
                    tray_holder.take();
                    webview_holder.take();
                    if let Some(mut s) = httpd_holder.take() {
                        s.shutdown();
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::TrayClick) | Event::UserEvent(UserEvent::MenuOpenWindow) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::MenuStopSession) => {
                let c = Arc::clone(&ctrl);
                thread::spawn(move || {
                    c.stop_session();
                });
            }
            Event::UserEvent(UserEvent::MenuQuit) | Event::UserEvent(UserEvent::Shutdown) => {
                window.set_visible(false);
                ctrl.stop_session();
                ctrl.stop_event.store(true, Ordering::SeqCst);
                tray_holder.take();
                webview_holder.take();
                if let Some(mut s) = httpd_holder.take() {
                    s.shutdown();
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::LoopDestroyed => {
                ctrl.stop_session();
                ctrl.stop_event.store(true, Ordering::SeqCst);
                tray_holder.take();
                webview_holder.take();
                if let Some(mut s) = httpd_holder.take() {
                    s.shutdown();
                }
            }
            _ => {}
        }
    });
}
