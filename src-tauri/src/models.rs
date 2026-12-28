use serde::{Deserialize, Serialize};

fn default_tls() -> bool {
    true
}

pub fn default_proxy_port() -> u16 {
    10808
}

pub fn default_update_interval() -> u64 {
    15
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CorePreference {
    #[default]
    Auto,
    Xray,
    Mihomo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CoreActivationPolicy {
    #[default]
    Immediate,
    Idle,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreKind {
    Xray,
    Mihomo,
}

impl CoreKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xray => "xray",
            Self::Mihomo => "mihomo",
        }
    }
}

pub fn node_supports_xray(protocol: &str) -> bool {
    matches!(protocol, "vless" | "vmess")
}

pub fn resolve_core(preference: CorePreference, protocol: &str, tun_enabled: bool) -> CoreKind {
    if tun_enabled {
        return CoreKind::Mihomo;
    }
    if preference == CorePreference::Mihomo {
        return CoreKind::Mihomo;
    }
    if node_supports_xray(protocol) {
        CoreKind::Xray
    } else {
        CoreKind::Mihomo
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub name: String,
    pub server: String,
    pub port: u16,
    pub protocol: String,
    pub uuid: String,
    pub host: String,
    pub path: String,
    pub fingerprint: String,
    #[serde(default = "default_tls")]
    pub tls: bool,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub alpn: Vec<String>,
    #[serde(default)]
    pub delay: Option<u32>,
}

impl Node {
    pub fn has_same_connection(&self, other: &Node) -> bool {
        self.name == other.name
            && self.server == other.server
            && self.port == other.port
            && self.protocol == other.protocol
            && self.uuid == other.uuid
            && self.host == other.host
            && self.path == other.path
            && self.fingerprint == other.fingerprint
            && self.tls == other.tls
            && self.insecure == other.insecure
            && self.alpn == other.alpn
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedState {
    pub subscriptions: Vec<Subscription>,
    pub current_subscription: Option<String>,
    pub current_node: Option<String>,
    pub auto_select: bool,
    pub proxy_enabled: bool,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub silent_start: bool,
    #[serde(default)]
    pub tun_enabled: bool,
    #[serde(default = "default_proxy_port")]
    pub proxy_port: u16,
    #[serde(default = "default_update_interval")]
    pub update_interval_min: u64,
    #[serde(default)]
    pub update_interval_v2_migrated: bool,
    #[serde(default)]
    pub update_interval_v3_migrated: bool,
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default)]
    pub last_auto_update: Option<String>,
    #[serde(default)]
    pub core_preference: CorePreference,
    #[serde(default)]
    pub selection_strategy: crate::quality::SelectionStrategy,
    #[serde(default)]
    pub quality: std::collections::BTreeMap<String, crate::quality::NodeQuality>,
    #[serde(default)]
    pub core_activation_policy: CoreActivationPolicy,
}

impl PersistedState {
    pub fn migrate_legacy_update_interval(&mut self) -> bool {
        let mut migrated = false;
        if !self.update_interval_v2_migrated && self.update_interval_min == 5 {
            self.update_interval_min = default_update_interval();
            self.update_interval_v2_migrated = true;
            migrated = true;
        }
        if !self.update_interval_v3_migrated {
            if self.update_interval_v2_migrated && self.update_interval_min == 60 {
                self.update_interval_min = default_update_interval();
            }
            self.update_interval_v3_migrated = true;
            migrated = true;
        }
        migrated
    }
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            subscriptions: Vec::new(),
            current_subscription: None,
            current_node: None,
            auto_select: true,
            proxy_enabled: false,
            auto_start: false,
            silent_start: false,
            tun_enabled: false,
            proxy_port: default_proxy_port(),
            update_interval_min: default_update_interval(),
            update_interval_v2_migrated: true,
            update_interval_v3_migrated: true,
            auto_update: true,
            last_auto_update: None,
            core_preference: CorePreference::Auto,
            selection_strategy: crate::quality::SelectionStrategy::Latency,
            quality: std::collections::BTreeMap::new(),
            core_activation_policy: CoreActivationPolicy::Immediate,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DiagnosticsSnapshot {
    pub connection_state: String,
    pub reason: Option<String>,
    pub last_switch_reason: Option<String>,
    pub last_check_at: Option<i64>,
    pub consecutive_failures: u32,
    pub recovery_attempts: u32,
    pub current_node_id: Option<String>,
    pub strategy: crate::quality::SelectionStrategy,
    pub quality: Option<crate::quality::QualityScore>,
    pub latency_trend: Vec<u32>,
    pub connection_since: Option<i64>,
    pub core_cpu_seconds: Option<f64>,
    pub core_rss_bytes: Option<u64>,
    pub core_throughput_mbps: Option<f64>,
    pub active_transfer: bool,
    pub subscription_revision: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RefreshProgress {
    pub completed: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicState {
    pub subscriptions: Vec<Subscription>,
    pub current_subscription: Option<String>,
    pub current_node: Option<String>,
    pub auto_select: bool,
    pub proxy_enabled: bool,
    pub system_proxy_enabled: bool,
    pub system_proxy_address: Option<String>,
    pub auto_start: bool,
    pub silent_start: bool,
    pub tun_enabled: bool,
    pub proxy_port: u16,
    pub update_interval_min: u64,
    pub auto_update: bool,
    pub core_preference: CorePreference,
    pub selection_strategy: crate::quality::SelectionStrategy,
    pub core_activation_policy: CoreActivationPolicy,
    pub diagnostics: DiagnosticsSnapshot,
    pub active_core: Option<CoreKind>,
    pub update: Option<crate::update::UpdateInfo>,
    pub running: bool,
    pub refreshing: bool,
    pub refresh_progress: Option<RefreshProgress>,
    pub xray_core_version: String,
    pub mihomo_core_version: String,
    pub last_error: Option<String>,
}

impl PublicState {
    pub fn from_parts(
        persisted: PersistedState,
        running: bool,
        last_error: Option<String>,
        update: Option<crate::update::UpdateInfo>,
        active_core: Option<CoreKind>,
    ) -> Self {
        let system_proxy_enabled = persisted.proxy_enabled;
        let system_proxy_address =
            system_proxy_enabled.then(|| format!("127.0.0.1:{}", persisted.proxy_port));
        Self {
            subscriptions: persisted.subscriptions,
            current_subscription: persisted.current_subscription,
            current_node: persisted.current_node,
            auto_select: persisted.auto_select,
            proxy_enabled: persisted.proxy_enabled,
            system_proxy_enabled,
            system_proxy_address,
            auto_start: persisted.auto_start,
            silent_start: persisted.silent_start,
            tun_enabled: persisted.tun_enabled,
            proxy_port: persisted.proxy_port,
            update_interval_min: persisted.update_interval_min,
            auto_update: persisted.auto_update,
            core_preference: persisted.core_preference,
            selection_strategy: persisted.selection_strategy,
            core_activation_policy: persisted.core_activation_policy,
            diagnostics: DiagnosticsSnapshot {
                strategy: persisted.selection_strategy,
                ..DiagnosticsSnapshot::default()
            },
            active_core,
            update,
            running,
            refreshing: false,
            refresh_progress: None,
            xray_core_version: crate::core_update::xray_version(),
            mihomo_core_version: crate::core_update::mihomo_version(),
            last_error,
        }
    }
}

pub fn is_subscription_info_node_name(name: &str) -> bool {
    ["剩余流量", "距离下次重置剩余", "套餐到期"]
        .iter()
        .any(|keyword| name.contains(keyword))
}

pub fn is_auto_selectable_node(node: &Node) -> bool {
    !is_auto_select_excluded_node_name(&node.name) && !is_subscription_info_node_name(&node.name)
}

/// 自动选择/立即选优只连接境外节点：大陆、港澳台与回国线路均不参与自动选择。
pub fn is_auto_select_excluded_node_name(name: &str) -> bool {
    is_mainland_china_node_name(name) || is_greater_china_region_node_name(name)
}

fn is_greater_china_region_node_name(name: &str) -> bool {
    let normalized = name.to_lowercase();
    let location_name = normalized.replace("国内官网", "").replace("中国官网", "");
    const GREATER_CHINA_MARKERS: &[&str] = &[
        "香港",
        "澳门",
        "澳門",
        "台湾",
        "台灣",
        "臺灣",
        "taiwan",
        "macau",
        "macao",
        "hong kong",
        "hongkong",
        "台北",
        "高雄",
        "台中",
        "台南",
        "🇭🇰",
        "🇲🇴",
        "🇹🇼",
    ];
    if GREATER_CHINA_MARKERS
        .iter()
        .any(|marker| location_name.contains(marker))
    {
        return true;
    }
    location_name
        .split(|character: char| !character.is_alphanumeric())
        .any(|token| matches!(token, "hk" | "hkg" | "tw" | "mo" | "mfm"))
}

pub fn default_node_name(subscription: &Subscription) -> Option<String> {
    subscription
        .nodes
        .iter()
        .find(|node| is_auto_selectable_node(node))
        .map(|node| node.name.clone())
}

pub fn is_mainland_china_node_name(name: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "中国",
        "国内",
        "大陆",
        "回国",
        "电信",
        "联通",
        "移动",
        "广电",
        "铁通",
        "北京",
        "上海",
        "广州",
        "深圳",
        "杭州",
        "南京",
        "苏州",
        "成都",
        "重庆",
        "武汉",
        "西安",
        "天津",
        "郑州",
        "长沙",
        "合肥",
        "济南",
        "青岛",
        "福州",
        "厦门",
        "宁波",
        "无锡",
        "东莞",
        "佛山",
        "珠海",
        "沈阳",
        "大连",
        "哈尔滨",
        "长春",
        "石家庄",
        "太原",
        "南昌",
        "昆明",
        "贵阳",
        "南宁",
        "兰州",
        "银川",
        "西宁",
        "乌鲁木齐",
        "拉萨",
        "海口",
    ];
    let normalized = name.to_lowercase();
    let location_name = normalized.replace("国内官网", "").replace("中国官网", "");
    const OVERSEAS_MARKERS: &[&str] = &[
        "香港",
        "澳门",
        "澳門",
        "台湾",
        "台灣",
        "taiwan",
        "macau",
        "macao",
        "hong kong",
        "hongkong",
    ];
    if OVERSEAS_MARKERS
        .iter()
        .any(|marker| location_name.contains(marker))
    {
        return false;
    }
    if location_name
        .split(|character: char| !character.is_alphanumeric())
        .any(|token| token == "hk" || token == "tw")
    {
        return false;
    }
    let cloudflare_optimized = (location_name.starts_with("cf")
        || location_name.contains("cloudflare"))
        && location_name.contains("优选");
    if cloudflare_optimized {
        return false;
    }
    location_name.contains("china")
        || location_name.contains("mainland")
        || location_name.contains("🇨🇳")
        || location_name
            .split(|character: char| !character.is_alphanumeric())
            .any(|token| token == "cn")
        || KEYWORDS
            .iter()
            .any(|keyword| location_name.contains(keyword))
}

#[cfg(test)]
mod tests {
    use super::{
        CoreKind, CorePreference, Node, PersistedState, Subscription, default_node_name,
        is_auto_select_excluded_node_name, is_auto_selectable_node, is_mainland_china_node_name,
        resolve_core,
    };

    #[test]
    fn legacy_config_defaults_core_preference_to_auto() {
        let state: PersistedState = serde_json::from_str(r#"{"auto_select":true}"#).unwrap();
        assert_eq!(state.core_preference, CorePreference::Auto);
        let text = serde_json::to_string(&state).unwrap();
        assert!(text.contains("\"core_preference\":\"auto\""));
    }

    #[test]
    fn core_preference_round_trips_lowercase() {
        for (text, expected) in [
            ("\"auto\"", CorePreference::Auto),
            ("\"xray\"", CorePreference::Xray),
            ("\"mihomo\"", CorePreference::Mihomo),
        ] {
            let parsed: CorePreference = serde_json::from_str(text).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(serde_json::to_string(&expected).unwrap(), text);
        }
        assert_eq!(
            serde_json::to_string(&CoreKind::Mihomo).unwrap(),
            "\"mihomo\""
        );
    }

    #[test]
    fn auto_core_follows_node_protocol() {
        assert_eq!(
            resolve_core(CorePreference::Auto, "vless", false),
            CoreKind::Xray
        );
        assert_eq!(
            resolve_core(CorePreference::Auto, "vmess", false),
            CoreKind::Xray
        );
        assert_eq!(
            resolve_core(CorePreference::Auto, "hysteria2", false),
            CoreKind::Mihomo
        );
        assert_eq!(
            resolve_core(CorePreference::Auto, "anytls", false),
            CoreKind::Mihomo
        );
    }

    #[test]
    fn fixed_mihomo_covers_all_protocols() {
        for protocol in ["vless", "vmess", "hysteria2", "anytls"] {
            assert_eq!(
                resolve_core(CorePreference::Mihomo, protocol, false),
                CoreKind::Mihomo
            );
        }
    }

    #[test]
    fn xray_preference_falls_back_only_for_unsupported_protocols() {
        assert_eq!(
            resolve_core(CorePreference::Xray, "vless", false),
            CoreKind::Xray
        );
        assert_eq!(
            resolve_core(CorePreference::Xray, "vmess", false),
            CoreKind::Xray
        );
        assert_eq!(
            resolve_core(CorePreference::Xray, "hysteria2", false),
            CoreKind::Mihomo
        );
        assert_eq!(
            resolve_core(CorePreference::Xray, "anytls", false),
            CoreKind::Mihomo
        );
    }

    #[test]
    fn tun_mode_always_uses_mihomo() {
        for preference in [
            CorePreference::Auto,
            CorePreference::Xray,
            CorePreference::Mihomo,
        ] {
            assert_eq!(resolve_core(preference, "vless", true), CoreKind::Mihomo);
        }
    }

    #[test]
    fn legacy_five_minute_default_migrates_once_without_touching_other_settings() {
        let mut state: PersistedState = serde_json::from_str(
            r#"{"update_interval_min":5,"auto_start":true,"silent_start":true,"proxy_port":10809,"auto_update":false}"#,
        )
        .unwrap();
        assert!(state.migrate_legacy_update_interval());
        assert_eq!(state.update_interval_min, 15);
        assert!(state.update_interval_v2_migrated);
        assert!(state.update_interval_v3_migrated);
        assert!(state.auto_start);
        assert!(state.silent_start);
        assert_eq!(state.proxy_port, 10809);
        assert!(!state.auto_update);
        assert!(!state.migrate_legacy_update_interval());
    }

    #[test]
    fn custom_interval_and_new_defaults_do_not_migrate() {
        let mut custom = PersistedState {
            update_interval_min: 30,
            update_interval_v2_migrated: false,
            update_interval_v3_migrated: false,
            ..PersistedState::default()
        };
        assert!(custom.migrate_legacy_update_interval());
        assert_eq!(custom.update_interval_min, 30);
        assert!(custom.update_interval_v3_migrated);

        let mut previous: PersistedState = serde_json::from_str(
            r#"{"update_interval_min":60,"update_interval_v2_migrated":true}"#,
        )
        .unwrap();
        assert!(previous.migrate_legacy_update_interval());
        assert_eq!(previous.update_interval_min, 15);
        assert!(previous.update_interval_v3_migrated);
        assert!(!previous.migrate_legacy_update_interval());

        let mut current = PersistedState::default();
        assert_eq!(current.update_interval_min, 15);
        assert!(current.update_interval_v2_migrated);
        assert!(current.update_interval_v3_migrated);
        assert!(!current.migrate_legacy_update_interval());
    }

    fn node(name: &str) -> Node {
        Node {
            name: name.into(),
            server: "example.com".into(),
            port: 443,
            protocol: "vless".into(),
            uuid: "test".into(),
            host: "example.com".into(),
            path: "/".into(),
            fingerprint: "chrome".into(),
            tls: true,
            insecure: false,
            alpn: Vec::new(),
            delay: None,
        }
    }

    #[test]
    fn default_node_skips_information_mainland_and_hong_kong_entries() {
        let subscription = Subscription {
            id: "test".into(),
            name: "test".into(),
            url: "https://example.invalid".into(),
            nodes: vec![
                node("剩余流量：42.86 GB"),
                node("距离下次重置剩余：11 天"),
                node("套餐到期：2026-11-15"),
                node("上海 01"),
                node("🇭🇰 HK香港-1-国内官网：example.com"),
                node("🇭🇰 HK香港-2"),
                node("🇯🇵 JP日本-1"),
            ],
        };
        assert_eq!(
            default_node_name(&subscription).as_deref(),
            Some("🇯🇵 JP日本-1")
        );
    }

    #[test]
    fn mainland_filter_preserves_other_regions_and_cn2() {
        assert!(is_mainland_china_node_name("上海 01"));
        assert!(is_mainland_china_node_name("电信上海"));
        assert!(is_mainland_china_node_name("CF上海节点"));
        assert!(!is_mainland_china_node_name("CF电信优选8"));
        assert!(!is_mainland_china_node_name("CF官方优选2"));
        assert!(!is_mainland_china_node_name("香港 01"));
        assert!(!is_mainland_china_node_name(
            "🇭🇰 HK香港-1-国内官网：ktm01.com"
        ));
        assert!(!is_mainland_china_node_name(
            "🇸🇬 SG新加坡-01-国内官网：ktm.ooo"
        ));
        assert!(!is_mainland_china_node_name("美国 CN2 GIA"));
        assert!(!is_mainland_china_node_name("🇨🇳 TW台湾-01"));
        assert!(!is_mainland_china_node_name("🇨🇳 TW台湾-02"));
        assert!(!is_mainland_china_node_name("🇨🇳 中国香港"));
        assert!(is_mainland_china_node_name("回国线路"));
        assert!(is_mainland_china_node_name("🇨🇳 回国 上海"));
    }

    #[test]
    fn auto_select_excludes_greater_china_and_mainland_nodes() {
        for excluded in [
            "🇭🇰 HK香港-1-国内官网：ktm01.com",
            "🇭🇰 HK香港-2",
            "香港 01",
            "HK-02",
            "🇭🇰 01",
            "🇨🇳 TW台湾-01",
            "台湾 01",
            "🇲🇴 MO澳门-01",
            "Macau 01",
            "上海 01",
            "电信上海",
            "回国线路",
            "🇨🇳 回国 上海",
        ] {
            assert!(
                is_auto_select_excluded_node_name(excluded),
                "{excluded} 不应参与自动选择"
            );
        }
        for allowed in [
            "🇯🇵 JP日本-1",
            "🇯🇵 JP日本-2",
            "🇸🇬 SG新加坡-1",
            "🇸🇬 SG新加坡-2",
            "🇸🇬 SG新加坡-01-国内官网：ktm.ooo",
            "美国 CN2 GIA",
            "CF电信优选8",
            "CF官方优选2",
            "CF实测1(357KB/s)",
        ] {
            assert!(
                !is_auto_select_excluded_node_name(allowed),
                "{allowed} 应允许参与自动选择"
            );
        }
        assert!(!is_auto_selectable_node(&node("剩余流量：42.86 GB")));
        assert!(is_auto_selectable_node(&node("🇯🇵 JP日本-2")));
        assert!(!is_auto_selectable_node(&node("🇭🇰 HK香港-2")));
    }
}
