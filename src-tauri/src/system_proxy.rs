use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

const PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[derive(Clone, Serialize, Deserialize)]
struct SystemProxySnapshot {
    enabled: u32,
    server: String,
    override_hosts: String,
    auto_config_url: String,
    auto_detect: u32,
    #[serde(default)]
    ex1_server: String,
}

static SNAPSHOT: OnceLock<Mutex<Option<SystemProxySnapshot>>> = OnceLock::new();

#[link(name = "wininet")]
unsafe extern "system" {
    fn InternetSetOptionW(
        internet: *mut core::ffi::c_void,
        option: u32,
        buffer: *mut core::ffi::c_void,
        length: u32,
    ) -> i32;
}

pub fn ex1_address(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

fn notify_windows() {
    unsafe {
        InternetSetOptionW(std::ptr::null_mut(), 39, std::ptr::null_mut(), 0);
        InternetSetOptionW(std::ptr::null_mut(), 37, std::ptr::null_mut(), 0);
    }
}

fn internet_settings() -> RegKey {
    RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(PATH)
        .expect("failed to open Windows proxy settings")
        .0
}

fn recovery_file() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("EX1")
        .join("proxy-recovery.json")
}

pub fn current_proxy_url() -> Option<String> {
    let key = internet_settings();
    let enabled = key.get_value::<u32, _>("ProxyEnable").unwrap_or(0);
    let server = key
        .get_value::<String, _>("ProxyServer")
        .unwrap_or_default();
    (enabled != 0 && !server.is_empty()).then(|| format!("http://{server}"))
}

fn read_recovery() -> Option<SystemProxySnapshot> {
    fs::read_to_string(recovery_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(|snapshot: &SystemProxySnapshot| {
            snapshot.enabled != 1
                || snapshot.ex1_server.is_empty()
                || snapshot.server != snapshot.ex1_server
        })
}

fn fallback_snapshot() -> SystemProxySnapshot {
    SystemProxySnapshot {
        enabled: 0,
        server: String::new(),
        override_hosts: String::new(),
        auto_config_url: String::new(),
        auto_detect: 0,
        ex1_server: String::new(),
    }
}

fn looks_like_ex1_address(server: &str) -> bool {
    server.starts_with("127.0.0.1:") || server.starts_with("localhost:")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipAction {
    Restore,
    LeaveExternal,
}

pub fn ownership_action(current_enabled: u32, current_server: &str, address: &str) -> OwnershipAction {
    if current_enabled == 1 && current_server == address {
        OwnershipAction::Restore
    } else {
        OwnershipAction::LeaveExternal
    }
}

pub fn enable(port: u16) -> Result<()> {
    let key = internet_settings();
    let address = ex1_address(port);
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    let server: String = key.get_value("ProxyServer").unwrap_or_default();
    let existing = read_recovery();
    let snapshot = if enabled == 1 && server == address {
        SNAPSHOT
            .get()
            .and_then(|cell| cell.lock().ok().and_then(|value| value.clone()))
            .or_else(|| existing.clone())
            .unwrap_or_else(fallback_snapshot)
    } else if enabled == 1
        && looks_like_ex1_address(&server)
        && existing
            .as_ref()
            .is_some_and(|snapshot| snapshot.ex1_server.is_empty() || snapshot.ex1_server == server)
    {
        let mut snapshot = existing.unwrap_or_else(fallback_snapshot);
        snapshot.ex1_server = address.clone();
        snapshot
    } else {
        SystemProxySnapshot {
            enabled,
            server,
            override_hosts: key.get_value("ProxyOverride").unwrap_or_default(),
            auto_config_url: key.get_value("AutoConfigURL").unwrap_or_default(),
            auto_detect: key.get_value("AutoDetect").unwrap_or(0),
            ex1_server: address.clone(),
        }
    };
    let path = recovery_file();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, serde_json::to_string_pretty(&snapshot)?)?;
    let cell = SNAPSHOT.get_or_init(|| Mutex::new(None));
    if let Ok(mut current) = cell.lock()
        && current.is_none()
    {
        *current = Some(snapshot);
    }
    key.set_value("ProxyServer", &address)?;
    key.set_value("ProxyOverride", &"localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;192.168.*")?;
    key.set_value("AutoConfigURL", &"")?;
    key.set_value("AutoDetect", &0u32)?;
    key.set_value("ProxyEnable", &1u32)?;
    notify_windows();
    crate::logging::info(&format!("Windows 系统代理已启用：{address}"));
    Ok(())
}

pub fn suspend(port: u16) -> Result<()> {
    let key = internet_settings();
    if key
        .get_value::<String, _>("ProxyServer")
        .unwrap_or_default()
        == ex1_address(port)
    {
        key.set_value("ProxyEnable", &0u32)?;
        notify_windows();
    }
    Ok(())
}

pub fn disable(port: u16) -> Result<()> {
    let key = internet_settings();
    let address = ex1_address(port);
    let current_enabled = key.get_value::<u32, _>("ProxyEnable").unwrap_or(0);
    let current_server: String = key.get_value("ProxyServer").unwrap_or_default();
    if ownership_action(current_enabled, &current_server, &address) == OwnershipAction::LeaveExternal {
        if let Some(cell) = SNAPSHOT.get()
            && let Ok(mut guard) = cell.lock()
        {
            *guard = None;
        }
        let _ = fs::remove_file(recovery_file());
        return Ok(());
    }
    let snapshot = SNAPSHOT
        .get()
        .and_then(|cell| cell.lock().ok().and_then(|mut value| value.take()))
        .filter(|snapshot| {
            snapshot.enabled != 1
                || snapshot.ex1_server.is_empty()
                || snapshot.server != snapshot.ex1_server
        })
        .or_else(read_recovery)
        .unwrap_or_else(fallback_snapshot);
    key.set_value("ProxyEnable", &snapshot.enabled)?;
    key.set_value("ProxyServer", &snapshot.server)?;
    key.set_value("ProxyOverride", &snapshot.override_hosts)?;
    key.set_value("AutoConfigURL", &snapshot.auto_config_url)?;
    key.set_value("AutoDetect", &snapshot.auto_detect)?;
    let _ = fs::remove_file(recovery_file());
    notify_windows();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{OwnershipAction, ex1_address, looks_like_ex1_address, ownership_action};

    #[test]
    fn ex1_address_follows_configured_port() {
        assert_eq!(ex1_address(10808), "127.0.0.1:10808");
        assert_eq!(ex1_address(10888), "127.0.0.1:10888");
    }

    #[test]
    fn external_proxy_changes_are_not_overwritten() {
        assert_eq!(
            ownership_action(1, "127.0.0.1:10808", "127.0.0.1:10808"),
            OwnershipAction::Restore
        );
        assert_eq!(
            ownership_action(1, "10.0.0.2:8080", "127.0.0.1:10808"),
            OwnershipAction::LeaveExternal
        );
        assert_eq!(
            ownership_action(0, "127.0.0.1:10808", "127.0.0.1:10808"),
            OwnershipAction::LeaveExternal
        );
    }

    #[test]
    fn leftover_address_detection_only_matches_local_hosts() {
        assert!(looks_like_ex1_address("127.0.0.1:10808"));
        assert!(looks_like_ex1_address("localhost:10888"));
        assert!(!looks_like_ex1_address("10.0.0.2:8080"));
        assert!(!looks_like_ex1_address(""));
    }
}
