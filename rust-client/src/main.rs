#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use civ6_ai_client::controller::DesktopController;
use civ6_ai_client::desktop::{focus_existing_window, run_native_desktop, SingleInstanceGuard};
use civ6_ai_client::local_spectator::{ActionHandler, SpectatorHttpServer, SpectatorState};
use civ6_ai_client::diag::{append_log, friendly_error, install_panic_hook, report_fatal};
use civ6_ai_client::{APP_NAME_ZH, VERSION};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

struct CliArgs {
    port: u16,
    no_window: bool,
    allow_test_human: bool,
    settings_path: Option<PathBuf>,
    ready_file: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut args = CliArgs {
        port: 8765,
        no_window: false,
        allow_test_human: false,
        settings_path: None,
        ready_file: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => {
                if let Some(v) = it.next().and_then(|s| s.parse::<u16>().ok()) {
                    args.port = v;
                }
            }
            "--no-window" | "--no-browser" => args.no_window = true,
            "--allow-test-human-advance" => args.allow_test_human = true,
            "--settings-path" => {
                if let Some(p) = it.next() {
                    args.settings_path = Some(PathBuf::from(p));
                }
            }
            "--ready-file" => {
                if let Some(p) = it.next() {
                    args.ready_file = Some(PathBuf::from(p));
                }
            }
            _ => {}
        }
    }
    args
}

fn main() {
    install_panic_hook();
    let args = parse_args();

    let (_mutex_guard, already_running) = SingleInstanceGuard::acquire(args.port);
    if already_running {
        if !args.no_window {
            let _ = focus_existing_window();
        }
        return;
    }

    // Re-activate the last verified probe pack (if it targets this exe) before anything reads assets.
    let pack_dir = args
        .settings_path
        .as_ref()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(civ6_ai_client::settings::settings_dir);
    civ6_ai_client::asset_pack::set_state_dir(pack_dir.clone());
    if let Some(v) = civ6_ai_client::asset_pack::load_cached(VERSION, civ6_ai_client::updater::PUBLIC_KEY_B64, &pack_dir) {
        append_log(&format!("[probe pack] using cached v{v}"));
    }

    let spectator = SpectatorState::new(None, true);
    let ctrl = DesktopController::new(spectator.clone(), args.settings_path, args.allow_test_human);

    let ctrl_for_http = Arc::clone(&ctrl);
    let action_handler: ActionHandler =
        Arc::new(move |path, payload| ctrl_for_http.handle_action(path, payload));

    let mut httpd = match SpectatorHttpServer::start("127.0.0.1", args.port, spectator.clone(), Some(action_handler)) {
        Ok(s) => s,
        Err(e) => {
            report_fatal(&format!("本地控制台端口启动失败：{e}"));
            std::process::exit(1);
        }
    };
    let url = format!("http://127.0.0.1:{}/", httpd.port);
    append_log(&format!("[{APP_NAME_ZH} v{VERSION}] ready at {url}"));

    if let Some(rf) = &args.ready_file {
        let _ = fs::write(rf, format!("{url}\n"));
    }

    if !args.no_window {
        ctrl.enable_auto_update();
    }

    // Non-blocking initial server sync + auto-update + live Civ 6 poller
    let ctrl_init = Arc::clone(&ctrl);
    thread::Builder::new()
        .name("civ6-init-sync".into())
        .spawn(move || {
            let sync_res = ctrl_init.sync_server_state();
            if ctrl_init.maybe_trigger_auto_update() {
                return;
            }
            if let Err(e) = sync_res {
                ctrl_init
                    .spectator
                    .update_control(json!({"status_zh": format!("连接云端失败：{}", friendly_error(&e))}));
                append_log(&format!("[init sync] {e}"));
            } else {
                ctrl_init.try_auto_resume_pending();
            }
        })
        .ok();
    ctrl.start_game_loop_poller();
    ctrl.start_update_watcher();

    // Some trimmed Windows 10 installs ship without the Edge WebView2 runtime. Rather than refusing
    // to start, show the same console in the player's default browser.
    let webview_missing = !args.no_window && wry::webview_version().is_err();
    if webview_missing {
        append_log("[desktop] WebView2 runtime not found; falling back to the default browser");
        let _ = civ6_ai_client::controller::open_external_url(&url);
        civ6_ai_client::diag::show_info_box(
            APP_NAME_ZH,
            &format!(
                "这台电脑没有安装 Microsoft Edge WebView2 运行库，控制台已改用浏览器打开：\n{url}\n\n关闭浏览器标签页不会停止托管。要退出客户端，请在页面右上角点「退出」。"
            ),
        );
    }

    if args.no_window || webview_missing {
        while !ctrl.stop_event.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        // Let final HTTP response flush on /api/app/shutdown before dropping server
        thread::sleep(Duration::from_millis(120));
        ctrl.stop_session();
        httpd.shutdown();
    } else if let Err(e) = run_native_desktop(url, Arc::clone(&ctrl), httpd) {
        ctrl.stop_session();
        report_fatal(&format!("[desktop ui error] {e}"));
    }
}
