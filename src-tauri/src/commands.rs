use crate::{
    models::{CorePreference, Node, PublicState},
    quality::{self, SelectionStrategy, SwitchDecision, SwitchPolicy},
    subscription::{fetch_many, fetch_nodes},
    system_proxy,
    xray::RuntimeState,
};
use anyhow::{Result, anyhow};
use std::{
    collections::VecDeque,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, task::JoinSet};

pub type Shared = Arc<Mutex<RuntimeState>>;

const PROBE_CONCURRENCY: usize = 32;
const BACKGROUND_FULL_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
const CONNECTIVITY_INTERVAL: Duration = Duration::from_secs(20);
const FULL_DELAY_INTERVAL: Duration = Duration::from_secs(120);
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(300);
const RECOVERY_GRACE: Duration = Duration::from_secs(60);
const FAILURE_LIMIT: u32 = 2;
static REFRESH_LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
static SUBSCRIPTION_UPDATE_LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();

async fn finish_with(
    shared: &Shared,
    result: Result<()>,
    update_banner: bool,
) -> Result<PublicState, String> {
    finish_with_refreshing(shared, result, update_banner, false).await
}

async fn finish_with_refreshing(
    shared: &Shared,
    result: Result<()>,
    update_banner: bool,
    clear_refreshing: bool,
) -> Result<PublicState, String> {
    if let Err(error) = &result {
        crate::logging::error(&format!("操作失败：{error:#}"));
    }
    let mut state = shared.lock().await;
    if update_banner {
        state.last_error = result
            .as_ref()
            .err()
            .map(|error| crate::logging::redact_urls(&format!("{error:#}")));
    }
    if clear_refreshing {
        state.refreshing = false;
        state.refresh_progress = None;
        state
            .refresh_cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    if let Err(error) = state.save() {
        crate::logging::error(&format!("保存配置失败：{error:#}"));
        state.last_error = Some(format!("{error:#}"));
    }
    let public = state.public();
    crate::xray::emit_state(&public);
    Ok(public)
}

async fn finish(shared: &Shared, result: Result<()>) -> Result<PublicState, String> {
    finish_with(shared, result, true).await
}

async fn finish_refresh(shared: &Shared, result: Result<()>) -> Result<PublicState, String> {
    finish_with_refreshing(shared, result, true, true).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshAfterUpdate {
    Always,
    RecoveryOnly,
}

fn should_refresh_after_update(
    failed: bool,
    quiet: bool,
    auto_select: bool,
    policy: RefreshAfterUpdate,
    recovery_required: bool,
) -> bool {
    auto_select
        && match policy {
            RefreshAfterUpdate::Always => !failed || quiet,
            RefreshAfterUpdate::RecoveryOnly => recovery_required,
        }
}

fn should_apply_best_node(
    manual_refresh: bool,
    auto_select_now: bool,
    same_subscription: bool,
    generation_matches: bool,
) -> bool {
    same_subscription && generation_matches && (manual_refresh || auto_select_now)
}

fn node_changed_after_refresh(previous: &Option<Node>, current: Option<Node>) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => !previous.has_same_connection(&current),
        (None, None) => false,
        _ => true,
    }
}

fn has_valid_current_node(state: &RuntimeState) -> bool {
    let Some(subscription) = state
        .persisted
        .subscriptions
        .iter()
        .find(|item| Some(&item.id) == state.persisted.current_subscription.as_ref())
    else {
        return false;
    };
    let Some(name) = state.persisted.current_node.as_ref() else {
        return false;
    };
    subscription.nodes.iter().any(|node| {
        &node.name == name
            && !crate::models::is_subscription_info_node_name(&node.name)
            && (!state.persisted.auto_select
                || !crate::models::is_auto_select_excluded_node_name(&node.name))
    })
}

fn repair_current_node(state: &mut RuntimeState) {
    if has_valid_current_node(state) {
        return;
    }
    let default = state
        .persisted
        .subscriptions
        .iter()
        .find(|item| Some(&item.id) == state.persisted.current_subscription.as_ref())
        .and_then(crate::models::default_node_name);
    state.persisted.current_node = default;
}

fn find_migrated_node_name(
    subscription_id: &str,
    nodes: &[Node],
    previous: &Node,
) -> Option<String> {
    let previous_id = quality::stable_node_id(subscription_id, previous);
    let matches: Vec<String> = nodes
        .iter()
        .filter(|node| crate::models::is_auto_selectable_node(node))
        .filter(|node| quality::stable_node_id(subscription_id, node) == previous_id)
        .map(|node| node.name.clone())
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

fn migrate_selected_node(
    state: &mut RuntimeState,
    subscription_id: &str,
    previous_node: Option<&Node>,
) -> bool {
    if has_valid_current_node(state) {
        return false;
    }
    let Some(previous) = previous_node else {
        return false;
    };
    let migrated = state
        .persisted
        .subscriptions
        .iter()
        .find(|item| item.id == subscription_id)
        .and_then(|subscription| {
            find_migrated_node_name(subscription_id, &subscription.nodes, previous)
        });
    if let Some(name) = migrated {
        crate::logging::info("当前节点显示名变化，已按稳定节点 ID 迁移选择");
        state.persisted.current_node = Some(name);
        return true;
    }
    false
}

#[tauri::command]
pub async fn get_state(shared: tauri::State<'_, Shared>) -> Result<PublicState, String> {
    Ok(shared.lock().await.public())
}

#[tauri::command]
pub async fn add_subscription(
    name: String,
    url: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(anyhow!("请输入有效的订阅地址"));
        }
        let nodes = fetch_nodes(&url).await?;
        let mut state = shared.lock().await;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let display_name = if name.trim().is_empty() {
            "未命名订阅".into()
        } else {
            name.trim().into()
        };
        state
            .persisted
            .subscriptions
            .push(crate::models::Subscription {
                id: id.clone(),
                name: display_name,
                url,
                nodes,
            });
        if state.persisted.current_subscription.is_none() {
            state.persisted.current_subscription = Some(id);
            state.persisted.current_node = state
                .persisted
                .subscriptions
                .first()
                .and_then(crate::models::default_node_name);
        }
        state.bump_generation();
        state.bump_subscription_revision();
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn delete_subscription(
    id: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        state.persisted.subscriptions.retain(|item| item.id != id);
        state.bump_generation();
        state.bump_subscription_revision();
        if state.persisted.current_subscription.as_deref() == Some(id.as_str()) {
            state.persisted.current_subscription = state
                .persisted
                .subscriptions
                .first()
                .map(|item| item.id.clone());
            state.persisted.current_node = state
                .persisted
                .subscriptions
                .first()
                .and_then(crate::models::default_node_name);
            if state.persisted.proxy_enabled {
                state.restart()?;
            }
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

fn normalize_subscription_edit(name: &str, url: &str) -> Result<(String, String)> {
    let url = url.trim();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(anyhow!("请输入有效的订阅地址"));
    }
    let name = name.trim();
    let name = if name.is_empty() { "未命名订阅" } else { name };
    Ok((name.to_owned(), url.to_owned()))
}

#[tauri::command]
pub async fn edit_subscription(
    id: String,
    name: String,
    url: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let update_lock = SUBSCRIPTION_UPDATE_LOCK
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone();
    let _update_guard = update_lock.lock().await;
    let mut url_changed = false;
    let result = async {
        let (display_name, url) = normalize_subscription_edit(&name, &url)?;
        let (current_name, current_url) = {
            let state = shared.lock().await;
            let subscription = state
                .persisted
                .subscriptions
                .iter()
                .find(|item| item.id == id)
                .ok_or_else(|| anyhow!("订阅不存在"))?;
            (subscription.name.clone(), subscription.url.clone())
        };
        if current_name == display_name && current_url == url {
            return Ok(());
        }
        url_changed = current_url != url;
        let new_nodes = if url_changed {
            Some(
                fetch_nodes(&url)
                    .await
                    .map_err(|error| anyhow!("新订阅地址获取失败，已保留原订阅：{error:#}"))?,
            )
        } else {
            None
        };
        let mut state = shared.lock().await;
        let previous_node = state.current_node().ok();
        let is_current = state.persisted.current_subscription.as_deref() == Some(id.as_str());
        {
            let subscription = state
                .persisted
                .subscriptions
                .iter_mut()
                .find(|item| item.id == id)
                .ok_or_else(|| anyhow!("订阅不存在"))?;
            subscription.name = display_name.clone();
            subscription.url = url;
            if let Some(nodes) = new_nodes {
                subscription.nodes = nodes;
            }
        }
        state.bump_generation();
        state.bump_subscription_revision();
        if is_current && url_changed {
            if !migrate_selected_node(&mut state, &id, previous_node.as_ref()) {
                repair_current_node(&mut state);
            }
            let node_changed =
                node_changed_after_refresh(&previous_node, state.current_node().ok());
            if node_changed && (state.running || state.persisted.proxy_enabled) {
                state.restart()?;
            }
        }
        crate::logging::info(&format!("订阅已编辑：{display_name}"));
        Ok(())
    }
    .await;
    let output = finish(&shared, result).await;
    let should_refresh = output
        .as_ref()
        .is_ok_and(|state| state.last_error.is_none())
        && url_changed
        && {
            let state = shared.lock().await;
            state.persisted.auto_select
                && state.persisted.current_subscription.as_deref() == Some(id.as_str())
        };
    if should_refresh {
        return refresh_best_node_impl(&shared).await;
    }
    output
}

#[tauri::command]
pub async fn select_subscription(
    id: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        let first_node = state
            .persisted
            .subscriptions
            .iter()
            .find(|item| item.id == id)
            .and_then(crate::models::default_node_name);
        state.persisted.current_subscription = Some(id);
        state.persisted.current_node = first_node;
        state.bump_generation();
        state.bump_subscription_revision();
        if state.persisted.proxy_enabled {
            state.restart()?;
        }
        Ok(())
    }
    .await;
    let output = finish(&shared, result).await;
    let succeeded = output
        .as_ref()
        .is_ok_and(|state| state.last_error.is_none());
    if succeeded && shared.lock().await.persisted.auto_select {
        return refresh_best_node_impl(&shared).await;
    }
    output
}

async fn update_subscription_impl(id: &str, shared: &Shared) -> Result<PublicState, String> {
    let update_lock = SUBSCRIPTION_UPDATE_LOCK
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone();
    let _update_guard = update_lock.lock().await;
    let result = async {
        let (url, revision) = {
            let state = shared.lock().await;
            (
                state
                    .persisted
                    .subscriptions
                    .iter()
                    .find(|item| item.id == id)
                    .map(|item| item.url.clone())
                    .ok_or_else(|| anyhow!("订阅不存在"))?,
                state.subscription_revision,
            )
        };
        let nodes = fetch_nodes(&url).await?;
        let mut state = shared.lock().await;
        if state.subscription_revision != revision {
            crate::logging::info("忽略已过期的订阅更新结果：订阅列表或活动订阅已变化");
            return Ok(());
        }
        let previous_node = state.current_node().ok();
        let is_current = state.persisted.current_subscription.as_deref() == Some(id);
        {
            let subscription = state
                .persisted
                .subscriptions
                .iter_mut()
                .find(|item| item.id == id)
                .ok_or_else(|| anyhow!("订阅不存在"))?;
            subscription.nodes = nodes;
        }
        state.bump_generation();
        state.bump_subscription_revision();
        if is_current {
            if !migrate_selected_node(&mut state, id, previous_node.as_ref()) {
                repair_current_node(&mut state);
            }
            let node_changed =
                node_changed_after_refresh(&previous_node, state.current_node().ok());
            if node_changed && (state.running || state.persisted.proxy_enabled) {
                state.restart()?;
            }
        }
        Ok(())
    }
    .await;
    let output = finish(&shared, result).await;
    let should_refresh = output
        .as_ref()
        .is_ok_and(|state| state.last_error.is_none())
        && {
            let state = shared.lock().await;
            state.persisted.auto_select
                && state.persisted.current_subscription.as_deref() == Some(id)
        };
    if should_refresh {
        return refresh_best_node_impl(&shared).await;
    }
    output
}

#[tauri::command]
pub async fn update_subscription(
    id: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    update_subscription_impl(&id, &shared).await
}

async fn update_all_subscriptions_impl(
    shared: &Shared,
    quiet: bool,
) -> Result<PublicState, String> {
    update_all_subscriptions_impl_with_policy(shared, quiet, RefreshAfterUpdate::Always).await
}

async fn update_all_subscriptions_impl_with_policy(
    shared: &Shared,
    quiet: bool,
    refresh_policy: RefreshAfterUpdate,
) -> Result<PublicState, String> {
    let update_lock = SUBSCRIPTION_UPDATE_LOCK
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone();
    let _update_guard = update_lock.lock().await;
    let mut restart_after_refresh = false;
    let mut recovery_required = false;
    let result = async {
        let (items, revision) = {
            let state = shared.lock().await;
            (
                state
                    .persisted
                    .subscriptions
                    .iter()
                    .map(|item| (item.id.clone(), item.url.clone()))
                    .collect::<Vec<_>>(),
                state.subscription_revision,
            )
        };
        let results = fetch_many(items).await;
        let mut errors = Vec::new();
        {
            let mut state = shared.lock().await;
            if state.subscription_revision != revision {
                crate::logging::info("忽略已过期的批量订阅更新结果：订阅列表或活动订阅已变化");
                return Ok(());
            }
            let current_was_valid = has_valid_current_node(&state);
            let previous_node = state.current_node().ok();
            let current_subscription = state.persisted.current_subscription.clone();
            let mut any_updated = false;
            for (id, result) in results {
                match result {
                    Ok(nodes) => {
                        if let Some(subscription) = state
                            .persisted
                            .subscriptions
                            .iter_mut()
                            .find(|item| item.id == id)
                        {
                            subscription.nodes = nodes;
                            any_updated = true;
                        }
                    }
                    Err(error) => {
                        let name = state
                            .persisted
                            .subscriptions
                            .iter()
                            .find(|item| item.id == id)
                            .map(|item| item.name.clone())
                            .unwrap_or(id);
                        errors.push(format!("{name}：{error:#}（已保留原节点）"));
                    }
                }
            }
            if any_updated {
                state.bump_generation();
                state.bump_subscription_revision();
            }
            let migrated = current_subscription
                .as_deref()
                .is_some_and(|id| migrate_selected_node(&mut state, id, previous_node.as_ref()));
            if !migrated {
                repair_current_node(&mut state);
            }
            let node_changed =
                node_changed_after_refresh(&previous_node, state.current_node().ok());
            recovery_required = !current_was_valid || node_changed;
            if node_changed && (state.running || state.persisted.proxy_enabled) {
                if quiet && state.persisted.auto_select {
                    restart_after_refresh = true;
                } else {
                    state.restart()?;
                }
            }
        }
        if !errors.is_empty() {
            return Err(anyhow!(errors.join("；")));
        }
        crate::logging::info("全部订阅更新完成，当前节点未变化时不重启核心");
        Ok(())
    }
    .await;
    let failed = result.is_err();
    let output = finish_with(&shared, result, !quiet).await;
    let auto_select = shared.lock().await.persisted.auto_select;
    if should_refresh_after_update(
        failed,
        quiet,
        auto_select,
        refresh_policy,
        recovery_required,
    ) {
        return refresh_best_node_impl_with_restart(&shared, restart_after_refresh, false).await;
    }
    if quiet && auto_select && !recovery_required {
        crate::logging::info("后台订阅刷新未触发全量选优：当前节点仍有效且连接配置未变化");
    }
    output
}

#[tauri::command]
pub async fn update_all_subscriptions(
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    update_all_subscriptions_impl(&shared, false).await
}

#[tauri::command]
pub async fn select_node(
    name: String,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        if state.persisted.auto_select {
            return Err(anyhow!("自动选择开启时不能手动选择节点"));
        }
        if crate::models::is_subscription_info_node_name(&name) {
            return Err(anyhow!("该条目是订阅信息，不是可连接节点"));
        }
        let exists = state.persisted.subscriptions.iter().any(|item| {
            Some(&item.id) == state.persisted.current_subscription.as_ref()
                && item.nodes.iter().any(|node| node.name == name)
        });
        if !exists {
            return Err(anyhow!("节点不存在"));
        }
        state.persisted.current_node = Some(name);
        state.bump_generation();
        if state.running || state.persisted.proxy_enabled {
            state.restart()?;
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_auto_select(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    if !enabled {
        let result = async {
            let mut state = shared.lock().await;
            state.persisted.auto_select = false;
            state.bump_generation();
            Ok(())
        }
        .await;
        return finish(&shared, result).await;
    }
    let has_subscription = {
        let mut state = shared.lock().await;
        state.persisted.auto_select = true;
        state.bump_generation();
        let has_subscription = state.persisted.current_subscription.is_some();
        if has_subscription {
            state.refreshing = true;
        }
        has_subscription
    };
    let public = finish(&shared, Ok(())).await?;
    if has_subscription {
        let shared = shared.inner().clone();
        tokio::spawn(async move {
            let _ = refresh_best_node_impl(&shared).await;
        });
    }
    Ok(public)
}

#[tauri::command]
pub async fn set_core_preference(
    preference: CorePreference,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        let previous = state.persisted.core_preference;
        if previous == preference {
            return Ok(());
        }
        let switching_active_core = state.current_node().ok().is_some_and(|node| {
            crate::models::resolve_core(previous, &node.protocol, state.persisted.tun_enabled)
                != crate::models::resolve_core(
                    preference,
                    &node.protocol,
                    state.persisted.tun_enabled,
                )
        });
        state.persisted.core_preference = preference;
        state.bump_generation();
        if switching_active_core && (state.running || state.persisted.proxy_enabled) {
            if let Err(error) = state.restart() {
                state.persisted.core_preference = previous;
                let _ = state.restart();
                return Err(error.context("切换代理核心失败，已恢复原核心"));
            }
        }
        crate::logging::info(&format!(
            "代理核心偏好已切换：{previous:?} -> {preference:?}{}",
            if switching_active_core {
                "，已按新核心重启"
            } else {
                "，当前实际核心不变，无需重启"
            }
        ));
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_selection_strategy(
    strategy: SelectionStrategy,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        if state.persisted.selection_strategy != strategy {
            state.persisted.selection_strategy = strategy;
            state.switch_decider.reset_pending();
            crate::logging::info(&format!("自动选择策略已切换为 {}", strategy_label(strategy)));
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

fn strategy_label(strategy: SelectionStrategy) -> &'static str {
    match strategy {
        SelectionStrategy::Latency => "最低延迟",
        SelectionStrategy::Stable => "稳定优先",
        SelectionStrategy::Quality => "综合质量",
        SelectionStrategy::Adaptive => "自适应",
    }
}

#[tauri::command]
pub async fn set_core_activation_policy(
    policy: crate::models::CoreActivationPolicy,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        state.persisted.core_activation_policy = policy;
        crate::logging::info(&format!("核心更新激活策略已设为 {policy:?}"));
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

pub(crate) fn restart_with_pending_recovery(
    state: &mut RuntimeState,
) -> Result<Option<String>> {
    let pending = crate::core_update::pending_cores();
    match state.restart() {
        Ok(()) => {
            if !pending.is_empty() {
                crate::core_update::mark_healthy(&pending);
            }
            Ok(None)
        }
        Err(error) if !pending.is_empty() => {
            crate::logging::error(&format!("新核心启动失败，尝试回滚待激活核心：{error:#}"));
            let rolled = crate::core_update::rollback_updated(&pending);
            if rolled.is_empty() {
                return Err(error);
            }
            state
                .restart()
                .map_err(|rollback| anyhow!("新核心启动失败且回滚后仍无法启动：{rollback:#}"))?;
            Ok(Some(format!(
                "新核心启动失败，已回滚到 {}：{error:#}",
                rolled.join("、")
            )))
        }
        Err(error) => Err(error),
    }
}

#[tauri::command]
pub async fn cancel_refresh(shared: tauri::State<'_, Shared>) -> Result<PublicState, String> {
    let mut state = shared.lock().await;
    if state.refreshing {
        state
            .refresh_cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state.last_switch_reason = Some("用户取消了本轮选优".into());
        crate::logging::info("用户取消本轮节点选优");
    }
    Ok(state.public())
}

#[tauri::command]
pub async fn cancel_core_update() -> Result<serde_json::Value, String> {
    crate::core_update::request_cancel();
    crate::logging::info("用户请求取消核心更新");
    Ok(serde_json::json!({ "cancelled": true }))
}

#[tauri::command]
pub async fn export_diagnostics(
    shared: tauri::State<'_, Shared>,
) -> Result<serde_json::Value, String> {
    let state = shared.lock().await;
    let public = state.public();
    let payload = serde_json::json!({
        "app": "EX1",
        "version": env!("CARGO_PKG_VERSION"),
        "exported_at": chrono::Local::now().to_rfc3339(),
        "selection_strategy": public.selection_strategy,
        "diagnostics": public.diagnostics,
        "subscription_count": public.subscriptions.len(),
        "node_count": public.subscriptions.iter().map(|item| item.nodes.len()).sum::<usize>(),
        "proxy_port": public.proxy_port,
        "tun_enabled": public.tun_enabled,
        "active_core": public.active_core,
        "xray_core_version": public.xray_core_version,
        "mihomo_core_version": public.mihomo_core_version,
    });
    let directory = crate::paths::config_dir();
    std::fs::create_dir_all(&directory).map_err(|error| format!("创建诊断目录失败：{error}"))?;
    let path = directory.join(format!(
        "diagnostics-{}.json",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    let text = serde_json::to_string_pretty(&payload).map_err(|error| error.to_string())?;
    std::fs::write(&path, crate::logging::redact_urls(&text))
        .map_err(|error| format!("写入诊断文件失败：{error}"))?;
    crate::paths::restrict_permissions(&path);
    Ok(serde_json::json!({ "path": path.to_string_lossy() }))
}

#[tauri::command]
pub async fn set_proxy_enabled(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        let port = state.persisted.proxy_port;
        state.bump_generation();
        if enabled {
            if let Some(message) = restart_with_pending_recovery(&mut state)? {
                state.last_error = Some(message);
            }
            if !state.persisted.tun_enabled
                && let Err(error) = system_proxy::enable(port)
            {
                let _ = state.stop();
                return Err(error);
            }
        } else {
            let stop_result = state.stop();
            let proxy_result = system_proxy::disable(port);
            stop_result?;
            proxy_result?;
        }
        state.persisted.proxy_enabled = enabled;
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_auto_start(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        let previous = (state.persisted.auto_start, state.persisted.silent_start);
        state.persisted.auto_start = enabled;
        if !enabled {
            state.persisted.silent_start = false;
        }
        if let Err(error) = crate::startup::configure(enabled, state.persisted.silent_start) {
            state.persisted.auto_start = previous.0;
            state.persisted.silent_start = previous.1;
            return Err(error);
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_silent_start(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        let previous = (state.persisted.auto_start, state.persisted.silent_start);
        if enabled {
            state.persisted.auto_start = true;
        }
        state.persisted.silent_start = enabled;
        if let Err(error) = crate::startup::configure(state.persisted.auto_start, enabled) {
            state.persisted.auto_start = previous.0;
            state.persisted.silent_start = previous.1;
            return Err(error);
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_tun_enabled(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        state.persisted.tun_enabled = enabled;
        state.bump_generation();
        let port = state.persisted.proxy_port;
        if enabled {
            state.persisted.proxy_enabled = true;
            state.restart()?;
        } else {
            state.restart()?;
            if state.persisted.proxy_enabled {
                system_proxy::enable(port)?;
            }
        }
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_proxy_port(
    port: u16,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let requested = validate_proxy_port(port)?;
        let mut state = shared.lock().await;
        let previous = state.persisted.proxy_port;
        if requested == previous {
            return Ok(());
        }
        let system_proxy_on = state.persisted.proxy_enabled && !state.persisted.tun_enabled;
        if system_proxy_on {
            system_proxy::disable(previous)?;
        }
        state.persisted.proxy_port = requested;
        state.bump_generation();
        if state.persisted.proxy_enabled || state.persisted.tun_enabled {
            if let Err(error) = state.restart() {
                state.persisted.proxy_port = previous;
                let _ = state.restart();
                if system_proxy_on {
                    let _ = system_proxy::enable(previous);
                }
                return Err(error);
            }
            if system_proxy_on {
                system_proxy::enable(requested)?;
            }
        }
        crate::logging::info(&format!("代理端口已切换：{previous} -> {requested}"));
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_update_interval(
    minutes: u64,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        state.persisted.update_interval_min = clamp_update_interval(minutes);
        crate::logging::info(&format!(
            "订阅自动更新间隔已设为 {} 分钟",
            state.persisted.update_interval_min
        ));
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn set_auto_update(
    enabled: bool,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let result = async {
        let mut state = shared.lock().await;
        state.persisted.auto_update = enabled;
        crate::logging::info(&format!(
            "自动更新已{}",
            if enabled { "开启" } else { "关闭" }
        ));
        Ok(())
    }
    .await;
    finish(&shared, result).await
}

#[tauri::command]
pub async fn check_update(shared: tauri::State<'_, Shared>) -> Result<PublicState, String> {
    let outcome = crate::update::check().await;
    let mut state = shared.lock().await;
    match outcome {
        Ok(info) => {
            state.update = Some(info);
            state.last_error = None;
        }
        Err(error) => {
            let message = crate::logging::redact_urls(&format!("{error:#}"));
            crate::logging::error(&format!("检查更新失败：{message}"));
            state.last_error = Some(format!("检查更新失败：{message}"));
        }
    }
    let public = state.public();
    crate::xray::emit_state(&public);
    Ok(public)
}

async fn restart_after_core_update(shared: &Shared, updated: &[String]) -> Result<(), String> {
    let mut state = shared.lock().await;
    let mut verified_restart = false;
    if state.running || state.persisted.proxy_enabled {
        if let Err(error) = state.restart() {
            let rolled_back = crate::core_update::rollback_updated(updated);
            if !rolled_back.is_empty() {
                crate::logging::error(&format!(
                    "新核心启动失败，回滚到已安装旧版本：{}（原因：{error:#}）",
                    rolled_back.join("、")
                ));
                if let Err(rollback_error) = state.restart() {
                    let message = format!(
                        "核心更新后启动失败，回滚重启也失败：{rollback_error:#}"
                    );
                    crate::logging::error(&message);
                    state.last_error = Some(message.clone());
                    let public = state.public();
                    crate::xray::emit_state(&public);
                    return Err(message);
                }
                let message = format!(
                    "新核心启动失败，已回滚到 {} 并恢复代理：{error:#}",
                    rolled_back.join("、")
                );
                crate::logging::info(&message);
                state.last_error = Some(message.clone());
                let public = state.public();
                crate::xray::emit_state(&public);
                return Err(message);
            }
            let message = format!("核心已更新，但重启代理失败：{error:#}");
            crate::logging::error(&message);
            state.last_error = Some(message.clone());
            let public = state.public();
            crate::xray::emit_state(&public);
            return Err(message);
        }
        verified_restart = true;
    }
    if verified_restart {
        crate::core_update::mark_healthy(updated);
    } else {
        crate::logging::info("核心已更新但当前未运行，等待下次启动通过连通验证后再标记健康");
    }
    crate::logging::info(&format!("核心已更新并重载：{}", updated.join("、")));
    let public = state.public();
    crate::xray::emit_state(&public);
    Ok(())
}

#[tauri::command]
pub async fn check_core_update(
    shared: tauri::State<'_, Shared>,
) -> Result<serde_json::Value, String> {
    let outcome = crate::core_update::check_and_update()
        .await
        .map_err(|error| {
            let message = format!("{error:#}");
            crate::logging::error(&format!("手动核心更新失败：{message}"));
            message
        })?;
    let mut to_activate = outcome.updated.clone();
    {
        let mut state = shared.lock().await;
        for item in state.pending_core_activation.drain(..) {
            if !to_activate.contains(&item) {
                to_activate.push(item);
            }
        }
    }
    if !to_activate.is_empty() {
        restart_after_core_update(&shared, &to_activate).await?;
    } else {
        let public = shared.lock().await.public();
        crate::xray::emit_state(&public);
    }
    let status = if !outcome.errors.is_empty() {
        if outcome.updated.is_empty() { "error" } else { "partial" }
    } else if outcome.updated.is_empty() {
        "latest"
    } else {
        "updated"
    };
    Ok(serde_json::json!({
        "status": status,
        "xray": outcome.xray,
        "mihomo": outcome.mihomo,
        "updated": outcome.updated,
        "errors": outcome.errors,
    }))
}

pub fn spawn_core_update_checker(shared: Shared) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let mut failures = 0u32;
        loop {
            match crate::core_update::check_and_update().await {
                Ok(outcome) => {
                    failures = 0;
                    if !outcome.updated.is_empty() {
                        let (policy, transfer_active) = {
                            let state = shared.lock().await;
                            (state.persisted.core_activation_policy, state.is_transfer_active())
                        };
                        let activate_now = match policy {
                            crate::models::CoreActivationPolicy::Immediate => true,
                            crate::models::CoreActivationPolicy::Idle => !transfer_active,
                            crate::models::CoreActivationPolicy::Manual => false,
                        };
                        if activate_now {
                            if let Err(error) =
                                restart_after_core_update(&shared, &outcome.updated).await
                            {
                                crate::logging::error(&format!("自动核心更新重载失败：{error}"));
                            }
                        } else {
                            let mut state = shared.lock().await;
                            state.pending_core_activation = outcome.updated.clone();
                            crate::logging::info("核心更新已下载安装，按激活策略延后激活");
                        }
                    }
                    let (policy, pending, transfer_active) = {
                        let state = shared.lock().await;
                        (
                            state.persisted.core_activation_policy,
                            state.pending_core_activation.clone(),
                            state.is_transfer_active(),
                        )
                    };
                    if !pending.is_empty()
                        && policy == crate::models::CoreActivationPolicy::Idle
                        && !transfer_active
                    {
                        match restart_after_core_update(&shared, &pending).await {
                            Ok(()) => {
                                shared.lock().await.pending_core_activation.clear();
                            }
                            Err(error) => {
                                crate::logging::error(&format!("空闲激活核心失败：{error}"));
                            }
                        }
                    } else if !pending.is_empty()
                        && policy == crate::models::CoreActivationPolicy::Immediate
                    {
                        match restart_after_core_update(&shared, &pending).await {
                            Ok(()) => {
                                shared.lock().await.pending_core_activation.clear();
                            }
                            Err(error) => {
                                crate::logging::error(&format!("重试激活核心失败：{error}"));
                            }
                        }
                    }
                    let sleep_secs = if !pending.is_empty()
                        && policy != crate::models::CoreActivationPolicy::Manual
                    {
                        5 * 60
                    } else {
                        6 * 60 * 60
                    };
                    tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    crate::logging::error(&format!("自动核心更新失败：{error:#}"));
                    let wait = if failures < 3 {
                        Duration::from_secs(u64::from(failures) * 5 * 60)
                    } else {
                        failures = 0;
                        Duration::from_secs(6 * 60 * 60)
                    };
                    tokio::time::sleep(wait).await;
                }
            }
        }
    });
}

#[tauri::command]
pub async fn install_update(
    app: tauri::AppHandle,
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    let (url, latest, sha256) = {
        let state = shared.lock().await;
        match state.update.as_ref() {
            Some(info) if info.available => {
                (info.url.clone(), info.latest.clone(), info.sha256.clone())
            }
            Some(_) => return Err("当前已经是最新版本".into()),
            None => return Err("请先检查更新".into()),
        }
    };
    let setup = crate::update::download(&url, &sha256, 0)
        .await
        .map_err(|error| format!("下载更新包失败：{error:#}"))?;
    crate::update::launch_installer(&setup, &latest)
        .map_err(|error| format!("启动更新程序失败：{error:#}"))?;
    let public = shared.lock().await.public();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        handle.exit(0);
    });
    Ok(public)
}

pub fn spawn_update_checker(shared: Shared) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(8)).await;
        loop {
            let (auto_update, last_attempt) = {
                let state = shared.lock().await;
                (
                    state.persisted.auto_update,
                    state.persisted.last_auto_update.clone(),
                )
            };
            if auto_update && let Ok(info) = crate::update::check().await {
                let should_install = info.available
                    && crate::update::auto_install_allowed(&info.latest, last_attempt.as_deref());
                {
                    let mut state = shared.lock().await;
                    state.update = Some(info.clone());
                    if should_install {
                        state.persisted.last_auto_update = Some(info.latest.clone());
                        let _ = state.save();
                    }
                    let public = state.public();
                    crate::xray::emit_state(&public);
                }
                if should_install && crate::update::mark_pending(&info.latest).is_ok() {
                    if let Ok(setup) =
                        crate::update::download(&info.url, &info.sha256, 0).await
                        && crate::update::launch_installer(&setup, &info.latest).is_ok()
                    {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        crate::xray::quit_app();
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
        }
    });
}

fn validate_proxy_port(port: u16) -> Result<u16> {
    if !(1024..=65535).contains(&port) {
        return Err(anyhow!("端口需要在 1024-65535 之间"));
    }
    if matches!(port, 10820 | 10821) {
        return Err(anyhow!("10820/10821 保留给测速核心，请换一个端口"));
    }
    Ok(port)
}

fn clamp_update_interval(minutes: u64) -> u64 {
    minutes.clamp(1, 24 * 60)
}

#[tauri::command]
async fn refresh_best_node_impl(shared: &Shared) -> Result<PublicState, String> {
    refresh_best_node_impl_with_restart(shared, false, false).await
}

async fn refresh_best_node_impl_with_restart(
    shared: &Shared,
    restart_after_refresh: bool,
    manual_refresh: bool,
) -> Result<PublicState, String> {
    let refresh_lock = REFRESH_LOCK
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone();
    let _refresh_guard = refresh_lock.lock().await;
    {
        let mut state = shared.lock().await;
        if !state.refreshing {
            state
                .refresh_cancel
                .store(false, std::sync::atomic::Ordering::SeqCst);
            state.refresh_progress = None;
            state.refreshing = true;
            let public = state.public();
            crate::xray::emit_state(&public);
        }
    }
    let (subscription_id, subscription_name, candidates, auto_select_at_start, generation) = {
        let state = shared.lock().await;
        let Some(subscription) = state
            .persisted
            .subscriptions
            .iter()
            .find(|item| Some(&item.id) == state.persisted.current_subscription.as_ref())
        else {
            return finish_refresh(&shared, Err(anyhow!("请先添加并选择订阅"))).await;
        };
        (
            subscription.id.clone(),
            subscription.name.clone(),
            subscription
                .nodes
                .iter()
                .filter(|node| crate::models::is_auto_selectable_node(node))
                .cloned()
                .collect::<Vec<_>>(),
            state.persisted.auto_select,
            state.generation,
        )
    };
    if candidates.is_empty() {
        let message = if manual_refresh && !auto_select_at_start {
            "当前订阅没有可测速的境外节点，请手动选择节点"
        } else {
            "当前订阅没有可自动选择的境外节点，可关闭自动选择手动连接"
        };
        return finish_refresh(&shared, Err(anyhow!(message))).await;
    }

    let candidate_count = candidates.len();
    {
        let mut state = shared.lock().await;
        state.refresh_progress = Some(crate::models::RefreshProgress {
            completed: 0,
            total: candidate_count,
        });
        let public = state.public();
        crate::xray::emit_state(&public);
    }
    crate::logging::info(&format!(
        "开始自动选优：订阅={subscription_name}，候选节点={candidate_count}"
    ));
    let probe = match crate::xray::start_probe_group(&candidates) {
        Ok(probe) => probe,
        Err(error) => return finish_refresh(&shared, Err(error)).await,
    };
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(4500))
        .build()
    {
        Ok(client) => client,
        Err(error) => return finish_refresh(&shared, Err(error.into())).await,
    };
    let all_candidates = candidates.clone();
    let mut pending = VecDeque::from(candidates.into_iter().enumerate().collect::<Vec<_>>());
    let mut tasks = JoinSet::new();
    let mut measured_results: Vec<(Node, Option<u32>)> = Vec::new();
    let mut measured_count = 0;
    let mut completed_count = 0usize;
    let mut logged_failures = 0;
    let mut cancelled = false;
    while !pending.is_empty() || !tasks.is_empty() {
        if shared
            .lock()
            .await
            .refresh_cancel
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            cancelled = true;
            tasks.abort_all();
            pending.clear();
            break;
        }
        while tasks.len() < PROBE_CONCURRENCY && !pending.is_empty() {
            let (index, node) = pending.pop_front().expect("candidate exists");
            tasks.spawn(measure_node(
                shared.clone(),
                subscription_id.clone(),
                index,
                node,
                client.clone(),
            ));
        }
        if let Some(result) = tasks.join_next().await {
            completed_count += 1;
            match result {
                Ok((name, Some(delay), _)) => {
                    measured_count += 1;
                    if let Some(node) = all_candidates.iter().find(|node| node.name == name) {
                        measured_results.push((node.clone(), Some(delay)));
                    }
                }
                Ok((name, None, reason)) => {
                    if let Some(node) = all_candidates.iter().find(|node| node.name == name) {
                        measured_results.push((node.clone(), None));
                    }
                    if logged_failures < 3 {
                        crate::logging::error(&format!(
                            "节点测速失败：{name}，{}",
                            reason.unwrap_or_else(|| "两次探测均未返回延迟".into())
                        ));
                        logged_failures += 1;
                    }
                }
                Err(error) => crate::logging::error(&format!("测速任务异常：{error}")),
            }
            if completed_count == candidate_count || completed_count % 4 == 0 {
                let mut state = shared.lock().await;
                if state.refresh_progress.is_some() {
                    state.refresh_progress = Some(crate::models::RefreshProgress {
                        completed: completed_count,
                        total: candidate_count,
                    });
                    let public = state.public();
                    crate::xray::emit_state(&public);
                }
            }
        }
    }
    drop(probe);
    if cancelled {
        return finish_refresh(&shared, Err(anyhow!("已取消本轮节点选优"))).await;
    }

    let result = async {
        let mut state = shared.lock().await;
        if state
            .refresh_cancel
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(anyhow!("已取消本轮节点选优"));
        }
        let now = quality::now_ms();
        let strategy = state.persisted.selection_strategy;
        let successful: Vec<(Node, Option<u32>)> = measured_results
            .iter()
            .filter(|(_, delay)| delay.is_some())
            .cloned()
            .collect();
        let choice = quality::choose_best(
            strategy,
            &successful,
            &subscription_id,
            &state.persisted.quality,
            now,
        )
        .or_else(|| {
            quality::choose_best(
                SelectionStrategy::Latency,
                &successful,
                &subscription_id,
                &state.persisted.quality,
                now,
            )
        });
        let Some((best_name, best_delay_opt, _)) = choice else {
            return Err(anyhow!(
                "{candidate_count} 个境外节点测速均失败，保留当前节点"
            ));
        };
        let best_delay = best_delay_opt.unwrap_or(0);
        let same_subscription =
            state.persisted.current_subscription.as_ref() == Some(&subscription_id);
        if !should_apply_best_node(
            manual_refresh,
            state.persisted.auto_select,
            same_subscription,
            state.generation == generation,
        ) {
            crate::logging::info("忽略已过期订阅或用户操作后的选优结果");
            return Ok(());
        }
        let best_still_exists = state
            .persisted
            .subscriptions
            .iter()
            .find(|item| item.id == subscription_id)
            .is_some_and(|subscription| {
                subscription
                    .nodes
                    .iter()
                    .any(|node| node.name == best_name && crate::models::is_auto_selectable_node(node))
            });
        if !best_still_exists {
            crate::logging::info("最佳节点已在订阅刷新后移除，忽略过期结果");
            return Ok(());
        }
        let current_name = state.persisted.current_node.clone().unwrap_or_default();
        let current_node = state
            .persisted
            .subscriptions
            .iter()
            .find(|item| item.id == subscription_id)
            .and_then(|subscription| {
                subscription
                    .nodes
                    .iter()
                    .find(|node| node.name == current_name)
                    .cloned()
            });
        let current_delay = measured_results
            .iter()
            .find(|(node, _)| node.name == current_name)
            .and_then(|(_, delay)| *delay);
        let current_value = current_node.as_ref().and_then(|node| {
            quality::candidate_value(
                strategy,
                node,
                current_delay,
                &subscription_id,
                &state.persisted.quality,
                now,
            )
        });
        let best_node = successful
            .iter()
            .find(|(node, _)| node.name == best_name)
            .map(|(node, _)| node.clone());
        let best_value = best_node.as_ref().and_then(|node| {
            quality::candidate_value(
                strategy,
                node,
                Some(best_delay),
                &subscription_id,
                &state.persisted.quality,
                now,
            )
        });
        let current_healthy = current_delay.is_some();
        let decision = state.switch_decider.evaluate(
            SwitchPolicy::default(),
            now,
            &current_name,
            current_value,
            current_healthy,
            &best_name,
            best_value,
            manual_refresh,
        );
        state.last_check_at = Some(now);
        if decision == SwitchDecision::Switch
            && quality::should_defer_switch(
                manual_refresh,
                current_healthy,
                state.is_transfer_active(),
            )
        {
            state.switch_decider.reset_pending();
            let reason = format!("检测到活跃传输，延后非紧急切换到 {best_name}");
            crate::logging::info(&reason);
            state.last_switch_reason = Some(reason);
            return Ok(());
        }
        match decision {
            SwitchDecision::Switch => {}
            SwitchDecision::Confirm => {
                let reason = format!(
                    "候选节点 {best_name} 收益达到阈值，等待二次确认（策略：{}）",
                    strategy_label(strategy)
                );
                crate::logging::info(&reason);
                state.last_switch_reason = Some(reason);
                return Ok(());
            }
            SwitchDecision::Cooldown => {
                let reason = format!("刚切换过节点，处于驻留/冷却期，暂不切换到 {best_name}");
                crate::logging::info(&reason);
                state.last_switch_reason = Some(reason);
                return Ok(());
            }
            SwitchDecision::Keep => {
                crate::logging::info(&format!(
                    "选优完成：保持当前节点 {current_name}（策略：{}）",
                    strategy_label(strategy)
                ));
                state.last_switch_reason = Some(format!("保持当前节点 {current_name}"));
                return Ok(());
            }
        }
        let changed = state.persisted.current_node.as_deref() != Some(best_name.as_str());
        state.persisted.current_node = Some(best_name.clone());
        state.switch_decider.note_switch(now);
        let switch_reason = if manual_refresh {
            format!(
                "立即选优切换到 {best_name}（{best_delay}ms，策略：{}）",
                strategy_label(strategy)
            )
        } else if !current_healthy {
            format!(
                "当前节点不可用，自动切换到 {best_name}（{best_delay}ms，策略：{}）",
                strategy_label(strategy)
            )
        } else {
            format!(
                "自动切换到更优节点 {best_name}（{best_delay}ms，策略：{}）",
                strategy_label(strategy)
            )
        };
        state.last_switch_reason = Some(switch_reason);
        if (changed || restart_after_refresh) && (state.running || state.persisted.proxy_enabled) {
            state.restart()?;
        }
        let mode = if manual_refresh && !auto_select_at_start {
            "立即选优完成（自动选择保持关闭）"
        } else if manual_refresh {
            "立即选优完成"
        } else {
            "自动选优完成"
        };
        crate::logging::info(&format!(
            "{mode}：订阅={subscription_name}，最佳节点={best_name}，延迟={best_delay}ms，策略={}，测速成功={measured_count}/{candidate_count}",
            strategy_label(strategy)
        ));
        Ok(())
    }
    .await;
    finish_refresh(&shared, result).await
}

#[tauri::command]
pub async fn refresh_best_node(shared: tauri::State<'_, Shared>) -> Result<PublicState, String> {
    refresh_best_node_impl_with_restart(&shared, false, true).await
}

#[tauri::command]
pub async fn start_refresh_best_node(
    shared: tauri::State<'_, Shared>,
) -> Result<PublicState, String> {
    {
        let mut state = shared.lock().await;
        if state.refreshing {
            return Ok(state.public());
        }
        state.refreshing = true;
        state
            .refresh_cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state.refresh_progress = None;
        let public = state.public();
        crate::xray::emit_state(&public);
    }
    let shared = shared.inner().clone();
    let worker = shared.clone();
    tokio::spawn(async move {
        let _ = refresh_best_node_impl_with_restart(&worker, false, true).await;
    });
    Ok(shared.lock().await.public())
}

async fn measure_node(
    shared: Shared,
    subscription_id: String,
    index: usize,
    node: Node,
    client: reqwest::Client,
) -> (String, Option<u32>, Option<String>) {
    let name = node.name.clone();
    let (delay, failure) = async {
        let mut attempts = JoinSet::new();
        for _ in 0..2 {
            let client = client.clone();
            attempts.spawn(async move {
                let response = client
                    .get(format!(
                        "http://127.0.0.1:10821/proxies/EX1-PROBE-{index}/delay"
                    ))
                    .query(&[
                        ("url", "http://cp.cloudflare.com/generate_204"),
                        ("timeout", "4000"),
                    ])
                    .send()
                    .await
                    .map_err(|error| error.to_string())?;
                let value = response
                    .json::<serde_json::Value>()
                    .await
                    .map_err(|error| error.to_string())?;
                value
                    .get("delay")
                    .and_then(serde_json::Value::as_u64)
                    .map(|delay| delay as u32)
                    .ok_or_else(|| {
                        value
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("测速核心未返回延迟")
                            .to_owned()
                    })
            });
        }
        let mut measured = None;
        let mut failure = None;
        while let Some(result) = attempts.join_next().await {
            match result {
                Ok(Ok(delay)) => {
                    measured = Some(delay);
                    break;
                }
                Ok(Err(error)) => failure = Some(error),
                Err(error) => failure = Some(error.to_string()),
            }
        }
        (measured, failure)
    }
    .await;
    let mut state = shared.lock().await;
    if state.persisted.current_subscription.as_ref() == Some(&subscription_id)
        && let Some(subscription) = state
            .persisted
            .subscriptions
            .iter_mut()
            .find(|item| item.id == subscription_id)
        && let Some(current) = subscription.nodes.iter_mut().find(|item| item.name == name)
    {
        current.delay = delay;
    }
    let node_id = quality::stable_node_id(&subscription_id, &node);
    let now = quality::now_ms();
    let entry = state.persisted.quality.entry(node_id).or_default();
    entry.record(quality::QualitySample {
        at_ms: now,
        success: delay.is_some(),
        latency_ms: delay,
        throughput_mbps: None,
    });
    entry.prune(now, 7 * 24);
    if state.persisted.quality.len() > quality::MAX_TRACKED_NODES {
        let oldest = state
            .persisted
            .quality
            .iter()
            .min_by_key(|(_, samples)| samples.samples.last().map(|sample| sample.at_ms).unwrap_or(0))
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            state.persisted.quality.remove(&key);
        }
    }
    (name, delay, failure)
}

fn full_refresh_due(last_refresh: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_refresh) >= BACKGROUND_FULL_REFRESH_INTERVAL
}

pub fn spawn_background(shared: Shared) {
    tokio::spawn(async move {
        if shared.lock().await.persisted.auto_select {
            let _ = refresh_best_node_impl(&shared).await;
        }
        let mut last_full_refresh = Instant::now();
        loop {
            let minutes = shared
                .lock()
                .await
                .persisted
                .update_interval_min
                .clamp(1, 24 * 60);
            let until_full_refresh =
                BACKGROUND_FULL_REFRESH_INTERVAL.saturating_sub(last_full_refresh.elapsed());
            tokio::time::sleep(Duration::from_secs(minutes * 60).min(until_full_refresh)).await;
            let now = Instant::now();
            let full_refresh = full_refresh_due(last_full_refresh, now);
            let _ = update_all_subscriptions_impl_with_policy(
                &shared,
                true,
                RefreshAfterUpdate::RecoveryOnly,
            )
            .await;
            if full_refresh {
                if shared.lock().await.persisted.auto_select {
                    crate::logging::info("开始每 15 分钟一次的后台全量选优");
                    let _ = refresh_best_node_impl(&shared).await;
                }
                last_full_refresh = now;
            }
        }
    });
}

const MAX_CORE_RECOVERY_ATTEMPTS: u32 = 5;

pub fn spawn_core_watchdog(shared: Shared) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let recovered = {
                let mut state = shared.lock().await;
                if !state.core_exited() {
                    None
                } else {
                    state.running = false;
                    state.recovery_attempts = state.recovery_attempts.saturating_add(1);
                    let reason = format!(
                        "代理核心已退出，正在自动恢复（第 {}/{} 次）",
                        state.recovery_attempts, MAX_CORE_RECOVERY_ATTEMPTS
                    );
                    crate::logging::error(&reason);
                    state.connection_reason = Some(reason.clone());
                    if state.recovery_attempts <= MAX_CORE_RECOVERY_ATTEMPTS {
                        if let Err(error) = state.restart() {
                            crate::logging::error(&format!("代理核心自动恢复失败：{error:#}"));
                            state.last_error = Some(format!("代理核心自动恢复失败：{error:#}"));
                        }
                    } else {
                        let message = "代理核心连续退出，已达到自动恢复上限，等待网络恢复后再试";
                        crate::logging::error(message);
                        state.last_error = Some(message.into());
                        state.connection_reason = Some(message.into());
                    }
                    Some(state.public())
                }
            };
            if let Some(public) = recovered {
                crate::xray::emit_state(&public);
            }
        }
    });
}

struct ConnectivityState {
    failures: u32,
    last_recovery: Option<std::time::Instant>,
    last_full_check: Option<std::time::Instant>,
    recovery_streak: u32,
}

impl ConnectivityState {
    fn new() -> Self {
        Self {
            failures: 0,
            last_recovery: None,
            last_full_check: Some(std::time::Instant::now()),
            recovery_streak: 0,
        }
    }

    fn note_failure(&mut self, now: std::time::Instant) -> bool {
        self.failures = self.failures.saturating_add(1);
        if self.failures < FAILURE_LIMIT {
            return false;
        }
        if self
            .last_recovery
            .is_some_and(|last| now.duration_since(last) < RECOVERY_COOLDOWN)
        {
            return false;
        }
        if self.recovery_streak >= MAX_CORE_RECOVERY_ATTEMPTS {
            return false;
        }
        self.last_recovery = Some(now);
        self.failures = 0;
        self.recovery_streak = self.recovery_streak.saturating_add(1);
        true
    }

    fn note_success(&mut self) {
        self.failures = 0;
        self.recovery_streak = 0;
    }

    fn backoff_duration(&self) -> Duration {
        let exponent = self.recovery_streak.saturating_sub(1).min(4);
        Duration::from_secs((10u64 << exponent).min(300))
    }

    fn take_full_check_due(&mut self, now: std::time::Instant) -> bool {
        if self
            .last_full_check
            .is_some_and(|last| now.duration_since(last) < FULL_DELAY_INTERVAL)
        {
            return false;
        }
        self.last_full_check = Some(now);
        true
    }

    fn mark_full_check(&mut self) {
        self.last_full_check = Some(std::time::Instant::now());
    }
}

async fn proxy_probe_once(port: u16, url: &'static str) -> bool {
    let result = async {
        let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .proxy(proxy)
            .timeout(Duration::from_secs(5))
            .build()?;
        let response = client.get(url).send().await?;
        Ok::<bool, reqwest::Error>(response.status().is_success())
    }
    .await;
    result.unwrap_or(false)
}

async fn proxy_is_healthy(port: u16) -> bool {
    for url in [
        "https://www.gstatic.com/generate_204",
        "http://cp.cloudflare.com/generate_204",
    ] {
        if proxy_probe_once(port, url).await {
            return true;
        }
    }
    false
}

async fn physical_network_reachable() -> bool {
    for address in ["1.1.1.1:443", "223.5.5.5:53"] {
        if tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect(address),
        )
        .await
        .is_ok_and(|result| result.is_ok())
        {
            return true;
        }
    }
    false
}

pub fn spawn_connectivity_watchdog(shared: Shared) {
    tokio::spawn(async move {
        let mut connectivity = ConnectivityState::new();
        loop {
            tokio::time::sleep(CONNECTIVITY_INTERVAL).await;
            let (enabled, running, port, auto_select) = {
                let state = shared.lock().await;
                (
                    state.persisted.proxy_enabled,
                    state.running,
                    state.persisted.proxy_port,
                    state.persisted.auto_select,
                )
            };
            if !enabled || !running {
                connectivity.note_success();
                continue;
            }
            if !proxy_is_healthy(port).await {
                if !physical_network_reachable().await {
                    let mut state = shared.lock().await;
                    state.last_check_at = Some(quality::now_ms());
                    state.connection_reason = Some("物理网络不可用，跳过本轮代理探测".into());
                    let public = state.public();
                    drop(state);
                    crate::xray::emit_state(&public);
                    continue;
                }
                let failure_snapshot = {
                    let mut state = shared.lock().await;
                    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                    state.last_check_at = Some(quality::now_ms());
                    state.connection_reason = Some(format!(
                        "代理探测失败（连续 {} 次）",
                        state.consecutive_failures
                    ));
                    (state.consecutive_failures, state.public())
                };
                crate::xray::emit_state(&failure_snapshot.1);
                let now = std::time::Instant::now();
                if connectivity.note_failure(now) {
                    let attempt = connectivity.recovery_streak;
                    {
                        let mut state = shared.lock().await;
                        state.recovery_attempts = attempt;
                        state.connection_reason = Some(format!(
                            "连续 {} 次探测失败，正在进行第 {attempt} 次分层自愈",
                            failure_snapshot.0
                        ));
                        let public = state.public();
                        drop(state);
                        crate::xray::emit_state(&public);
                    }
                    crate::logging::error(&format!(
                        "真实联网连续失败（{} 次），开始第 {attempt} 次分层自愈：刷新订阅并重新选优",
                        failure_snapshot.0
                    ));
                    let _ = update_all_subscriptions_impl(&shared, true).await;
                    if !shared.lock().await.persisted.proxy_enabled {
                        crate::logging::info("检测到用户已手动断开代理，取消本轮自愈重启");
                        connectivity.mark_full_check();
                        continue;
                    }
                    if !proxy_is_healthy(port).await {
                        let mut state = shared.lock().await;
                        if !state.persisted.proxy_enabled || !state.running {
                            let public = state.public();
                            drop(state);
                            crate::xray::emit_state(&public);
                            connectivity.mark_full_check();
                            continue;
                        }
                        {
                            crate::logging::error("订阅刷新后仍不可用，尝试重启代理核心");
                            state.connection_reason =
                                Some("订阅刷新后仍不可用，正在重启代理核心".into());
                            let _ = state.stop();
                            if let Err(error) = state.restart() {
                                let message = format!("自愈重启核心失败：{error:#}");
                                crate::logging::error(&message);
                                state.last_error = Some(message.clone());
                                state.connection_reason = Some(message);
                            }
                        }
                        let public = state.public();
                        drop(state);
                        crate::xray::emit_state(&public);
                    }
                    connectivity.mark_full_check();
                    let wait = RECOVERY_GRACE.max(connectivity.backoff_duration());
                    crate::logging::info(&format!("分层自愈后进入退避等待 {} 秒", wait.as_secs()));
                    tokio::time::sleep(wait).await;
                }
                continue;
            }
            connectivity.note_success();
            let public = {
                let mut state = shared.lock().await;
                let changed = state.consecutive_failures != 0
                    || state.connection_reason.is_some()
                    || state.recovery_attempts != 0
                    || state.last_check_at.is_none();
                state.consecutive_failures = 0;
                state.recovery_attempts = 0;
                state.connection_reason = None;
                state.last_check_at = Some(quality::now_ms());
                changed.then(|| state.public())
            };
            if let Some(public) = public {
                crate::xray::emit_state(&public);
            }
            if auto_select && connectivity.take_full_check_due(std::time::Instant::now()) {
                crate::logging::info("开始每 2 分钟一次的独立节点选优");
                let _ = refresh_best_node_impl(&shared).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        BACKGROUND_FULL_REFRESH_INTERVAL, ConnectivityState, FAILURE_LIMIT, FULL_DELAY_INTERVAL,
        MAX_CORE_RECOVERY_ATTEMPTS, RECOVERY_COOLDOWN, RefreshAfterUpdate, clamp_update_interval,
        find_migrated_node_name, full_refresh_due, normalize_subscription_edit,
        should_apply_best_node, should_refresh_after_update, validate_proxy_port,
    };

    #[test]
    fn subscription_edit_normalizes_name_and_validates_url() {
        assert_eq!(
            normalize_subscription_edit("  我的订阅  ", " https://example.com/sub ").unwrap(),
            ("我的订阅".to_owned(), "https://example.com/sub".to_owned())
        );
        assert_eq!(
            normalize_subscription_edit("   ", "http://192.0.2.1/sub").unwrap(),
            ("未命名订阅".to_owned(), "http://192.0.2.1/sub".to_owned())
        );
        assert!(normalize_subscription_edit("名字", "ftp://example.com/sub").is_err());
        assert!(normalize_subscription_edit("名字", "").is_err());
    }

    #[test]
    fn manual_and_quiet_recovery_updates_keep_full_refresh_behavior() {
        assert!(should_refresh_after_update(
            true,
            true,
            true,
            RefreshAfterUpdate::Always,
            false
        ));
        assert!(!should_refresh_after_update(
            true,
            false,
            true,
            RefreshAfterUpdate::Always,
            false
        ));
        assert!(should_refresh_after_update(
            false,
            false,
            true,
            RefreshAfterUpdate::Always,
            false
        ));
    }

    #[test]
    fn background_update_with_valid_unchanged_node_skips_full_refresh() {
        assert!(!should_refresh_after_update(
            false,
            true,
            true,
            RefreshAfterUpdate::RecoveryOnly,
            false
        ));
        assert!(!should_refresh_after_update(
            true,
            true,
            true,
            RefreshAfterUpdate::RecoveryOnly,
            false
        ));
    }

    #[test]
    fn background_update_with_invalid_or_changed_node_recovers() {
        assert!(should_refresh_after_update(
            false,
            true,
            true,
            RefreshAfterUpdate::RecoveryOnly,
            true
        ));
        assert!(!should_refresh_after_update(
            false,
            true,
            false,
            RefreshAfterUpdate::RecoveryOnly,
            true
        ));
    }

    #[test]
    fn manual_one_shot_selection_applies_when_auto_select_is_off() {
        assert!(should_apply_best_node(true, false, true, true));
        assert!(should_apply_best_node(true, true, true, true));
        assert!(!should_apply_best_node(true, false, false, true));
    }

    #[test]
    fn stale_auto_selection_is_ignored_after_auto_select_is_turned_off() {
        assert!(!should_apply_best_node(false, false, true, true));
        assert!(should_apply_best_node(false, true, true, true));
        assert!(!should_apply_best_node(false, true, false, true));
    }

    #[test]
    fn stale_selection_is_ignored_after_generation_changes() {
        assert!(!should_apply_best_node(true, false, true, false));
        assert!(!should_apply_best_node(false, true, true, false));
        assert!(should_apply_best_node(true, false, true, true));
    }

    #[test]
    fn background_full_refresh_uses_a_fifteen_minute_schedule() {
        let now = std::time::Instant::now();
        assert_eq!(
            BACKGROUND_FULL_REFRESH_INTERVAL,
            std::time::Duration::from_secs(15 * 60)
        );
        assert!(!full_refresh_due(
            now,
            now + BACKGROUND_FULL_REFRESH_INTERVAL - std::time::Duration::from_secs(1)
        ));
        assert!(full_refresh_due(
            now,
            now + BACKGROUND_FULL_REFRESH_INTERVAL
        ));
    }

    #[test]
    fn proxy_port_rejects_privileged_and_zero_values() {
        assert!(validate_proxy_port(1023).is_err());
        assert!(validate_proxy_port(0).is_err());
        assert!(validate_proxy_port(10820).is_err());
        assert!(validate_proxy_port(10821).is_err());
        assert_eq!(validate_proxy_port(10808).unwrap(), 10808);
        assert_eq!(validate_proxy_port(65535).unwrap(), 65535);
    }

    #[test]
    fn update_interval_is_clamped_to_sane_range() {
        assert_eq!(clamp_update_interval(0), 1);
        assert_eq!(clamp_update_interval(5), 5);
        assert_eq!(clamp_update_interval(60), 60);
        assert_eq!(clamp_update_interval(10_000), 24 * 60);
    }

    #[test]
    fn consecutive_outages_trigger_recovery_with_cooldown() {
        let mut state = ConnectivityState::new();
        let now = std::time::Instant::now();
        assert!(!state.note_failure(now));
        assert!(state.note_failure(now));
        assert!(!state.note_failure(now));
        assert!(state.note_failure(now + RECOVERY_COOLDOWN));
        state.note_success();
        assert!(!state.note_failure(now + RECOVERY_COOLDOWN));
    }

    #[test]
    fn recovery_attempts_are_bounded_and_back_off() {
        let mut state = ConnectivityState::new();
        let mut now = std::time::Instant::now();
        let trigger = |state: &mut ConnectivityState, now: std::time::Instant| {
            for index in 0..FAILURE_LIMIT {
                assert_eq!(state.note_failure(now), index + 1 == FAILURE_LIMIT);
            }
        };
        trigger(&mut state, now);
        assert_eq!(state.recovery_streak, 1);
        assert_eq!(state.backoff_duration().as_secs(), 10);
        for _ in 0..(MAX_CORE_RECOVERY_ATTEMPTS - 1) {
            now += RECOVERY_COOLDOWN;
            trigger(&mut state, now);
        }
        assert_eq!(state.recovery_streak, MAX_CORE_RECOVERY_ATTEMPTS);
        assert_eq!(state.backoff_duration().as_secs(), 160);
        now += RECOVERY_COOLDOWN;
        for _ in 0..FAILURE_LIMIT {
            assert!(!state.note_failure(now));
        }
        state.note_success();
        assert_eq!(state.recovery_streak, 0);
    }

    #[test]
    fn full_node_checks_use_an_independent_interval() {
        let mut state = ConnectivityState::new();
        let now = std::time::Instant::now();
        assert!(!state.take_full_check_due(now));
        assert!(state.take_full_check_due(now + FULL_DELAY_INTERVAL));
        assert!(!state.take_full_check_due(now + FULL_DELAY_INTERVAL));
    }

    #[test]
    fn subscription_delay_changes_do_not_restart_the_current_node() {
        let node = crate::models::Node {
            name: "node".into(),
            server: "example.com".into(),
            port: 443,
            protocol: "vless".into(),
            uuid: "id".into(),
            host: "example.com".into(),
            path: "/".into(),
            fingerprint: "chrome".into(),
            tls: true,
            insecure: false,
            alpn: Vec::new(),
            delay: None,
        };
        let mut refreshed = node.clone();
        refreshed.delay = Some(250);
        assert!(!super::node_changed_after_refresh(
            &Some(node.clone()),
            Some(refreshed.clone())
        ));
        refreshed.server = "changed.example.com".into();
        assert!(super::node_changed_after_refresh(
            &Some(node.clone()),
            Some(refreshed)
        ));
        assert!(super::node_changed_after_refresh(&Some(node.clone()), None));
        assert!(!super::node_changed_after_refresh(&None, None));
    }

    #[test]
    fn renamed_node_selection_is_migrated_by_stable_id() {
        let previous = crate::models::Node {
            name: "旧名称".into(),
            server: "example.com".into(),
            port: 443,
            protocol: "vless".into(),
            uuid: "secret".into(),
            host: "example.com".into(),
            path: "/".into(),
            fingerprint: "chrome".into(),
            tls: true,
            insecure: false,
            alpn: Vec::new(),
            delay: None,
        };
        let mut renamed = previous.clone();
        renamed.name = "新名称".into();
        let unrelated = crate::models::Node {
            name: "其他".into(),
            server: "other.example.com".into(),
            ..previous.clone()
        };
        let nodes = vec![unrelated, renamed.clone()];
        assert_eq!(
            find_migrated_node_name("sub", &nodes, &previous).as_deref(),
            Some("新名称")
        );
        let changed = crate::models::Node {
            server: "changed.example.com".into(),
            ..renamed
        };
        assert_eq!(find_migrated_node_name("sub", &[changed], &previous), None);
    }
}
