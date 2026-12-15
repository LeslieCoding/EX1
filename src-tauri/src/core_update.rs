use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::Mutex;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BUNDLED_XRAY_VERSION: &str = "v26.10.21";
const BUNDLED_MIHOMO_VERSION: &str = "v1.19.33";
const API_MIRRORS: [&str; 4] = [
    "https://api.github.com",
    "https://gh-proxy.com/https://api.github.com",
    "https://gh-proxy.org/https://api.github.com",
    "https://ghfast.top/https://api.github.com",
];
const R2_MIRROR_PREFIX: &str = "https://pub-8286e45086784e198b295b51ef585870.r2.dev/core/windows";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CoreState {
    #[serde(default)]
    xray: Option<InstalledCore>,
    #[serde(default)]
    mihomo: Option<InstalledCore>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledCore {
    tag: String,
    asset: String,
    asset_sha256: String,
    binary_path: String,
    binary_size: u64,
    installed_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreUpdateOutcome {
    pub xray: String,
    pub mihomo: String,
    pub updated: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: String,
}

struct ReleaseInfo {
    tag: String,
    asset: GithubAsset,
}

static UPDATE_LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();

fn update_lock() -> Arc<Mutex<()>> {
    UPDATE_LOCK
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone()
}

pub fn core_root() -> PathBuf {
    crate::paths::config_dir().join("core-updates")
}

fn state_file() -> PathBuf {
    core_root().join("state.json")
}

fn read_state() -> CoreState {
    fs::read_to_string(state_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_state(state: &CoreState) -> Result<()> {
    let root = core_root();
    fs::create_dir_all(&root)?;
    let target = state_file();
    let temporary = root.join("state.json.tmp");
    fs::write(&temporary, serde_json::to_string_pretty(state)?)?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    if fs::rename(&temporary, &target).is_err() {
        fs::copy(&temporary, &target)?;
        fs::remove_file(&temporary)?;
    }
    Ok(())
}

fn installed_valid(installed: &InstalledCore) -> bool {
    let path = Path::new(&installed.binary_path);
    path.is_file()
        && fs::metadata(path)
            .map(|metadata| metadata.len() == installed.binary_size)
            .unwrap_or(false)
}

pub fn active_binary(core: &str) -> Option<PathBuf> {
    let state = read_state();
    let entry = if core == "xray" {
        state.xray.as_ref()
    } else {
        state.mihomo.as_ref()
    }?;
    installed_valid(entry).then(|| PathBuf::from(&entry.binary_path))
}

pub fn xray_version() -> String {
    read_state()
        .xray
        .filter(|core| installed_valid(core))
        .map(|core| core.tag)
        .unwrap_or_else(|| BUNDLED_XRAY_VERSION.to_owned())
}

pub fn mihomo_version() -> String {
    read_state()
        .mihomo
        .filter(|core| installed_valid(core))
        .map(|core| core.tag)
        .unwrap_or_else(|| BUNDLED_MIHOMO_VERSION.to_owned())
}

pub fn managed_binaries() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let state = read_state();
    for entry in [state.xray.as_ref(), state.mihomo.as_ref()].into_iter().flatten() {
        let path = PathBuf::from(&entry.binary_path);
        if path.exists() {
            paths.push(path);
        }
    }
    for core in ["xray", "mihomo"] {
        let root = core_root().join(core);
        let Ok(versions) = fs::read_dir(&root) else {
            continue;
        };
        for version in versions.flatten() {
            let Ok(files) = fs::read_dir(version.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("exe"))
                {
                    paths.push(path);
                }
            }
        }
    }
    paths
}

fn http_client(timeout_secs: u64, use_proxy: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("EX1-core-updater/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs));
    if use_proxy && let Some(proxy) = crate::system_proxy::current_proxy_url() {
        builder = builder.proxy(reqwest::Proxy::all(&proxy)?);
    }
    builder.build().context("创建核心更新请求失败")
}

fn proxy_available() -> bool {
    crate::system_proxy::current_proxy_url().is_some()
}

fn select_asset(core: &str, tag: &str, release: &GithubRelease) -> Result<GithubAsset> {
    let expected = if core == "xray" {
        "Xray-windows-64.zip".to_owned()
    } else {
        format!("mihomo-windows-amd64-{tag}.zip")
    };
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == expected)
        .ok_or_else(|| anyhow!("官方发布缺少 {expected}"))?
        .clone();
    let sha = asset
        .digest
        .strip_prefix("sha256:")
        .filter(|value| value.len() == 64)
        .ok_or_else(|| anyhow!("官方未提供 {} 的 SHA-256", asset.name))?
        .to_lowercase();
    Ok(GithubAsset { digest: sha, ..asset })
}

async fn latest_release(repository: &str, core: &str) -> Result<ReleaseInfo> {
    let mut last_error: Option<anyhow::Error> = None;
    for base in API_MIRRORS {
        let url = format!("{base}/repos/{repository}/releases/latest");
        for use_proxy in [false, true] {
            if use_proxy && !proxy_available() {
                continue;
            }
            let chain = if use_proxy { "系统代理" } else { "直连" };
            let result = async {
                let client = http_client(25, use_proxy)?;
                let response = client
                    .get(&url)
                    .header("Accept", "application/vnd.github+json")
                    .send()
                    .await
                    .context("请求官方发布信息失败")?;
                if !response.status().is_success() {
                    bail!("官方 API 返回 HTTP {}", response.status().as_u16());
                }
                response
                    .json::<GithubRelease>()
                    .await
                    .context("解析官方发布信息失败")
            }
            .await;
            match result {
                Ok(release) => {
                    let tag = release.tag_name.trim().to_owned();
                    let asset = select_asset(core, &tag, &release)?;
                    crate::logging::info(&format!(
                        "核心版本查询：{repository} 最新={tag}，来源={base}（{chain}）"
                    ));
                    return Ok(ReleaseInfo { tag, asset });
                }
                Err(error) => {
                    last_error = Some(error);
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("无法读取官方核心版本")))
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn download_urls(core: &str, release: &ReleaseInfo) -> Vec<String> {
    let official = &release.asset.browser_download_url;
    vec![
        format!(
            "{R2_MIRROR_PREFIX}/{core}/{}/{}",
            release.tag, release.asset.name
        ),
        format!("https://ghfast.top/{official}"),
        format!("https://gh-proxy.org/{official}"),
        format!("https://gh-proxy.com/{official}"),
        official.clone(),
    ]
}

fn source_label(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or(url)
        .to_owned()
}

async fn download_once(
    url: &str,
    use_proxy: bool,
    partial: &Path,
    asset: &GithubAsset,
) -> Result<()> {
    let existing = fs::metadata(partial).map(|metadata| metadata.len()).unwrap_or(0);
    let existing = if asset.size > 0 && existing > asset.size {
        let _ = fs::remove_file(partial);
        0
    } else {
        existing
    };
    let client = http_client(600, use_proxy)?;
    let mut request = client.get(url);
    if existing > 0 {
        request = request.header("Range", format!("bytes={existing}-"));
    }
    let mut response = request.send().await.context("连接下载服务器失败")?;
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
        let _ = fs::remove_file(partial);
        bail!("断点区间失效，重新下载");
    }
    if !status.is_success() {
        bail!("核心下载服务器返回 HTTP {}", status.as_u16());
    }
    let append = existing > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
    if !append && existing > 0 {
        let _ = fs::remove_file(partial);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(append)
        .write(true)
        .truncate(!append)
        .open(partial)
        .context("打开核心缓存文件失败")?;
    let mut downloaded = if append { existing } else { 0 };
    let mut next_log = ((downloaded / (4 * 1024 * 1024)) + 1) * 4 * 1024 * 1024;
    let chain = if use_proxy { "系统代理" } else { "直连" };
    crate::logging::info(&format!(
        "核心下载开始：{}，来源={}（{chain}），偏移={downloaded}，状态={}",
        asset.name,
        source_label(url),
        status.as_u16()
    ));
    while let Some(chunk) = response.chunk().await.context("读取核心数据失败")? {
        file.write_all(&chunk)?;
        downloaded += chunk.len() as u64;
        if downloaded >= next_log {
            let percent = if asset.size > 0 {
                (downloaded * 100 / asset.size).min(100)
            } else {
                0
            };
            crate::logging::info(&format!(
                "核心下载进度：{} {downloaded}/{} {percent}%",
                asset.name, asset.size
            ));
            next_log += 4 * 1024 * 1024;
        }
    }
    file.sync_all()?;
    drop(file);
    if asset.size > 0 && downloaded != asset.size {
        bail!("核心包下载不完整：{downloaded}/{}", asset.size);
    }
    let actual = file_sha256(partial)?;
    if !actual.eq_ignore_ascii_case(&asset.digest) {
        let _ = fs::remove_file(partial);
        bail!("核心包 SHA-256 校验失败");
    }
    crate::logging::info(&format!(
        "核心下载校验通过：{}（{downloaded} 字节，SHA-256 {actual}）",
        asset.name
    ));
    Ok(())
}

async fn download_asset(core: &str, release: &ReleaseInfo) -> Result<PathBuf> {
    let directory = core_root().join("downloads");
    fs::create_dir_all(&directory)?;
    let partial = directory.join(format!("{core}-{}.partial", release.asset.name));
    let urls = download_urls(core, release);
    let mut last_error: Option<anyhow::Error> = None;
    for round in 0..2 {
        for url in &urls {
            for use_proxy in [false, true] {
                if use_proxy && !proxy_available() {
                    continue;
                }
                match download_once(url, use_proxy, &partial, &release.asset).await {
                    Ok(()) => return Ok(partial),
                    Err(error) => {
                        crate::logging::error(&format!(
                            "核心下载失败：{}，来源={}（{}）：{error:#}",
                            release.asset.name,
                            source_label(url),
                            if use_proxy { "系统代理" } else { "直连" }
                        ));
                        last_error = Some(error);
                    }
                }
            }
        }
        if round == 0 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("核心包下载失败")))
}

fn find_executable(directory: &Path, core: &str) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(&current)?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("exe"))
            {
                candidates.push(path);
            }
        }
    }
    candidates.sort_by_key(|path| {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if name == format!("{core}.exe") {
            0
        } else if name.contains(core) {
            1
        } else {
            2
        }
    });
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("核心压缩包内未找到可执行文件"))
}

fn verify_binary(core: &str, path: &Path) -> Result<String> {
    let mut command = Command::new(path);
    if core == "xray" {
        command.arg("version");
    } else {
        command.arg("-v");
    }
    let output = command
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("核心可执行文件无法启动")?;
    if !output.status.success() {
        bail!("核心可执行文件校验失败：{}", output.status);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("版本输出为空");
    Ok(line.to_owned())
}

fn extract_core(core: &str, release: &ReleaseInfo, archive: &Path) -> Result<PathBuf> {
    let target_dir = core_root().join(core).join(&release.tag);
    let temp_dir = core_root()
        .join("extract")
        .join(format!("{core}-{}", release.tag));
    if temp_dir.exists() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    fs::create_dir_all(&temp_dir)?;
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let tar = system_root.join("System32").join("tar.exe");
    let status = Command::new(&tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&temp_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("调用系统解压工具失败")?;
    if !status.success() {
        let _ = fs::remove_dir_all(&temp_dir);
        bail!("解压核心包失败：{}", status);
    }
    let source = find_executable(&temp_dir, core)?;
    let binary_name = format!("{core}.exe");
    fs::create_dir_all(&target_dir)?;
    let target = target_dir.join(&binary_name);
    let temp_target = target_dir.join(format!("{binary_name}.partial"));
    fs::copy(&source, &temp_target)?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&temp_target, &target)?;
    let _ = fs::remove_dir_all(&temp_dir);
    Ok(target)
}

fn prune_versions(core: &str, current_tag: &str) {
    let root = core_root().join(core);
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let mut others: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| entry.file_name() != current_tag)
        .collect();
    others.sort_by_key(|entry| {
        std::cmp::Reverse(entry.metadata().and_then(|meta| meta.modified()).ok())
    });
    for entry in others.into_iter().skip(1) {
        let _ = fs::remove_dir_all(entry.path());
    }
}

async fn install_core(core: &str, release: &ReleaseInfo) -> Result<InstalledCore> {
    let archive = download_asset(core, release).await?;
    let binary = extract_core(core, release, &archive)?;
    let version_line = verify_binary(core, &binary)?;
    let binary_size = fs::metadata(&binary)?.len();
    let _ = fs::remove_file(&archive);
    prune_versions(core, &release.tag);
    crate::logging::info(&format!(
        "核心已安装：{core} {} -> {}（{}）",
        release.tag,
        binary.to_string_lossy(),
        version_line
    ));
    Ok(InstalledCore {
        tag: release.tag.clone(),
        asset: release.asset.name.clone(),
        asset_sha256: release.asset.digest.clone(),
        binary_path: binary.to_string_lossy().to_string(),
        binary_size,
        installed_at: chrono::Local::now().to_rfc3339(),
    })
}

pub async fn check_and_update() -> Result<CoreUpdateOutcome> {
    let lock = update_lock();
    let _guard = lock.lock().await;
    let mut state = read_state();
    let xray_release = latest_release("XTLS/Xray-core", "xray").await?;
    let mihomo_release = latest_release("MetaCubeX/mihomo", "mihomo").await?;
    let current_xray = state
        .xray
        .as_ref()
        .filter(|entry| installed_valid(entry))
        .map(|entry| entry.tag.clone())
        .unwrap_or_else(|| BUNDLED_XRAY_VERSION.to_owned());
    let current_mihomo = state
        .mihomo
        .as_ref()
        .filter(|entry| installed_valid(entry))
        .map(|entry| entry.tag.clone())
        .unwrap_or_else(|| BUNDLED_MIHOMO_VERSION.to_owned());
    let mut updated = Vec::new();
    if current_xray != xray_release.tag {
        crate::logging::info(&format!(
            "发现 Xray 核心更新：{current_xray} -> {}",
            xray_release.tag
        ));
        let installed = install_core("xray", &xray_release).await?;
        updated.push(format!("Xray {}", installed.tag));
        state.xray = Some(installed);
        save_state(&state)?;
    }
    if current_mihomo != mihomo_release.tag {
        crate::logging::info(&format!(
            "发现 Mihomo 核心更新：{current_mihomo} -> {}",
            mihomo_release.tag
        ));
        let installed = install_core("mihomo", &mihomo_release).await?;
        updated.push(format!("Mihomo {}", installed.tag));
        state.mihomo = Some(installed);
        save_state(&state)?;
    }
    let xray = state
        .xray
        .as_ref()
        .filter(|entry| installed_valid(entry))
        .map(|entry| entry.tag.clone())
        .unwrap_or(xray_release.tag);
    let mihomo = state
        .mihomo
        .as_ref()
        .filter(|entry| installed_valid(entry))
        .map(|entry| entry.tag.clone())
        .unwrap_or(mihomo_release.tag);
    if updated.is_empty() {
        crate::logging::info(&format!("核心已是最新：Xray {xray} / Mihomo {mihomo}"));
    } else {
        crate::logging::info(&format!("核心更新完成：{}", updated.join("、")));
    }
    if let Err(error) = crate::xray::sync_bundled_mihomo_update() {
        crate::logging::error(&format!("同步安装目录 mihomo.exe 失败：{error:#}"));
    }
    Ok(CoreUpdateOutcome {
        xray,
        mihomo,
        updated,
    })
}

#[cfg(test)]
mod tests {
    use super::{GithubAsset, GithubRelease, file_sha256, select_asset};
    use std::{
        fs,
        io::Write,
    };

    #[test]
    fn selects_windows_assets_and_requires_official_digest() {
        let release = GithubRelease {
            tag_name: "v1.19.35".into(),
            assets: vec![
                GithubAsset {
                    name: "mihomo-windows-amd64-compatible-v1.19.35.zip".into(),
                    browser_download_url: "https://example.com/compatible".into(),
                    size: 1,
                    digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                },
                GithubAsset {
                    name: "mihomo-windows-amd64-v1.19.35.zip".into(),
                    browser_download_url: "https://example.com/mihomo".into(),
                    size: 2,
                    digest: "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                },
            ],
        };
        let asset = select_asset("mihomo", "v1.19.35", &release).unwrap();
        assert_eq!(asset.name, "mihomo-windows-amd64-v1.19.35.zip");
        assert_eq!(
            asset.digest,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        let missing_digest = GithubRelease {
            tag_name: "v26.11.9".into(),
            assets: vec![GithubAsset {
                name: "Xray-windows-64.zip".into(),
                browser_download_url: "https://example.com/xray".into(),
                size: 1,
                digest: String::new(),
            }],
        };
        assert!(select_asset("xray", "v26.11.9", &missing_digest).is_err());
    }

    #[test]
    fn computes_sha256_for_downloaded_archive() {
        let path = std::env::temp_dir().join("ex1-core-update-test.bin");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"abc").unwrap();
        drop(file);
        assert_eq!(
            file_sha256(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_file(path);
    }
}
