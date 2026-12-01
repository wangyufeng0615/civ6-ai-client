#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use civ6_ai_client::controller::DesktopController;
use civ6_ai_client::desktop::{focus_existing_window, run_native_desktop, SingleInstanceGuard};
use civ6_ai_client::local_spectator::{ActionHandler, SpectatorHttpServer, SpectatorState};
use civ6_ai_client::settings::settings_dir;
use civ6_ai_client::{APP_NAME_ZH, VERSION};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const KEEP_LOG_BYTES: usize = 256 * 1024;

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

fn append_log(line: &str) {
    let dir = settings_dir();
    let _ = fs::create_dir_all(&dir);
    let log_file = dir.join("client.log");
    if let Ok(meta) = fs::metadata(&log_file) {
        if meta.len() > MAX_LOG_BYTES {
            if let Ok(bytes) = fs::read(&log_file) {
                let start = bytes.len().saturating_sub(KEEP_LOG_BYTES);
                let _ = fs::write(&log_file, &bytes[start..]);
            }
        }
    }
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&log_file) {
        let _ = writeln!(fh, "{line}");
    }
}

fn main() {
    let args = parse_args();

    let (_mutex_guard, already_running) = SingleInstanceGuard::acquire(args.port);
    if already_running {
        if !args.no_window {
            let _ = focus_existing_window();
        }
        return;
    }

    let spectator = SpectatorState::new(None, true);
    let ctrl = DesktopController::new(spectator.clone(), args.settings_path, args.allow_test_human);

    let ctrl_for_http = Arc::clone(&ctrl);
    let action_handler: ActionHandler =
        Arc::new(move |path, payload| ctrl_for_http.handle_action(path, payload));

    let mut httpd = match SpectatorHttpServer::start("127.0.0.1", args.port, spectator.clone(), Some(action_handler)) {
        Ok(s) => s,
        Err(e) => {
            append_log(&format!("[fatal] {e}"));
            std::process::exit(1);
        }
    };
    let url = format!("http://127.0.0.1:{}/", httpd.port);
    append_log(&format!("[{APP_NAME_ZH} v{VERSION}] ready at {url}"));

    if let Some(rf) = &args.ready_file {
        let _ = fs::write(rf, format!("{url}\n"));
    }

    // Non-blocking initial server sync + live Civ 6 poller
    let ctrl_init = Arc::clone(&ctrl);
    thread::Builder::new()
        .name("civ6-init-sync".into())
        .spawn(move || {
            if let Err(e) = ctrl_init.sync_server_state() {
                ctrl_init
                    .spectator
                    .update_control(json!({"status_zh": format!("连接云端失败：{e}")}));
            }
        })
        .ok();
    ctrl.start_game_loop_poller();

    if args.no_window {
        while !ctrl.stop_event.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        // Let final HTTP response flush on /api/app/shutdown before dropping server
        thread::sleep(Duration::from_millis(120));
        ctrl.stop_session();
        httpd.shutdown();
    } else if let Err(e) = run_native_desktop(url, Arc::clone(&ctrl), httpd) {
        append_log(&format!("[desktop ui error] {e}"));
        ctrl.stop_session();
    }
}
