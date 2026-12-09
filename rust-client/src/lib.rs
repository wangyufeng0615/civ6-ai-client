pub const VERSION: &str = "0.0.36";
pub const APP_NAME_ZH: &str = "h2o的文明6外接AI（客户端）";
pub const DEFAULT_SERVER_URL: &str = "https://civ6.wangyufeng.org";

#[cfg(frida_slim_blobs)]
mod frida_slim_blobs {
    include!(concat!(env!("OUT_DIR"), "/frida_slim_blobs.rs"));
}

pub mod asset_loader;
pub mod asset_pack;
pub mod civ6_locator;
pub mod controller;
pub mod desktop;
pub mod diag;
pub mod local_executors;
pub mod local_queries;
pub mod local_spectator;
pub mod native_hooks;
pub mod rpc_guard;
pub mod settings;
pub mod tuner;
pub mod updater;
pub mod ws_transport;
