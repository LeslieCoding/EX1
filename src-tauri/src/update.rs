use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_FEEDS: [&str; 2] = [
    "https://api.github.com/repos/LeslieCoding/EX1/releases/latest",
    "https://upd.leslie-proxy.ccwu.cc/win/latest.json",
];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

#[derive(Debug, Clone, Serialize, Default)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub notes: String,
    pub url: String,
    pub available: bool,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    size: u64,
}

fn feed_urls() -> Vec<String> {
    if let Ok(value) = std::env::var("EX1_UPDATE_FEED") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return vec![trimmed.to_owned()];
        }
    }
    DEFAULT_FEEDS.iter().map(|feed| (*feed).to_owned()).collect()
}

fn download_candidates(url: &str) -> Vec<String> {
    let mut urls = Vec::new();
    if url.starts_with("https://github.com/") {
        urls.push(format!("https://gh-proxy.com/{url}"));
        urls.push(format!("https://ghfast.top/{url}"));
    }
    urls.push(url.to_owned());
    urls.dedup();
    urls
}

fn http_client(seconds: u64, use_proxy: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("EX1-updater/{CURRENT_VERSION}"))
        .timeout(Duration::from_secs(seconds));
    if use_proxy {
        if let Some(proxy) = crate::system_proxy::current_proxy_url() {
            builder = builder.proxy(reqwest::Proxy::all(proxy)?);
        }
    }
    builder.build().context("创建更新请求失败")
}

pub fn parse_version(text: &str) -> (u64, u64, u64) {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let mut numbers = [0u64; 3];
    for (index, chunk) in trimmed.split('.').take(3).enumerate() {
        let digits: String = chunk.chars().take_while(char::is_ascii_digit).collect();
        numbers[index] = digits.parse().unwrap_or(0);
    }
    (numbers[0], numbers[1], numbers[2])
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

async fn fetch_release() -> Result<Release> {
    let mut last_error: Option<anyhow::Error> = None;
    for feed in feed_urls() {
        for use_proxy in [false, true] {
            let client = http_client(20, use_proxy)?;
            let chain = if use_proxy { "系统代理" } else { "直连" };
            match client
                .get(&feed)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {
                    match response.json::<Release>().await {
                        Ok(release) => {
                            crate::logging::info(&format!("更新检查链路：{chain} {feed}"));
                            return Ok(release);
                        }
                        Err(error) => {
                            last_error = Some(
                                anyhow::Error::new(error).context(format!("解析更新信息失败：{feed}")),
                            );
                        }
                    }
                }
                Ok(response) => {
                    last_error = Some(anyhow::anyhow!(
                        "{chain}更新服务器返回 {}（{feed}）",
                        response.status().as_u16()
                    ));
                }
                Err(error) => {
                    last_error = Some(
                        anyhow::Error::new(error).context(format!("{chain}检查更新失败（{feed}）")),
                    );
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("检查更新失败")))
}

pub async fn check() -> Result<UpdateInfo> {
    let release = fetch_release().await?;
    let latest = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name.to_lowercase().ends_with(".exe"));
    let url = asset
        .map(|asset| asset.browser_download_url.clone())
        .unwrap_or_default();
    let mut sha256 = asset
        .map(|asset| asset.digest.trim().trim_start_matches("sha256:").to_owned())
        .unwrap_or_default();
    if sha256.is_empty() && !url.is_empty() {
        sha256 = lookup_official_digest(asset.map(|item| item.name.as_str()).unwrap_or_default()).await;
    }
    let available = !url.is_empty() && is_newer(&latest, CURRENT_VERSION);
    crate::logging::info(&format!(
        "更新检查：当前 {CURRENT_VERSION}，最新 {latest}，可用={available}"
    ));
    Ok(UpdateInfo {
        current: CURRENT_VERSION.to_owned(),
        latest,
        notes: release.body.chars().take(800).collect(),
        url,
        available,
        sha256,
    })
}

async fn lookup_official_digest(asset_name: &str) -> String {
    if asset_name.is_empty() {
        return String::new();
    }
    for base in [
        "https://api.github.com",
        "https://gh-proxy.com/https://api.github.com",
        "https://ghfast.top/https://api.github.com",
    ] {
        let Ok(client) = http_client(12, false) else {
            continue;
        };
        let Ok(response) = client
            .get(format!("{base}/repos/LeslieCoding/EX1/releases/latest"))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(release) = response.json::<Release>().await else {
            continue;
        };
        if let Some(asset) = release
            .assets
            .iter()
            .find(|asset| asset.name.eq_ignore_ascii_case(asset_name))
            && !asset.digest.is_empty()
        {
            return asset.digest.trim().trim_start_matches("sha256:").to_owned();
        }
    }
    String::new()
}

pub async fn download(url: &str, expected_sha256: &str, expected_size: u64) -> Result<PathBuf> {
    if url.is_empty() {
        bail!("更新包地址为空");
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        bail!("更新包地址协议无效");
    }
    if expected_sha256.is_empty() {
        crate::logging::error("更新源未提供 SHA-256 摘要，已拒绝自动安装未校验的更新包");
        bail!("更新清单缺少 SHA-256 摘要，无法验证更新包完整性");
    }
    let client = http_client(600, true)?;
    let mut last_error: Option<anyhow::Error> = None;
    for candidate in download_candidates(url) {
        let attempt: Result<Vec<u8>> = async {
            let mut response = client
                .get(&candidate)
                .send()
                .await
                .with_context(|| format!("下载更新包失败：{candidate}"))?
                .error_for_status()
                .with_context(|| format!("下载更新包失败：{candidate}"))?;
            if let Some(length) = response.content_length()
                && length > 200 * 1024 * 1024
            {
                bail!("更新包超过大小上限：{length} 字节");
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .with_context(|| format!("读取更新包失败：{candidate}"))?
            {
                if bytes.len().saturating_add(chunk.len()) > 200 * 1024 * 1024 {
                    bail!("更新包超过 200 MB 上限，已停止下载");
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() < 1_000_000 {
                bail!("更新包大小异常：{} 字节", bytes.len());
            }
            if expected_size > 0 && bytes.len() as u64 != expected_size {
                bail!(
                    "更新包大小与发布清单不一致：{} / {}",
                    bytes.len(),
                    expected_size
                );
            }
            let digest: String = {
                use sha2::{Digest, Sha256};
                let hash = Sha256::digest(&bytes);
                hash.iter().map(|byte| format!("{byte:02x}")).collect()
            };
            if !digest.eq_ignore_ascii_case(expected_sha256) {
                bail!("更新包 SHA-256 校验失败");
            }
            Ok(bytes)
        }
        .await;
        match attempt {
            Ok(bytes) => {
                let path = std::env::temp_dir().join("EX1-update-setup.exe");
                fs::write(&path, &bytes)?;
                crate::logging::info(&format!(
                    "更新包已下载并校验：{}（{} 字节，SHA-256 {expected_sha256}，来源 {candidate}）",
                    path.to_string_lossy(),
                    bytes.len()
                ));
                return Ok(path);
            }
            Err(error) => {
                crate::logging::error(&format!("更新包下载源失败：{error:#}"));
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("下载更新包失败")))
}

pub fn pending_file() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("EX1")
        .join("update-pending.json")
}

pub fn pending_version() -> Option<String> {
    let text = fs::read_to_string(pending_file()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

pub fn pending_age_hours() -> Option<i64> {
    let text = fs::read_to_string(pending_file()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let started = value.get("started")?.as_str()?;
    let stamp = chrono::DateTime::parse_from_rfc3339(started).ok()?;
    Some(
        chrono::Local::now()
            .signed_duration_since(stamp)
            .num_hours(),
    )
}

pub fn auto_install_allowed(version: &str, last_attempt: Option<&str>) -> bool {
    let recent = pending_age_hours().is_some_and(|hours| hours < 12);
    let same_pending = pending_version().as_deref() == Some(version);
    let same_attempt = last_attempt == Some(version);
    crate::logging::info(&format!(
        "自动更新防抖：目标={version}，标记版本={:?}，标记年龄小时={:?}，上次尝试={last_attempt:?}",
        pending_version(),
        pending_age_hours()
    ));
    !(same_pending && recent) && !same_attempt
}

fn write_pending(version: &str) -> Result<()> {
    let path = pending_file();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        &path,
        serde_json::json!({ "version": version, "started": chrono::Local::now().to_rfc3339() })
            .to_string(),
    )?;
    crate::logging::info(&format!(
        "更新标记已写入：{} -> {}",
        path.to_string_lossy(),
        version
    ));
    Ok(())
}

pub fn mark_pending(version: &str) -> Result<()> {
    write_pending(version)
}

pub fn clear_pending_when_installed() {
    if let Some(pending) = pending_version() {
        if !is_newer(&pending, CURRENT_VERSION) {
            let _ = fs::remove_file(pending_file());
            crate::logging::info(&format!(
                "更新已完成：当前 {CURRENT_VERSION}，待装 {pending}"
            ));
        }
    }
}

fn apply_script(setup: &Path, version: &str) -> Result<PathBuf> {
    let directory = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("EX1");
    fs::create_dir_all(&directory)?;
    let script = directory.join("apply-update.vbs");
    let exe = std::env::current_exe()?;
    let working = exe.parent().context("应用目录不存在")?;
    let pid = std::process::id();
    let content = format!(
        "Set wmi = GetObject(\"winmgmts:root\\cimv2\")\r\nSet sh = CreateObject(\"Wscript.Shell\")\r\nDo\r\n  Set list = wmi.ExecQuery(\"SELECT ProcessId FROM Win32_Process WHERE ProcessId={pid}\")\r\n  If list.Count = 0 Then Exit Do\r\n  WScript.Sleep 300\r\nLoop\r\nsh.Run \"\"\"{}\"\" /S /D={}\", 0, True\r\nWScript.Sleep 1200\r\nsh.Run \"\"\"{}\"\"\", 1, False\r\n",
        setup.to_string_lossy(),
        working.to_string_lossy(),
        exe.to_string_lossy()
    );
    fs::write(&script, content)?;
    crate::logging::info(&format!(
        "更新助手已写入：{}（目标版本 {version}）",
        script.to_string_lossy()
    ));
    Ok(script)
}

pub fn launch_installer(setup: &Path, version: &str) -> Result<()> {
    if pending_version().as_deref() != Some(version) {
        write_pending(version)?;
    }
    let script = apply_script(setup, version)?;
    Command::new("wscript.exe")
        .arg(&script)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .context("启动更新程序失败")?;
    crate::logging::info("更新安装程序已启动，准备退出应用");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_newer, parse_version};

    #[test]
    fn version_parsing_ignores_prefix_and_suffix() {
        assert_eq!(parse_version("v0.3.9"), (0, 3, 9));
        assert_eq!(parse_version("0.4.0"), (0, 4, 0));
        assert_eq!(parse_version("1.2.3-beta.1"), (1, 2, 3));
        assert_eq!(parse_version("garbage"), (0, 0, 0));
    }

    #[test]
    fn download_candidates_prefer_mirrors_for_github() {
        let urls = super::download_candidates(
            "https://github.com/LeslieCoding/EX1/releases/download/v0.4.14/EX1_0.4.14_x64-setup.exe",
        );
        assert_eq!(urls.len(), 3);
        assert!(urls[0].starts_with("https://gh-proxy.com/https://github.com/"));
        assert!(urls[1].starts_with("https://ghfast.top/https://github.com/"));
        assert!(urls[2].starts_with("https://github.com/"));
        assert_eq!(super::download_candidates("https://upd.leslie-proxy.ccwu.cc/win/v0.4.14").len(), 1);
    }

    #[test]
    fn newer_detection_compares_numeric_parts() {
        assert!(is_newer("0.3.10", "0.3.9"));
        assert!(is_newer("v0.4.0", "0.3.9"));
        assert!(!is_newer("0.3.9", "0.3.9"));
        assert!(!is_newer("0.3.8", "0.3.9"));
    }
}
