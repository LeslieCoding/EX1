use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zip::ZipArchive;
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
const MAX_ARCHIVE_ENTRIES: usize = 200;
const MAX_ARCHIVE_UNCOMPRESSED: u64 = 512 * 1024 * 1024;
const MAX_CORE_BINARY_SIZE: u64 = 256 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 300 * 1024 * 1024;
const MIN_FREE_SPACE: u64 = 128 * 1024 * 1024;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        free_available: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

pub(crate) fn atomic_replace(temporary: &Path, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let from: Vec<u16> = temporary
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        if target.exists() {
            let _ = fs::remove_file(target);
        }
        fs::rename(temporary, target).or_else(|_| {
            fs::copy(temporary, target)?;
            let _ = fs::remove_file(temporary);
            Ok::<(), anyhow::Error>(())
        })?;
    }
    Ok(())
}

fn free_disk_bytes(directory: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = directory
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(path.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(available)
}

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static STATE_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();

fn state_lock() -> &'static StdMutex<()> {
    STATE_LOCK.get_or_init(|| StdMutex::new(()))
}

pub fn request_cancel() {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn clear_cancel() {
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
}

pub fn cancel_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CoreState {
    #[serde(default)]
    xray: Option<InstalledCore>,
    #[serde(default)]
    mihomo: Option<InstalledCore>,
    #[serde(default)]
    xray_previous: Option<InstalledCore>,
    #[serde(default)]
    mihomo_previous: Option<InstalledCore>,
    #[serde(default)]
    xray_last_good: Option<InstalledCore>,
    #[serde(default)]
    mihomo_last_good: Option<InstalledCore>,
    #[serde(default)]
    xray_pending: Option<InstalledCore>,
    #[serde(default)]
    mihomo_pending: Option<InstalledCore>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledCore {
    tag: String,
    asset: String,
    asset_sha256: String,
    binary_path: String,
    binary_size: u64,
    installed_at: String,
    #[serde(default)]
    binary_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PartialMeta {
    source: String,
    etag: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreUpdateOutcome {
    pub xray: String,
    pub mihomo: String,
    pub updated: Vec<String>,
    pub errors: Vec<String>,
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
    {
        let mut file = File::create(&temporary)?;
        file.write_all(serde_json::to_string_pretty(state)?.as_bytes())?;
        file.sync_all()?;
    }
    atomic_replace(&temporary, &target)
}

fn installed_valid(installed: &InstalledCore) -> bool {
    let path = Path::new(&installed.binary_path);
    path.is_file()
        && fs::metadata(path)
            .map(|metadata| metadata.len() == installed.binary_size)
            .unwrap_or(false)
}

fn installed_hash_valid(installed: &InstalledCore) -> bool {
    if !installed_valid(installed) {
        return false;
    }
    if installed.binary_sha256.is_empty() {
        return true;
    }
    file_sha256(Path::new(&installed.binary_path))
        .map(|hash| hash.eq_ignore_ascii_case(&installed.binary_sha256))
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
    for entry in [
        state.xray.as_ref(),
        state.mihomo.as_ref(),
        state.xray_previous.as_ref(),
        state.mihomo_previous.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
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

fn partial_meta_path(partial: &Path) -> PathBuf {
    PathBuf::from(format!("{}.meta.json", partial.display()))
}

fn read_partial_meta(partial: &Path) -> Option<PartialMeta> {
    fs::read_to_string(partial_meta_path(partial))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn write_partial_meta(partial: &Path, meta: &PartialMeta) {
    let path = partial_meta_path(partial);
    let temporary = path.with_extension("tmp");
    if fs::write(&temporary, serde_json::to_string(meta).unwrap_or_default()).is_ok() {
        let _ = atomic_replace(&temporary, &path);
    }
}

fn remove_partial(partial: &Path) {
    let _ = fs::remove_file(partial);
    let _ = fs::remove_file(partial_meta_path(partial));
}

pub(crate) fn parse_content_range(header: &str, expected_start: u64, expected_total: u64) -> Result<u64> {
    let rest = header
        .trim()
        .strip_prefix("bytes ")
        .ok_or_else(|| anyhow!("Content-Range 格式无效：{header}"))?;
    let (range, total) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("Content-Range 缺少总长度：{header}"))?;
    let (start, end) = range
        .split_once('-')
        .ok_or_else(|| anyhow!("Content-Range 区间无效：{header}"))?;
    let start: u64 = start.trim().parse().context("Content-Range 起点无效")?;
    let end: u64 = end.trim().parse().context("Content-Range 终点无效")?;
    let total: u64 = total.trim().parse().context("Content-Range 总长度无效")?;
    if start != expected_start {
        bail!("Content-Range 起点不一致：期望 {expected_start}，实际 {start}");
    }
    if end < start || end >= total {
        bail!("Content-Range 区间越界：{header}");
    }
    if expected_total > 0 && total != expected_total {
        bail!("Content-Range 总长度与官方资产不一致：{total}/{expected_total}");
    }
    Ok(end + 1)
}

fn etag_compatible(stored: &str, response: &str) -> bool {
    stored.is_empty() || response.is_empty() || stored == response
}

fn partial_source_matches(meta_source: Option<&str>, source: &str) -> bool {
    meta_source.is_some_and(|value| value == source)
}

fn is_symlink_mode(mode: Option<u32>) -> bool {
    matches!(mode, Some(value) if value & 0o170000 == 0o120000)
}

fn select_rollback(
    previous: Option<InstalledCore>,
    last_good: Option<InstalledCore>,
) -> Option<InstalledCore> {
    previous
        .filter(installed_valid)
        .or_else(|| last_good.filter(installed_valid))
}

fn response_etag(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn download_once(
    url: &str,
    use_proxy: bool,
    partial: &Path,
    asset: &GithubAsset,
) -> Result<()> {
    if cancel_requested() {
        bail!("核心更新已取消");
    }
    if asset.size > MAX_DOWNLOAD_BYTES {
        bail!("核心资产超过下载大小上限：{} 字节", asset.size);
    }
    let source = source_label(url);
    let mut existing = fs::metadata(partial).map(|metadata| metadata.len()).unwrap_or(0);
    if asset.size > 0 && existing > asset.size {
        remove_partial(partial);
        existing = 0;
    }
    if existing > 0 {
        let meta = read_partial_meta(partial);
        let consistent = partial_source_matches(meta.as_ref().map(|meta| meta.source.as_str()), &source)
            && existing < asset.size.max(1);
        if !consistent {
            remove_partial(partial);
            existing = 0;
        }
    }
    let previous_meta = read_partial_meta(partial).unwrap_or_default();
    let client = http_client(600, use_proxy)?;
    let mut request = client.get(url);
    if existing > 0 {
        request = request.header("Range", format!("bytes={existing}-"));
        if !previous_meta.etag.is_empty() {
            request = request.header("If-Range", previous_meta.etag.clone());
        }
    }
    let mut response = tokio::time::timeout(Duration::from_secs(30), request.send())
        .await
        .context("连接下载服务器超时")?
        .context("连接下载服务器失败")?;
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
        remove_partial(partial);
        bail!("断点区间失效，重新下载");
    }
    if !status.is_success() {
        bail!("核心下载服务器返回 HTTP {}", status.as_u16());
    }
    if let Some(length) = response.content_length() {
        let limit = if asset.size > 0 { asset.size } else { MAX_DOWNLOAD_BYTES };
        if length > limit {
            bail!("核心下载响应过大：{length} 字节");
        }
    }
    let append = existing > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
    let response_etag = response_etag(&response);
    if append {
        let range_header = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .context("服务器返回 206 但缺少 Content-Range")?;
        let range_end = parse_content_range(range_header, existing, asset.size)?;
        if !etag_compatible(&previous_meta.etag, &response_etag) {
            remove_partial(partial);
            bail!("下载镜像 ETag 不一致，已清除旧分片重新下载");
        }
        let remaining = range_end.saturating_sub(existing);
        if response
            .content_length()
            .is_some_and(|length| length != remaining)
        {
            remove_partial(partial);
            bail!("Content-Range 与响应长度不一致");
        }
    } else if existing > 0 {
        remove_partial(partial);
        existing = 0;
    }
    let next_meta = PartialMeta {
        source: source.clone(),
        etag: if response_etag.is_empty() {
            previous_meta.etag.clone()
        } else {
            response_etag.clone()
        },
    };
    write_partial_meta(partial, &next_meta);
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
    loop {
        if cancel_requested() {
            bail!("核心更新已取消");
        }
        let chunk = tokio::time::timeout(Duration::from_secs(60), response.chunk())
            .await
            .context("读取核心数据超时")?
            .context("读取核心数据失败")?;
        let Some(chunk) = chunk else { break };
        downloaded += chunk.len() as u64;
        let limit = if asset.size > 0 { asset.size } else { MAX_DOWNLOAD_BYTES };
        if downloaded > limit {
            remove_partial(partial);
            bail!("核心包下载超过官方大小上限");
        }
        file.write_all(&chunk)?;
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
        remove_partial(partial);
        bail!("核心包 SHA-256 校验失败，已隔离并删除损坏分片");
    }
    write_partial_meta(partial, &next_meta);
    crate::logging::info(&format!(
        "核心下载校验通过：{}（{downloaded} 字节，SHA-256 {actual}）",
        asset.name
    ));
    Ok(())
}

async fn download_asset(core: &str, release: &ReleaseInfo) -> Result<PathBuf> {
    let directory = core_root().join("downloads");
    fs::create_dir_all(&directory)?;
    let needed = release
        .asset
        .size
        .saturating_add(MIN_FREE_SPACE)
        .max(MIN_FREE_SPACE);
    if let Some(free) = free_disk_bytes(&directory)
        && free < needed
    {
        bail!("磁盘剩余空间不足：需要至少 {} MB，可用 {} MB", needed / 1024 / 1024, free / 1024 / 1024);
    }
    let partial = directory.join(format!("{core}-{}.partial", release.asset.name));
    let urls = download_urls(core, release);
    let mut last_error: Option<anyhow::Error> = None;
    for round in 0..2 {
        for url in &urls {
            if cancel_requested() {
                bail!("核心更新已取消");
            }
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
                        if cancel_requested() {
                            return Err(anyhow!("核心更新已取消"));
                        }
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

fn safe_entry_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains(':')
        || name.contains('\\')
    {
        return false;
    }
    !name.split('/').any(|part| part == ".." || part.is_empty())
}

fn extract_core_binary(core: &str, release: &ReleaseInfo, archive_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let archive_file = File::open(archive_path).context("打开核心归档失败")?;
    let mut archive = ZipArchive::new(archive_file).context("解析核心归档失败")?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("核心归档条目数量异常：{}", archive.len());
    }
    let mut candidates: Vec<(usize, String, u64)> = Vec::new();
    let mut total_uncompressed = 0u64;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).context("读取核心归档条目失败")?;
        let name = entry.name().to_owned();
        if !safe_entry_name(&name) {
            bail!("核心归档包含不安全路径：{name}");
        }
        if is_symlink_mode(entry.unix_mode()) {
            bail!("核心归档包含符号链接：{name}");
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_ARCHIVE_UNCOMPRESSED {
            bail!("核心归档解压后体积异常");
        }
        if entry.is_dir() {
            continue;
        }
        if entry.size() > MAX_CORE_BINARY_SIZE {
            bail!("核心归档内文件过大：{name}");
        }
        let lower = name.to_lowercase();
        if lower.ends_with(".exe") {
            let filename = lower.rsplit('/').next().unwrap_or(&lower);
            let priority = if filename == format!("{core}.exe") {
                0
            } else if filename.contains(core) {
                1
            } else {
                2
            };
            candidates.push((priority, name, entry.size()));
        }
    }
    candidates.sort_by_key(|(priority, name, _)| (*priority, name.clone()));
    let (_, name, expected_size) = candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("核心压缩包内未找到可执行文件"))?;
    let target_dir = core_root().join(core).join(&release.tag);
    fs::create_dir_all(&target_dir)?;
    let binary_name = format!("{core}.exe");
    let final_path = target_dir.join(&binary_name);
    let staged_path = target_dir.join(format!("{binary_name}.staging"));
    let _ = fs::remove_file(&staged_path);
    let mut entry = archive.by_name(&name).context("读取核心可执行文件失败")?;
    let mut output = File::create(&staged_path).context("创建核心暂存文件失败")?;
    let copied = std::io::copy(&mut entry, &mut output).context("解压核心可执行文件失败")?;
    output.sync_all()?;
    if copied != expected_size {
        let _ = fs::remove_file(&staged_path);
        bail!("核心可执行文件解压不完整");
    }
    Ok((staged_path, final_path))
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

fn prune_versions(core: &str, keep_tags: &[String]) {
    let root = core_root().join(core);
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !keep_tags.iter().any(|tag| tag == &name) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

async fn install_core(core: &str, release: &ReleaseInfo) -> Result<InstalledCore> {
    let archive = download_asset(core, release).await?;
    let (staged, target) = match extract_core_binary(core, release, &archive) {
        Ok(paths) => paths,
        Err(error) => {
            let _ = fs::remove_file(&archive);
            return Err(error);
        }
    };
    let version_line = match verify_binary(core, &staged) {
        Ok(line) => line,
        Err(error) => {
            let _ = fs::remove_file(&staged);
            let _ = fs::remove_file(&archive);
            return Err(error);
        }
    };
    let binary_size = fs::metadata(&staged)?.len();
    let binary_sha256 = file_sha256(&staged)?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&staged, &target)?;
    let _ = fs::remove_file(&archive);
    let _ = fs::remove_file(partial_meta_path(&archive));
    crate::logging::info(&format!(
        "核心已安装：{core} {} -> {}（{}，SHA-256 {binary_sha256}）",
        release.tag,
        target.to_string_lossy(),
        version_line
    ));
    Ok(InstalledCore {
        tag: release.tag.clone(),
        asset: release.asset.name.clone(),
        asset_sha256: release.asset.digest.clone(),
        binary_path: target.to_string_lossy().to_string(),
        binary_size,
        installed_at: chrono::Local::now().to_rfc3339(),
        binary_sha256,
    })
}

pub async fn check_and_update() -> Result<CoreUpdateOutcome> {
    let lock = update_lock();
    let _guard = lock.lock().await;
    clear_cancel();
    let mut state = read_state();
    let mut updated = Vec::new();
    let mut errors = Vec::new();

    let mut xray_release = None;
    match latest_release("XTLS/Xray-core", "xray").await {
        Ok(release) => xray_release = Some(release),
        Err(error) => errors.push(format!("Xray 检查失败：{error:#}")),
    }
    if let Some(release) = xray_release {
        let current = state
            .xray
            .as_ref()
            .filter(|entry| installed_valid(entry))
            .map(|entry| entry.tag.clone())
            .unwrap_or_else(|| BUNDLED_XRAY_VERSION.to_owned());
        if current != release.tag {
            crate::logging::info(&format!(
                "发现 Xray 核心更新：{current} -> {}",
                release.tag
            ));
            match install_core("xray", &release).await {
                Ok(installed) => {
                    let keep_tags = [
                        installed.tag.clone(),
                        state
                            .xray
                            .as_ref()
                            .filter(|entry| installed_valid(entry))
                            .map(|entry| entry.tag.clone())
                            .unwrap_or_default(),
                        state
                            .xray_last_good
                            .as_ref()
                            .map(|entry| entry.tag.clone())
                            .unwrap_or_default(),
                    ];
                    if state.xray.as_ref().is_some_and(installed_valid) {
                        state.xray_previous = state.xray.clone();
                    } else {
                        state.xray_previous = None;
                    }
                    let tag = installed.tag.clone();
                    state.xray_pending = Some(installed.clone());
                    state.xray = Some(installed);
                    updated.push(format!("Xray {tag}"));
                    if let Err(error) = save_state(&state) {
                        updated.pop();
                        errors.push(format!("Xray 状态保存失败：{error:#}"));
                    } else {
                        prune_versions(
                            "xray",
                            &keep_tags
                                .into_iter()
                                .filter(|tag| !tag.is_empty())
                                .collect::<Vec<_>>(),
                        );
                    }
                }
                Err(error) => errors.push(format!("Xray 更新失败：{error:#}")),
            }
        }
    }

    let mut mihomo_release = None;
    match latest_release("MetaCubeX/mihomo", "mihomo").await {
        Ok(release) => mihomo_release = Some(release),
        Err(error) => errors.push(format!("Mihomo 检查失败：{error:#}")),
    }
    if let Some(release) = mihomo_release {
        let current = state
            .mihomo
            .as_ref()
            .filter(|entry| installed_valid(entry))
            .map(|entry| entry.tag.clone())
            .unwrap_or_else(|| BUNDLED_MIHOMO_VERSION.to_owned());
        if current != release.tag {
            crate::logging::info(&format!(
                "发现 Mihomo 核心更新：{current} -> {}",
                release.tag
            ));
            match install_core("mihomo", &release).await {
                Ok(installed) => {
                    let keep_tags = [
                        installed.tag.clone(),
                        state
                            .mihomo
                            .as_ref()
                            .filter(|entry| installed_valid(entry))
                            .map(|entry| entry.tag.clone())
                            .unwrap_or_default(),
                        state
                            .mihomo_last_good
                            .as_ref()
                            .map(|entry| entry.tag.clone())
                            .unwrap_or_default(),
                    ];
                    if state.mihomo.as_ref().is_some_and(installed_valid) {
                        state.mihomo_previous = state.mihomo.clone();
                    } else {
                        state.mihomo_previous = None;
                    }
                    let tag = installed.tag.clone();
                    state.mihomo_pending = Some(installed.clone());
                    state.mihomo = Some(installed);
                    updated.push(format!("Mihomo {tag}"));
                    if let Err(error) = save_state(&state) {
                        updated.pop();
                        errors.push(format!("Mihomo 状态保存失败：{error:#}"));
                    } else {
                        prune_versions(
                            "mihomo",
                            &keep_tags
                                .into_iter()
                                .filter(|tag| !tag.is_empty())
                                .collect::<Vec<_>>(),
                        );
                    }
                }
                Err(error) => errors.push(format!("Mihomo 更新失败：{error:#}")),
            }
        }
    }

    let xray = xray_version();
    let mihomo = mihomo_version();
    if updated.is_empty() && errors.is_empty() {
        crate::logging::info(&format!("核心已是最新：Xray {xray} / Mihomo {mihomo}"));
    } else {
        if !updated.is_empty() {
            crate::logging::info(&format!("核心更新成功项：{}", updated.join("、")));
        }
        for error in &errors {
            crate::logging::error(&format!("核心更新失败项：{error}"));
        }
    }
    Ok(CoreUpdateOutcome {
        xray,
        mihomo,
        updated,
        errors,
    })
}

pub fn pending_cores() -> Vec<String> {
    let state = read_state();
    let mut pending = Vec::new();
    if let Some(entry) = state.xray_pending.as_ref() {
        pending.push(format!("Xray {}", entry.tag));
    }
    if let Some(entry) = state.mihomo_pending.as_ref() {
        pending.push(format!("Mihomo {}", entry.tag));
    }
    pending
}

pub fn active_is_healthy(core: &str) -> bool {
    let state = read_state();
    let (active, last_good) = if core == "xray" {
        (state.xray.as_ref(), state.xray_last_good.as_ref())
    } else {
        (state.mihomo.as_ref(), state.mihomo_last_good.as_ref())
    };
    match (active, last_good) {
        (Some(active), Some(good)) => {
            active.tag == good.tag && installed_hash_valid(good) && installed_valid(active)
        }
        _ => false,
    }
}

pub fn mark_healthy(updated: &[String]) {
    let _guard = state_lock().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = read_state();
    let mut changed = false;
    if updated.iter().any(|item| item.starts_with("Xray "))
        && let Some(current) = state.xray.clone().filter(|entry| installed_hash_valid(entry))
    {
        state.xray_last_good = Some(current);
        state.xray_pending = None;
        changed = true;
    }
    if updated.iter().any(|item| item.starts_with("Mihomo "))
        && let Some(current) = state.mihomo.clone().filter(|entry| installed_hash_valid(entry))
    {
        state.mihomo_last_good = Some(current);
        state.mihomo_pending = None;
        changed = true;
    }
    if changed {
        if let Err(error) = save_state(&state) {
            crate::logging::error(&format!("保存核心健康标记失败：{error:#}"));
            return;
        }
        if let Err(error) = crate::xray::sync_bundled_mihomo_update() {
            crate::logging::error(&format!("同步安装目录 mihomo.exe 失败：{error:#}"));
        }
        crate::logging::info(&format!(
            "核心已通过启动与连通验证，标记为 last-known-good：{}",
            updated.join("、")
        ));
    }
}

pub fn rollback_updated(updated: &[String]) -> Vec<String> {
    let _guard = state_lock().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = read_state();
    let mut rolled_back = Vec::new();
    if updated.iter().any(|item| item.starts_with("Xray ")) {
        let rollback = select_rollback(state.xray_previous.clone(), state.xray_last_good.clone());
        if let Some(previous) = rollback {
            rolled_back.push(format!("Xray {}", previous.tag));
            state.xray = Some(previous);
            state.xray_pending = None;
        }
    }
    if updated.iter().any(|item| item.starts_with("Mihomo ")) {
        let rollback = select_rollback(state.mihomo_previous.clone(), state.mihomo_last_good.clone());
        if let Some(previous) = rollback {
            rolled_back.push(format!("Mihomo {}", previous.tag));
            state.mihomo = Some(previous);
            state.mihomo_pending = None;
        }
    }
    if !rolled_back.is_empty() {
        if let Err(error) = save_state(&state) {
            crate::logging::error(&format!("核心回滚状态保存失败：{error:#}"));
        }
        let keep_xray: Vec<String> = [state.xray.as_ref(), state.xray_previous.as_ref(), state.xray_last_good.as_ref()]
            .into_iter()
            .flatten()
            .map(|entry| entry.tag.clone())
            .collect();
        let keep_mihomo: Vec<String> = [state.mihomo.as_ref(), state.mihomo_previous.as_ref(), state.mihomo_last_good.as_ref()]
            .into_iter()
            .flatten()
            .map(|entry| entry.tag.clone())
            .collect();
        prune_versions("xray", &keep_xray);
        prune_versions("mihomo", &keep_mihomo);
        if let Err(error) = crate::xray::sync_bundled_mihomo_update() {
            crate::logging::error(&format!("回滚后同步 mihomo.exe 失败：{error:#}"));
        }
    }
    rolled_back
}

#[cfg(test)]
mod tests {
    use super::{
        GithubAsset, GithubRelease, InstalledCore, atomic_replace, cancel_requested, clear_cancel,
        etag_compatible, file_sha256, is_symlink_mode, parse_content_range,
        partial_source_matches, request_cancel, safe_entry_name, select_asset, select_rollback,
    };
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
    fn rejects_unsafe_archive_entry_paths() {
        assert!(safe_entry_name("xray.exe"));
        assert!(safe_entry_name("folder/mihomo-windows-amd64.exe"));
        assert!(!safe_entry_name("../evil.exe"));
        assert!(!safe_entry_name("folder/../../evil.exe"));
        assert!(!safe_entry_name("/absolute.exe"));
        assert!(!safe_entry_name("C:/windows/evil.exe"));
        assert!(!safe_entry_name(r"folder\evil.exe"));
        assert!(!safe_entry_name(""));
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

    #[test]
    fn validates_content_range_start_and_total() {
        assert_eq!(parse_content_range("bytes 100-199/1000", 100, 1000).unwrap(), 200);
        assert!(parse_content_range("bytes 0-99/1000", 100, 1000).is_err());
        assert!(parse_content_range("bytes 100-199/999", 100, 1000).is_err());
        assert!(parse_content_range("bytes 100-200/200", 100, 200).is_err());
        assert!(parse_content_range("bytes */1000", 100, 1000).is_err());
    }

    #[test]
    fn cancellation_flag_is_observable_and_resettable() {
        clear_cancel();
        assert!(!cancel_requested());
        request_cancel();
        assert!(cancel_requested());
        clear_cancel();
        assert!(!cancel_requested());
    }

    #[test]
    fn archive_symlinks_and_mirror_etag_rules_are_rejected() {
        assert!(is_symlink_mode(Some(0o120777)));
        assert!(!is_symlink_mode(Some(0o100755)));
        assert!(!is_symlink_mode(None));
        assert!(etag_compatible("", "abc"));
        assert!(etag_compatible("abc", ""));
        assert!(etag_compatible("abc", "abc"));
        assert!(!etag_compatible("abc", "def"));
        assert!(partial_source_matches(Some("ghfast.top"), "ghfast.top"));
        assert!(!partial_source_matches(Some("other"), "ghfast.top"));
        assert!(!partial_source_matches(None, "ghfast.top"));
    }

    #[test]
    fn rollback_prefers_previous_then_last_known_good() {
        let entry = |tag: &str, path: &str| InstalledCore {
            tag: tag.into(),
            asset: "a.zip".into(),
            asset_sha256: "hash".into(),
            binary_path: path.into(),
            binary_size: 0,
            installed_at: String::new(),
            binary_sha256: String::new(),
        };
        let missing = entry("old", "Z:/definitely-missing/ex1-core.exe");
        let real_path = std::env::temp_dir().join("ex1-rollback-good.bin");
        fs::write(&real_path, b"ok").unwrap();
        let mut good = entry("good", real_path.to_string_lossy().as_ref());
        good.binary_size = 2;
        assert!(select_rollback(Some(missing.clone()), Some(good.clone())).is_some());
        assert_eq!(
            select_rollback(Some(missing.clone()), Some(good.clone())).unwrap().tag,
            "good"
        );
        assert!(select_rollback(Some(missing.clone()), None).is_none());
        assert_eq!(select_rollback(None, Some(good)).unwrap().tag, "good");
        let _ = fs::remove_file(real_path);
    }

    #[test]
    fn atomic_replace_overwrites_existing_target() {
        let directory = std::env::temp_dir().join("ex1-atomic-test");
        let _ = fs::create_dir_all(&directory);
        let temporary = directory.join("state.tmp");
        let target = directory.join("state.json");
        fs::write(&temporary, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        atomic_replace(&temporary, &target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(!temporary.exists());
        let _ = fs::remove_dir_all(directory);
    }
}
