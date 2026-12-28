use crate::{
    models::{CoreKind, CorePreference, Node, PersistedState, PublicState, resolve_core},
    system_proxy, tun,
};
use anyhow::{Context, Result, anyhow};
use serde_json::json;
use std::{
    ffi::c_void,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::AtomicBool,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, path::BaseDirectory};

const TH32CS_SNAPPROCESS: u32 = 0x00000002;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SYNCHRONIZE: u32 = 0x00100000;
const WAIT_OBJECT_0: u32 = 0;

#[repr(C)]
struct ProcessEntry32 {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    thread_count: u32,
    parent_process_id: u32,
    priority_class_base: i32,
    flags: u32,
    exe_file: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32) -> i32;
    fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32) -> i32;
    fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
    fn QueryFullProcessImageNameW(
        process: *mut c_void,
        flags: u32,
        exe_name: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetProcessTimes(
        process: *mut c_void,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn GetProcessIoCounters(process: *mut c_void, counters: *mut IoCounters) -> i32;
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        free_available: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | self.low as u64
    }
}

#[link(name = "psapi")]
unsafe extern "system" {
    fn GetProcessMemoryInfo(
        process: *mut c_void,
        counters: *mut ProcessMemoryCounters,
        size: u32,
    ) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IoCounters {
    read_operations: u64,
    write_operations: u64,
    other_operations: u64,
    read_bytes: u64,
    write_bytes: u64,
    other_bytes: u64,
}

const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_VM_READ: u32 = 0x0010;
const THREAD_ACCESS: u32 = PROCESS_QUERY_INFORMATION | PROCESS_VM_READ;

struct OwnedHandle(*mut c_void);

impl OwnedHandle {
    fn new(handle: *mut c_void) -> Option<Self> {
        (!handle.is_null() && handle != -1isize as *mut c_void).then_some(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn normalize_windows_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().replace('/', "\\");
    text.strip_prefix("\\\\?\\").unwrap_or(&text).to_lowercase()
}

fn should_cleanup_process(parent_pid: u32, current_pid: u32, include_children: bool) -> bool {
    include_children || parent_pid != current_pid
}

fn process_path(handle: &OwnedHandle) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let mut length = buffer.len() as u32;
    let success =
        unsafe { QueryFullProcessImageNameW(handle.0, 0, buffer.as_mut_ptr(), &mut length) };
    (success != 0 && length > 0)
        .then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize])))
}

fn cleanup_cores(include_current_children: bool) -> Result<usize> {
    let mut core_paths = vec![
        binary_path(),
        mihomo_path(),
        bundled_xray_path(),
        bundled_mihomo_path(),
    ];
    core_paths.extend(crate::core_update::managed_binaries());
    let targets: Vec<String> = core_paths
        .iter()
        .map(|path| normalize_windows_path(path))
        .collect();
    let snapshot = OwnedHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
        .ok_or_else(|| anyhow!("无法枚举残留代理核心"))?;
    let mut entry = ProcessEntry32 {
        size: std::mem::size_of::<ProcessEntry32>() as u32,
        usage: 0,
        process_id: 0,
        default_heap_id: 0,
        module_id: 0,
        thread_count: 0,
        parent_process_id: 0,
        priority_class_base: 0,
        flags: 0,
        exe_file: [0; 260],
    };
    let current_pid = std::process::id();
    let mut killed = 0;
    let mut errors = Vec::new();
    let mut has_process = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while has_process {
        let name_length = entry
            .exe_file
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(entry.exe_file.len());
        let name = String::from_utf16_lossy(&entry.exe_file[..name_length]);
        let is_core =
            name.eq_ignore_ascii_case("xray.exe") || name.eq_ignore_ascii_case("mihomo.exe");
        if is_core
            && should_cleanup_process(
                entry.parent_process_id,
                current_pid,
                include_current_children,
            )
        {
            let query = OwnedHandle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.process_id)
            });
            let path = query.as_ref().and_then(process_path);
            let is_ex1_core = path.is_some_and(|path| {
                let path = normalize_windows_path(&path);
                targets.iter().any(|target| target == &path)
            });
            if is_ex1_core {
                let process = OwnedHandle::new(unsafe {
                    OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, entry.process_id)
                });
                match process {
                    Some(process) => {
                        let terminated = unsafe { TerminateProcess(process.0, 1) } != 0;
                        if terminated {
                            killed += 1;
                            if unsafe { WaitForSingleObject(process.0, 5000) } != WAIT_OBJECT_0 {
                                errors.push(format!("核心 PID {} 未及时退出", entry.process_id));
                            }
                        } else {
                            errors.push(format!("无法结束核心 PID {}", entry.process_id));
                        }
                    }
                    None => errors.push(format!("无法打开核心 PID {}", entry.process_id)),
                }
            }
        }
        has_process = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    if errors.is_empty() {
        Ok(killed)
    } else {
        Err(anyhow!(errors.join("；")))
    }
}

pub fn cleanup_startup_cores(port: u16) -> Result<()> {
    tun::stop(port);
    cleanup_cores(true).map(|_| ())
}

#[derive(Default, Clone, Copy)]
struct ResourceState {
    rss_bytes: Option<u64>,
    cpu_seconds: Option<f64>,
    io_bytes: Option<u64>,
    sampled_at_ms: i64,
    throughput_mbps: Option<f64>,
}

fn query_core_resources(pid: u32) -> ResourceState {
    let Some(handle) = OwnedHandle::new(unsafe {
        OpenProcess(THREAD_ACCESS | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
    }) else {
        return ResourceState::default();
    };
    let mut memory = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    let rss_bytes = (unsafe {
        GetProcessMemoryInfo(handle.0, &mut memory, memory.cb)
    } != 0)
        .then_some(memory.working_set_size as u64);
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let cpu_seconds = (unsafe {
        GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user)
    } != 0)
        .then(|| (kernel.as_u64() + user.as_u64()) as f64 / 10_000_000.0);
    let mut io = IoCounters::default();
    let io_bytes = (unsafe { GetProcessIoCounters(handle.0, &mut io) } != 0)
        .then_some(io.read_bytes.saturating_add(io.write_bytes));
    ResourceState {
        rss_bytes,
        cpu_seconds,
        io_bytes,
        sampled_at_ms: crate::quality::now_ms(),
        throughput_mbps: None,
    }
}

pub struct RuntimeState {
    pub persisted: PersistedState,
    pub running: bool,
    pub last_error: Option<String>,
    pub update: Option<crate::update::UpdateInfo>,
    pub refreshing: bool,
    pub refresh_progress: Option<crate::models::RefreshProgress>,
    pub refresh_cancel: Arc<AtomicBool>,
    pub pending_core_activation: Vec<String>,
    pub generation: u64,
    pub subscription_revision: u64,
    active_core: Option<CoreKind>,
    active_node: Option<Node>,
    active_port: Option<u16>,
    active_tun: bool,
    child: Option<Child>,
    pub switch_decider: crate::quality::SwitchDecider,
    pub connection_state: Option<String>,
    pub connection_since: Option<i64>,
    pub connection_reason: Option<String>,
    pub last_switch_reason: Option<String>,
    pub last_check_at: Option<i64>,
    pub consecutive_failures: u32,
    pub recovery_attempts: u32,
    resource_sample: Mutex<Option<ResourceState>>,
}

static APP: OnceLock<AppHandle> = OnceLock::new();

pub fn set_app_handle(handle: &AppHandle) {
    let _ = APP.set(handle.clone());
}

pub fn emit_state(state: &PublicState) {
    if let Some(app) = APP.get() {
        let _ = app.emit("ex1-state", state);
    }
}

pub fn quit_app() {
    if let Some(app) = APP.get() {
        app.exit(0);
    }
}

impl RuntimeState {
    pub fn load() -> Self {
        let mut persisted: PersistedState = fs::read_to_string(config_file())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let migrated = persisted.migrate_legacy_update_interval();
        let state = Self {
            persisted,
            running: false,
            last_error: None,
            update: None,
            refreshing: false,
            refresh_progress: None,
            refresh_cancel: Arc::new(AtomicBool::new(false)),
            pending_core_activation: Vec::new(),
            generation: 0,
            subscription_revision: 0,
            active_core: None,
            active_node: None,
            active_port: None,
            active_tun: false,
            child: None,
            switch_decider: crate::quality::SwitchDecider::default(),
            connection_state: Some("disconnected".into()),
            connection_since: None,
            connection_reason: None,
            last_switch_reason: None,
            last_check_at: None,
            consecutive_failures: 0,
            recovery_attempts: 0,
            resource_sample: Mutex::new(None),
        };
        if migrated {
            crate::logging::info("旧版默认订阅更新间隔已一次性迁移为 15 分钟");
            if let Err(error) = state.save() {
                crate::logging::error(&format!("保存订阅间隔迁移失败：{error:#}"));
            }
        }
        state
    }

    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn bump_subscription_revision(&mut self) {
        self.subscription_revision = self.subscription_revision.wrapping_add(1);
    }

    pub fn save(&self) -> Result<()> {
        let path = config_file();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        crate::paths::restrict_permissions(&path);
        let temporary = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&self.persisted)?;
        fs::write(&temporary, &text)?;
        crate::core_update::atomic_replace(&temporary, &path)?;
        crate::paths::restrict_permissions(&path);
        Ok(())
    }

    pub fn public(&self) -> PublicState {
        let mut public = PublicState::from_parts(
            self.persisted.clone(),
            self.running,
            self.last_error.clone(),
            self.update.clone(),
            self.active_core,
        );
        public.refreshing = self.refreshing;
        public.refresh_progress = self.refresh_progress.clone();
        public.diagnostics = self.diagnostics();
        public
    }

    fn sample_resources(&self) -> ResourceState {
        let current = self
            .child
            .as_ref()
            .map(|child| query_core_resources(child.id()))
            .unwrap_or_default();
        let mut guard = self
            .resource_sample
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if current.io_bytes.is_some() || current.rss_bytes.is_some() {
            let mut next = current;
            if let Some(previous) = *guard
                && next.sampled_at_ms > previous.sampled_at_ms
                && let (Some(previous_bytes), Some(current_bytes)) =
                    (previous.io_bytes, next.io_bytes)
            {
                let seconds = (next.sampled_at_ms - previous.sampled_at_ms) as f64 / 1000.0;
                if seconds > 0.0 {
                    next.throughput_mbps = Some(
                        (current_bytes.saturating_sub(previous_bytes) as f64 * 8.0
                            / 1_000_000.0
                            / seconds)
                            .max(0.0),
                    );
                }
            }
            *guard = Some(next);
            next
        } else {
            *guard = None;
            ResourceState::default()
        }
    }

    pub fn is_transfer_active(&self) -> bool {
        self.sample_resources().throughput_mbps.unwrap_or(0.0) >= 0.2
    }

    pub fn diagnostics(&self) -> crate::models::DiagnosticsSnapshot {
        let now = crate::quality::now_ms();
        let namespace = self
            .persisted
            .current_subscription
            .as_deref()
            .unwrap_or("");
        let current_id = self
            .current_node()
            .ok()
            .map(|node| crate::quality::stable_node_id(namespace, &node));
        let connection_state = if let Some(explicit) = self.connection_state.as_deref() {
            match explicit {
                "connecting" | "stopping" | "error" | "disconnected" => explicit,
                _ if self.running && self.consecutive_failures >= 2 => "degraded",
                _ if self.running => "connected",
                _ if self.persisted.proxy_enabled && self.recovery_attempts > 0 => "recovering",
                _ if self.persisted.proxy_enabled => "error",
                _ => "disconnected",
            }
        } else if self.running {
            if self.consecutive_failures >= 2 {
                "degraded"
            } else {
                "connected"
            }
        } else if self.persisted.proxy_enabled {
            if self.recovery_attempts > 0 {
                "recovering"
            } else {
                "error"
            }
        } else {
            "disconnected"
        };
        let resources = self.sample_resources();
        let quality_entry = current_id
            .as_ref()
            .and_then(|id| self.persisted.quality.get(id));
        let throughput_mbps = resources.throughput_mbps;
        crate::models::DiagnosticsSnapshot {
            connection_state: connection_state.to_owned(),
            reason: self
                .connection_reason
                .clone()
                .or_else(|| self.last_error.clone()),
            last_switch_reason: self.last_switch_reason.clone(),
            last_check_at: self.last_check_at,
            consecutive_failures: self.consecutive_failures,
            recovery_attempts: self.recovery_attempts,
            current_node_id: current_id.clone(),
            strategy: self.persisted.selection_strategy,
            quality: quality_entry.map(|samples| samples.score(now)),
            latency_trend: quality_entry
                .map(|samples| samples.latency_trend(8))
                .unwrap_or_default(),
            connection_since: self.connection_since,
            core_cpu_seconds: resources.cpu_seconds,
            core_rss_bytes: resources.rss_bytes,
            core_throughput_mbps: throughput_mbps,
            active_transfer: throughput_mbps.unwrap_or(0.0) >= 0.2,
            subscription_revision: self.subscription_revision,
        }
    }

    pub fn core_exited(&mut self) -> bool {
        if !self.persisted.proxy_enabled || !self.running {
            return false;
        }
        match self.child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(None)),
            None => true,
        }
    }

    pub fn current_node(&self) -> Result<Node> {
        let subscription = self
            .persisted
            .subscriptions
            .iter()
            .find(|item| Some(&item.id) == self.persisted.current_subscription.as_ref())
            .ok_or_else(|| anyhow!("请先添加并选择订阅"))?;
        subscription
            .nodes
            .iter()
            .find(|node| {
                Some(&node.name) == self.persisted.current_node.as_ref()
                    && !crate::models::is_subscription_info_node_name(&node.name)
                    && (!self.persisted.auto_select
                        || !crate::models::is_auto_select_excluded_node_name(&node.name))
            })
            .cloned()
            .or_else(|| {
                subscription
                    .nodes
                    .iter()
                    .find(|node| crate::models::is_auto_selectable_node(node))
                    .cloned()
            })
            .ok_or_else(|| anyhow!("当前订阅没有可连接节点"))
    }

    pub fn restart(&mut self) -> Result<()> {
        self.connection_state = Some("connecting".into());
        let result = self.restart_inner();
        match &result {
            Ok(()) => {
                self.connection_state = Some(
                    if self.consecutive_failures >= 2 {
                        "degraded"
                    } else {
                        "connected"
                    }
                    .into(),
                );
                if self.connection_since.is_none() {
                    self.connection_since = Some(crate::quality::now_ms());
                }
                self.connection_reason = None;
            }
            Err(error) => {
                self.connection_state = Some(if self.running { "degraded" } else { "error" }.into());
                self.connection_reason = Some(format!("{error:#}"));
            }
        }
        result
    }

    fn restart_inner(&mut self) -> Result<()> {
        let node = self.current_node()?;
        let port = self.persisted.proxy_port;
        let tun_enabled = self.persisted.tun_enabled;
        let core = resolve_core(self.persisted.core_preference, &node.protocol, tun_enabled);
        if self.running
            && self.active_core == Some(core)
            && self.active_port == Some(port)
            && self.active_tun == tun_enabled
            && self
                .active_node
                .as_ref()
                .is_some_and(|active| active.has_same_connection(&node))
        {
            return Ok(());
        }
        if !self.running && port_open(port) {
            return Err(anyhow!(
                "代理端口 {} 仍被其他进程占用",
                crate::system_proxy::ex1_address(port)
            ));
        }
        let preference = match self.persisted.core_preference {
            CorePreference::Auto => "自动",
            CorePreference::Xray => "固定 Xray",
            CorePreference::Mihomo => "固定 Mihomo",
        };
        crate::logging::info(&format!(
            "启动代理核心：节点={}，协议={}，核心={}，核心偏好={preference}，TUN={}，端口={port}",
            node.name,
            node.protocol,
            core.as_str(),
            tun_enabled
        ));
        let candidate = PreparedCore::prepare(&node, core, port, tun_enabled)?;
        let previous_node = self.active_node.clone();
        let previous_core = self.active_core;
        let previous_port = self.active_port.unwrap_or(port);
        let previous_tun = self.active_tun;
        let was_running = self.running;
        self.stop_core_process()?;
        match self.start_prepared(candidate) {
            Ok(()) => {
                self.active_node = Some(node);
                self.active_core = Some(core);
                self.active_port = Some(port);
                self.active_tun = tun_enabled;
                self.running = true;
                self.bump_generation();
                Ok(())
            }
            Err(error) => {
                let _ = self.stop_core_process();
                if was_running
                    && let Some(previous_node) = previous_node
                {
                    let previous_core = previous_core.unwrap_or_else(|| {
                        resolve_core(
                            self.persisted.core_preference,
                            &previous_node.protocol,
                            previous_tun,
                        )
                    });
                    crate::logging::error(&format!(
                        "新核心启动失败，尝试恢复原配置：{error:#}"
                    ));
                    let rollback = PreparedCore::prepare(
                        &previous_node,
                        previous_core,
                        previous_port,
                        previous_tun,
                    )
                    .and_then(|prepared| {
                        self.start_prepared(prepared)?;
                        self.active_node = Some(previous_node.clone());
                        self.active_core = Some(previous_core);
                        self.active_port = Some(previous_port);
                        self.active_tun = previous_tun;
                        self.running = true;
                        Ok(())
                    });
                    match rollback {
                        Ok(()) => {
                            crate::logging::info(&format!(
                                "已恢复原核心：节点={}，核心={}，端口={previous_port}",
                                previous_node.name,
                                previous_core.as_str()
                            ));
                            return Err(error.context("新配置启动失败，已恢复原核心"));
                        }
                        Err(rollback_error) => {
                            crate::logging::error(&format!(
                                "恢复原核心失败：{rollback_error:#}"
                            ));
                            return Err(error.context(format!(
                                "新配置启动失败，恢复原核心也失败：{rollback_error:#}"
                            )));
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn start_prepared(&mut self, prepared: PreparedCore) -> Result<()> {
        let port = prepared.port;
        if prepared.tun_enabled {
            if let Some(parent) = prepared.config_final.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&prepared.config_final, &prepared.config_text)?;
            system_proxy::suspend(port)?;
            tun::start(port)?;
            self.child = None;
            self.running = true;
            self.active_core = Some(CoreKind::Mihomo);
            return Ok(());
        }
        let mut command = prepared.command.context("核心启动命令缺失")?;
        let (stdout, stderr) = crate::logging::child_output(prepared.core.as_str());
        let mut child = command
            .stdout(stdout)
            .stderr(stderr)
            .creation_flags(0x08000000)
            .spawn()
            .context("启动代理核心失败")?;
        if let Err(error) = wait_for_listener(&mut child, port) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&prepared.config_next);
            return Err(error);
        }
        if let Err(error) = verify_core_connectivity(port) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&prepared.config_next);
            return Err(error);
        }
        if prepared.config_next != prepared.config_final {
            let _ = fs::remove_file(&prepared.config_final);
            if let Err(error) = fs::rename(&prepared.config_next, &prepared.config_final) {
                crate::logging::error(&format!("保存核心配置失败：{error:#}"));
            }
        }
        self.child = Some(child);
        self.running = true;
        self.active_core = Some(prepared.core);
        Ok(())
    }

    fn stop_core_process(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let port = self.active_port.unwrap_or(self.persisted.proxy_port);
        tun::stop(port);
        let result = cleanup_cores(false).map(|_| ());
        self.running = false;
        self.active_core = None;
        result
    }

    pub fn stop(&mut self) -> Result<()> {
        self.connection_state = Some("stopping".into());
        let result = self.stop_core_process();
        self.active_node = None;
        self.active_port = None;
        self.active_tun = false;
        self.connection_state = Some("disconnected".into());
        self.connection_since = None;
        self.connection_reason = None;
        self.consecutive_failures = 0;
        self.recovery_attempts = 0;
        if let Ok(mut sample) = self.resource_sample.lock() {
            *sample = None;
        }
        result
    }
}

fn proxy_probe_http(port: u16, url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or(rest);
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = format!(
        "GET {url} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: EX1-Verify\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buffer = [0u8; 256];
    let Ok(read) = stream.read(&mut buffer) else {
        return false;
    };
    let response = String::from_utf8_lossy(&buffer[..read]);
    let Some(status_line) = response.lines().next() else {
        return false;
    };
    status_line.contains(" 204 ") || status_line.contains(" 200 ")
}

fn physical_network_available() -> bool {
    for address in ["1.1.1.1:443", "223.5.5.5:53"] {
        if let Ok(socket) = address.parse::<SocketAddr>()
            && TcpStream::connect_timeout(&socket, Duration::from_secs(2)).is_ok()
        {
            return true;
        }
    }
    false
}

fn verify_core_connectivity(port: u16) -> Result<()> {
    for url in [
        "http://cp.cloudflare.com/generate_204",
        "http://www.gstatic.com/generate_204",
    ] {
        if proxy_probe_http(port, url) {
            return Ok(());
        }
    }
    if !physical_network_available() {
        crate::logging::info("物理网络不可用，跳过启动后的连通性验证（核心仍在监听）");
        return Ok(());
    }
    Err(anyhow!("代理核心已监听端口 {port}，但授权测试端点无法通过代理连通"))
}

struct PreparedCore {
    core: CoreKind,
    port: u16,
    tun_enabled: bool,
    config_next: PathBuf,
    config_final: PathBuf,
    config_text: String,
    command: Option<Command>,
}

impl PreparedCore {
    fn prepare(node: &Node, core: CoreKind, port: u16, tun_enabled: bool) -> Result<Self> {
        let directory = config_file().parent().context("配置目录不存在")?.to_path_buf();
        fs::create_dir_all(&directory)?;
        if tun_enabled {
            ensure_geo_assets()?;
            let config_text = serde_yaml_ng::to_string(&tun_config(node, port))?;
            let final_path = directory.join("mihomo-tun.yaml");
            return Ok(Self {
                core: CoreKind::Mihomo,
                port,
                tun_enabled,
                config_next: directory.join("mihomo-tun.next.yaml"),
                config_final: final_path,
                config_text,
                command: None,
            });
        }
        match core {
            CoreKind::Mihomo => {
                ensure_geo_assets()?;
                let binary = mihomo_path();
                if !binary.is_file() {
                    return Err(anyhow!("找不到 Mihomo 核心：{}", binary.to_string_lossy()));
                }
                let config_text = serde_yaml_ng::to_string(&mihomo_config(node, port))?;
                let next = directory.join("mihomo.next.yaml");
                let final_path = directory.join("mihomo.yaml");
                fs::write(&next, &config_text)?;
                let mut command = Command::new(binary);
                command.arg("-d").arg(&directory).arg("-f").arg(&next);
                Ok(Self {
                    core,
                    port,
                    tun_enabled,
                    config_next: next,
                    config_final: final_path,
                    config_text,
                    command: Some(command),
                })
            }
            CoreKind::Xray => {
                let binary = binary_path();
                if !binary.is_file() {
                    return Err(anyhow!("找不到 Xray 核心：{}", binary.to_string_lossy()));
                }
                let config_text = serde_json::to_string_pretty(&xray_config(node, port))?;
                let next = directory.join("xray.next.json");
                let final_path = directory.join("xray.json");
                fs::write(&next, &config_text)?;
                let mut command = Command::new(binary);
                command
                    .env("XRAY_LOCATION_ASSET", xray_asset_dir())
                    .arg("run")
                    .arg("-c")
                    .arg(&next);
                Ok(Self {
                    core,
                    port,
                    tun_enabled,
                    config_next: next,
                    config_final: final_path,
                    config_text,
                    command: Some(command),
                })
            }
        }
    }
}

fn port_open(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(200),
    )
    .is_ok()
}

fn wait_for_listener(child: &mut Child, port: u16) -> Result<()> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().context("读取代理核心状态失败")? {
            return Err(anyhow!("代理核心启动后退出，状态码：{status}"));
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(anyhow!("代理核心未在 8 秒内监听 127.0.0.1:{port}"))
}

impl Drop for RuntimeState {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn config_file() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("EX1")
        .join("config.json")
}

fn bundled_xray_path() -> PathBuf {
    #[cfg(debug_assertions)]
    {
        let development = PathBuf::from("src-tauri/sidecar/xray.exe");
        if development.exists() {
            return development;
        }
    }
    APP.get()
        .expect("app handle is not initialized")
        .path()
        .resolve("sidecar/xray.exe", BaseDirectory::Resource)
        .expect("failed to locate bundled Xray")
}

fn bundled_mihomo_path() -> PathBuf {
    #[cfg(debug_assertions)]
    {
        let development = PathBuf::from("src-tauri/sidecar/mihomo.exe");
        if development.exists() {
            return development;
        }
    }
    APP.get()
        .expect("app handle is not initialized")
        .path()
        .resolve("sidecar/mihomo.exe", BaseDirectory::Resource)
        .expect("failed to locate bundled mihomo")
}

fn binary_path() -> PathBuf {
    if let Some(path) = std::env::var_os("EX1_XRAY_PATH")
        .map(PathBuf::from)
        .filter(|path| path.exists())
    {
        return path;
    }
    if let Some(path) = crate::core_update::active_binary("xray") {
        return path;
    }
    bundled_xray_path()
}

fn mihomo_path() -> PathBuf {
    if let Some(path) = std::env::var_os("EX1_MIHOMO_PATH")
        .map(PathBuf::from)
        .filter(|path| path.exists())
    {
        return path;
    }
    if let Some(path) = crate::core_update::active_binary("mihomo") {
        return path;
    }
    bundled_mihomo_path()
}

pub(crate) fn sync_bundled_mihomo_update() -> Result<()> {
    let Some(active) = crate::core_update::active_binary("mihomo") else {
        return Ok(());
    };
    if !crate::core_update::active_is_healthy("mihomo") {
        crate::logging::info("当前 Mihomo 版本尚未通过连通验证，暂不覆盖安装目录 mihomo.exe");
        return Ok(());
    }
    let target = bundled_mihomo_path();
    let active_size = fs::metadata(&active)?.len();
    if fs::metadata(&target).is_ok_and(|metadata| metadata.len() == active_size) {
        return Ok(());
    }
    let bundled_backup = target.with_extension("exe.bundled");
    if target.exists() && !bundled_backup.exists() {
        let _ = fs::copy(&target, &bundled_backup);
    }
    let temporary = target.with_extension("exe.partial");
    fs::copy(&active, &temporary)?;
    let backup = target.with_extension("exe.old");
    if target.exists() {
        let _ = fs::remove_file(&backup);
        if let Err(error) = fs::rename(&target, &backup) {
            let _ = fs::remove_file(&temporary);
            return Err(error).context("替换安装目录 mihomo.exe 失败");
        }
    }
    if let Err(error) = fs::rename(&temporary, &target) {
        if backup.exists() {
            let _ = fs::rename(&backup, &target);
        }
        return Err(error).context("安装新版 mihomo.exe 失败");
    }
    let _ = fs::remove_file(&backup);
    crate::logging::info(&format!(
        "已同步安装目录 mihomo.exe：{}",
        target.to_string_lossy()
    ));
    Ok(())
}

fn xray_asset_dir() -> PathBuf {
    bundled_xray_path()
        .parent()
        .expect("Xray 资源目录不存在")
        .to_path_buf()
}

fn ensure_geo_assets() -> Result<()> {
    let source_dir = xray_asset_dir();
    let target_dir = config_file()
        .parent()
        .context("配置目录不存在")?
        .to_path_buf();
    fs::create_dir_all(&target_dir)?;
    for name in ["geoip.dat", "geosite.dat"] {
        let source = source_dir.join(name);
        if !source.exists() {
            return Err(anyhow!("缺少分流数据 {name}，请重新安装 EX1"));
        }
        let target = target_dir.join(name);
        let needs_copy = fs::metadata(&target)
            .map(|metadata| {
                metadata.len() != fs::metadata(&source).map(|item| item.len()).unwrap_or(0)
            })
            .unwrap_or(true);
        if needs_copy {
            fs::copy(&source, &target).with_context(|| format!("复制分流数据 {name} 失败"))?;
        }
    }
    Ok(())
}

fn xray_config(node: &Node, port: u16) -> serde_json::Value {
    let settings = if node.protocol == "vmess" {
        json!({ "address": node.server, "port": node.port, "id": node.uuid, "security": "auto", "alterId": 0 })
    } else {
        json!({ "address": node.server, "port": node.port, "email": "user@ex1.local", "id": node.uuid, "encryption": "none" })
    };
    json!({
        "log": { "loglevel": "warning" },
        "inbounds": [{
            "tag": "socks",
            "port": port,
            "listen": "127.0.0.1",
            "protocol": "socks",
            "sniffing": { "enabled": true, "destOverride": ["http", "tls"], "routeOnly": false },
            "settings": { "auth": "noauth", "udp": true, "allowTransparent": false }
        }],
        "outbounds": [
            {
                "tag": "proxy",
                "protocol": node.protocol,
                "settings": settings,
                "streamSettings": {
                    "method": "websocket",
                    "security": if node.tls { "tls" } else { "none" },
                    "tlsSettings": { "serverName": node.host, "fingerprint": node.fingerprint },
                    "wsSettings": { "path": node.path, "host": node.host }
                },
                "mux": { "enabled": false, "concurrency": -1 }
            },
            { "tag": "direct", "protocol": "freedom" },
            { "tag": "block", "protocol": "blackhole" }
        ],
        "routing": {
            "domainStrategy": "IPIfNonMatch",
            "rules": [
                { "type": "field", "domain": ["geosite:private"], "outboundTag": "direct" },
                { "type": "field", "domain": ["geosite:cn"], "outboundTag": "direct" },
                { "type": "field", "ip": ["geoip:private"], "outboundTag": "direct" },
                { "type": "field", "ip": ["geoip:cn"], "outboundTag": "direct" }
            ]
        }
    })
}

fn mihomo_proxy(node: &Node, name: &str) -> serde_json::Value {
    let sni = if node.host.is_empty() {
        &node.server
    } else {
        &node.host
    };
    match node.protocol.as_str() {
        "vless" | "vmess" => {
            let mut proxy = json!({
                "name": name,
                "type": node.protocol,
                "server": node.server,
                "port": node.port,
                "uuid": node.uuid,
                "tls": node.tls,
                "skip-cert-verify": node.insecure,
                "servername": sni,
                "client-fingerprint": node.fingerprint,
                "network": "ws",
                "ws-opts": { "path": node.path, "headers": { "Host": sni } }
            });
            if node.protocol == "vmess" {
                proxy["alterId"] = json!(0);
                proxy["cipher"] = json!("auto");
            }
            proxy
        }
        "anytls" => {
            let mut proxy = json!({
                "name": name,
                "type": "anytls",
                "server": node.server,
                "port": node.port,
                "password": node.uuid,
                "sni": sni,
                "skip-cert-verify": node.insecure,
                "client-fingerprint": node.fingerprint,
                "udp": true
            });
            if !node.alpn.is_empty() {
                proxy["alpn"] = json!(node.alpn);
            }
            proxy
        }
        _ => json!({
            "name": name,
            "type": "hysteria2",
            "server": node.server,
            "port": node.port,
            "password": node.uuid,
            "sni": sni,
            "skip-cert-verify": node.insecure
        }),
    }
}

fn mihomo_config(node: &Node, port: u16) -> serde_json::Value {
    json!({
        "mixed-port": port,
        "allow-lan": false,
        "mode": "rule",
        "log-level": "warning",
        "ipv6": true,
        "geodata-mode": true,
        "geodata-loader": "memconservative",
        "geo-auto-update": false,
        "unified-delay": true,
        "tcp-concurrent": true,
        "proxies": [mihomo_proxy(node, "EX1")],
        "proxy-groups": [{ "name": "GLOBAL", "type": "select", "proxies": ["EX1"] }],
        "rules": [
            "GEOSITE,private,DIRECT",
            "GEOSITE,cn,DIRECT",
            "GEOIP,CN,DIRECT",
            "MATCH,EX1"
        ]
    })
}

fn tun_config(node: &Node, port: u16) -> serde_json::Value {
    let mut config = mihomo_config(node, port);
    config["tun"] = json!({
        "enable": true,
        "stack": "gvisor",
        "auto-route": true,
        "auto-detect-interface": true,
        "dns-hijack": ["any:53"]
    });
    config["dns"] = json!({
        "enable": true,
        "listen": "127.0.0.1:1054",
        "default-nameserver": ["223.5.5.5", "119.29.29.29"],
        "nameserver": ["https://dns.alidns.com/dns-query", "https://doh.pub/dns-query"]
    });
    config
}

pub struct Probe {
    child: Child,
    config_path: PathBuf,
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.config_path);
    }
}

pub fn start_probe_group(nodes: &[Node]) -> Result<Probe> {
    let names = nodes
        .iter()
        .enumerate()
        .map(|(index, _)| format!("EX1-PROBE-{index}"))
        .collect::<Vec<_>>();
    let proxies = nodes
        .iter()
        .zip(&names)
        .map(|(node, name)| mihomo_proxy(node, name))
        .collect::<Vec<_>>();
    let config = json!({
        "mixed-port": 10820,
        "external-controller": "127.0.0.1:10821",
        "allow-lan": false,
        "mode": "global",
        "log-level": "warning",
        "ipv6": true,
        "proxies": proxies,
        "proxy-groups": [{ "name": "GLOBAL", "type": "select", "proxies": names }],
        "rules": ["MATCH,EX1-PROBE-0"]
    });
    let probe_directory = config_file()
        .parent()
        .context("配置目录不存在")?
        .join("probe");
    fs::create_dir_all(&probe_directory)?;
    let config_path = probe_directory.join("config.yaml");
    fs::write(&config_path, serde_yaml_ng::to_string(&config)?)?;
    let (stdout, stderr) = crate::logging::child_output("probe");
    let mut child = Command::new(mihomo_path())
        .arg("-d")
        .arg(&probe_directory)
        .arg("-f")
        .arg(&config_path)
        .stdout(stdout)
        .stderr(stderr)
        .creation_flags(0x08000000)
        .spawn()
        .context("启动测速核心失败")?;
    if let Err(error) = wait_for_listener(&mut child, 10821) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&config_path);
        return Err(error.context("测速核心未能就绪"));
    }
    Ok(Probe { child, config_path })
}

#[cfg(test)]
mod tests {
    use super::{
        config_file, mihomo_config, normalize_windows_path, should_cleanup_process,
        wait_for_listener, xray_config,
    };
    use crate::models::Node;
    use std::{
        fs,
        path::Path,
        process::{Child, Command},
    };

    fn test_node() -> Node {
        Node {
            name: "test".into(),
            server: "example.com".into(),
            port: 443,
            protocol: "vless".into(),
            uuid: "00000000-0000-0000-0000-000000000000".into(),
            host: "example.com".into(),
            path: "/ws".into(),
            fingerprint: "chrome".into(),
            tls: true,
            insecure: false,
            alpn: vec![],
            delay: None,
        }
    }

    #[test]
    fn core_paths_ignore_case_and_extended_prefix() {
        let prefixed = Path::new(r"\\?\D:\Software\EX1\Package\sidecar\mihomo.exe");
        let plain = Path::new(r"d:\software\ex1\package\sidecar\mihomo.exe");
        assert_eq!(
            normalize_windows_path(prefixed),
            normalize_windows_path(plain)
        );
    }

    #[test]
    fn proxy_probe_requires_2xx_from_local_proxy() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for response in [
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
            ] {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0u8; 512];
                    let _ = std::io::Read::read(&mut stream, &mut buffer);
                    let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                }
            }
        });
        assert!(super::proxy_probe_http(port, "http://cp.cloudflare.com/generate_204"));
        assert!(!super::proxy_probe_http(port, "http://www.gstatic.com/generate_204"));
        server.join().unwrap();
    }

    #[test]
    fn port_open_detects_occupied_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(super::port_open(port));
        drop(listener);
    }

    #[test]
    fn regular_cleanup_preserves_current_probe_children() {
        assert!(should_cleanup_process(100, 200, true));
        assert!(should_cleanup_process(100, 200, false));
        assert!(!should_cleanup_process(200, 200, false));
    }

    #[test]
    fn xray_routes_private_and_china_direct() {
        let config = xray_config(&test_node(), 10808);
        let rules = config["routing"]["rules"].as_array().unwrap();
        let domains: Vec<_> = rules
            .iter()
            .flat_map(|rule| rule["domain"].as_array().into_iter().flatten())
            .filter_map(|value| value.as_str())
            .collect();
        let ips: Vec<_> = rules
            .iter()
            .flat_map(|rule| rule["ip"].as_array().into_iter().flatten())
            .filter_map(|value| value.as_str())
            .collect();

        assert!(domains.contains(&"geosite:cn"));
        assert!(ips.contains(&"geoip:cn"));
        assert!(rules.iter().all(|rule| rule["outboundTag"] == "direct"));
        assert_eq!(config["routing"]["domainStrategy"], "IPIfNonMatch");
    }

    #[test]
    fn xray_config_omits_removed_allow_insecure_for_skip_cert_verify_nodes() {
        let mut node = test_node();
        node.insecure = true;
        let config = xray_config(&node, 10808);
        let tls = &config["outbounds"][0]["streamSettings"]["tlsSettings"];
        assert!(!tls.as_object().unwrap().contains_key("allowInsecure"));
        assert_eq!(tls["serverName"], "example.com");
        assert_eq!(tls["fingerprint"], "chrome");
    }

    #[test]
    fn mihomo_uses_rule_mode_with_china_bypass() {
        let config = mihomo_config(&test_node(), 10808);
        assert_eq!(config["mode"], "rule");
        assert_eq!(config["geodata-mode"], true);
        let rules = config["rules"].as_array().unwrap();
        assert!(rules.iter().any(|rule| rule == "GEOSITE,cn,DIRECT"));
        assert!(rules.iter().any(|rule| rule == "GEOIP,CN,DIRECT"));
        assert_eq!(rules.last().unwrap(), "MATCH,EX1");
    }

    #[test]
    #[ignore = "需要本机真实订阅和 sidecar 核心，手动运行"]
    fn real_cores_serve_real_nodes() {
        use crate::models::PersistedState;
        use std::os::windows::process::CommandExt;

        let text = fs::read_to_string(config_file()).expect("读取本机 EX1 配置失败");
        let state: PersistedState = serde_json::from_str(&text).expect("解析本机 EX1 配置失败");
        let nodes = state
            .subscriptions
            .iter()
            .flat_map(|subscription| subscription.nodes.clone())
            .filter(|node| !crate::models::is_subscription_info_node_name(&node.name))
            .collect::<Vec<_>>();
        let xray_node = nodes
            .iter()
            .find(|node| crate::models::node_supports_xray(&node.protocol))
            .cloned()
            .expect("没有 Xray 可用节点");
        let mihomo_node = nodes
            .iter()
            .find(|node| !crate::models::node_supports_xray(&node.protocol))
            .cloned()
            .expect("没有 Mihomo 专属节点");

        let sidecar = ["sidecar", "src-tauri/sidecar"]
            .iter()
            .map(Path::new)
            .find(|path| path.join("xray.exe").exists())
            .expect("找不到 sidecar 目录");
        let xray_binary = sidecar.join("xray.exe");
        let mihomo_binary = sidecar.join("mihomo.exe");

        let directory =
            std::env::temp_dir().join(format!("ex1-core-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        for name in ["geoip.dat", "geosite.dat"] {
            fs::copy(sidecar.join(name), directory.join(name)).unwrap();
        }

        let check = |label: &str, port: u16| {
            let output = Command::new("curl.exe")
                .args([
                    "-s",
                    "--max-time",
                    "25",
                    "--socks5-hostname",
                    &format!("127.0.0.1:{port}"),
                    "-o",
                    "NUL",
                    "-w",
                    "%{http_code}",
                    "https://www.gstatic.com/generate_204",
                ])
                .creation_flags(0x08000000)
                .output()
                .expect("运行 curl 失败");
            let code = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            println!("{label} -> HTTP {code}");
            assert_eq!(code, "204", "{label} 未返回 204");
        };

        let spawn = |binary: &Path, config: &Path, port: u16| -> Child {
            let (stdout, stderr) = crate::logging::child_output("verify");
            let mut command = Command::new(binary);
            if binary == xray_binary {
                command
                    .env("XRAY_LOCATION_ASSET", sidecar)
                    .arg("run")
                    .arg("-c")
                    .arg(config);
            } else {
                command.arg("-d").arg(&directory).arg("-f").arg(config);
            }
            let mut child = command
                .stdout(stdout)
                .stderr(stderr)
                .creation_flags(0x08000000)
                .spawn()
                .expect("启动核心失败");
            wait_for_listener(&mut child, port).expect("核心未监听");
            child
        };

        let xray_config_path = directory.join("xray.json");
        fs::write(
            &xray_config_path,
            serde_json::to_string_pretty(&xray_config(&xray_node, 10818)).unwrap(),
        )
        .unwrap();
        let mut xray = spawn(&xray_binary, &xray_config_path, 10818);
        println!("Xray 节点：{}（{}）", xray_node.name, xray_node.protocol);
        check("Xray + VLESS/VMess", 10818);
        let _ = xray.kill();
        let _ = xray.wait();

        let mihomo_config_path = directory.join("mihomo.yaml");
        fs::write(
            &mihomo_config_path,
            serde_yaml_ng::to_string(&mihomo_config(&mihomo_node, 10819)).unwrap(),
        )
        .unwrap();
        let mut mihomo = spawn(&mihomo_binary, &mihomo_config_path, 10819);
        println!(
            "Mihomo 节点：{}（{}）",
            mihomo_node.name, mihomo_node.protocol
        );
        check("Mihomo + Hysteria2/AnyTLS", 10819);
        let _ = mihomo.kill();
        let _ = mihomo.wait();

        let mihomo_vless_path = directory.join("mihomo-vless.yaml");
        fs::write(
            &mihomo_vless_path,
            serde_yaml_ng::to_string(&mihomo_config(&xray_node, 10819)).unwrap(),
        )
        .unwrap();
        let mut mihomo_vless = spawn(&mihomo_binary, &mihomo_vless_path, 10819);
        check("Mihomo 固定 + VLESS/VMess", 10819);
        let _ = mihomo_vless.kill();
        let _ = mihomo_vless.wait();

        let _ = fs::remove_dir_all(&directory);
    }
}
