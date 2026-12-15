use std::path::PathBuf;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CoreUpdateOutcome {
    pub xray: String,
    pub mihomo: String,
    pub updated: Vec<String>,
}

pub fn active_binary(_core: &str) -> Option<PathBuf> {
    None
}

pub fn xray_version() -> String {
    "内置".into()
}

pub fn mihomo_version() -> String {
    "内置".into()
}

pub fn managed_binaries() -> Vec<PathBuf> {
    Vec::new()
}

pub async fn check_and_update() -> anyhow::Result<CoreUpdateOutcome> {
    Ok(CoreUpdateOutcome {
        xray: xray_version(),
        mihomo: mihomo_version(),
        updated: Vec::new(),
    })
}
