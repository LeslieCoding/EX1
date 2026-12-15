use crate::{models::Node, system_proxy::current_proxy_url};
use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value;
use std::{
    fs,
    net::{SocketAddr, TcpStream},
    time::Duration,
};
use tokio::task::JoinSet;
use url::Url;

const MAX_SUBSCRIPTION_BYTES: usize = 8 * 1024 * 1024;
const MAX_SUBSCRIPTION_NODES: usize = 2000;
const MAX_SUBSCRIPTION_LINES: usize = 20000;
const MAX_YAML_DEPTH: usize = 64;

fn validate_shape(text: &str) -> Result<()> {
    let line_count = text.lines().count();
    if line_count > MAX_SUBSCRIPTION_LINES {
        return Err(anyhow!("订阅内容行数超过上限（{line_count} 行）"));
    }
    let mut depth = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        depth = depth.max(line.len() - trimmed.len());
        if depth > MAX_YAML_DEPTH * 2 {
            return Err(anyhow!("订阅 YAML 嵌套层级过深，已拒绝解析"));
        }
    }
    Ok(())
}

fn normalize_nodes(nodes: Vec<Node>) -> Vec<Node> {
    let mut used = std::collections::HashSet::new();
    let mut output = Vec::with_capacity(nodes.len());
    for mut node in nodes {
        let base = node.name.clone();
        if !used.insert(node.name.clone()) {
            let mut index = 2usize;
            loop {
                let candidate = format!("{base} ({index})");
                if used.insert(candidate.clone()) {
                    node.name = candidate;
                    break;
                }
                index += 1;
            }
        }
        output.push(node);
    }
    output
}

async fn fetch_once(url: &str, proxy_url: Option<String>) -> Result<Vec<Node>> {
    let mut builder = reqwest::Client::builder()
        .user_agent("mihomo/v1.19.33")
        .timeout(Duration::from_secs(45))
        .no_proxy();
    if let Some(proxy_url) = proxy_url {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
    }
    let mut response = builder
        .build()?
        .get(url)
        .send()
        .await
        .context("下载订阅失败")?
        .error_for_status()
        .context("订阅服务器返回错误")?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Err(anyhow!("订阅服务器返回空响应（HTTP 204），已保留现有节点"));
    }
    if let Some(length) = response.content_length()
        && length > MAX_SUBSCRIPTION_BYTES as u64
    {
        return Err(anyhow!(
            "订阅响应过大（{length} 字节），已拒绝超过 {} MB 的内容",
            MAX_SUBSCRIPTION_BYTES / 1024 / 1024
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("读取订阅内容失败")? {
        if bytes.len().saturating_add(chunk.len()) > MAX_SUBSCRIPTION_BYTES {
            return Err(anyhow!(
                "订阅响应超过 {} MB 上限，已停止读取",
                MAX_SUBSCRIPTION_BYTES / 1024 / 1024
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(bytes).context("订阅内容不是有效的 UTF-8 文本")?;
    parse_subscription(&text)
}

fn running_core_proxy_url() -> Option<String> {
    let text = fs::read_to_string(crate::paths::config_dir().join("config.json")).ok()?;
    let config: JsonValue = serde_json::from_str(&text).ok()?;
    if !config.get("proxy_enabled")?.as_bool()? {
        return None;
    }
    let port = config.get("proxy_port")?.as_u64()? as u16;
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, Duration::from_millis(200))
        .is_ok()
        .then(|| format!("http://127.0.0.1:{port}"))
}

pub async fn fetch_nodes(url: &str) -> Result<Vec<Node>> {
    let mut proxies = Vec::new();
    if let Some(proxy) = current_proxy_url() {
        proxies.push(proxy);
    }
    if let Some(proxy) = running_core_proxy_url()
        && !proxies.contains(&proxy)
    {
        proxies.push(proxy);
    }
    for proxy in proxies {
        match fetch_once(url, Some(proxy)).await {
            Ok(nodes) => return Ok(nodes),
            Err(error) => {
                crate::logging::error(&format!("通过代理更新订阅失败，尝试下一种连接：{error:#}"))
            }
        }
    }
    let result = fetch_once(url, None).await;
    if result.is_ok() {
        crate::logging::info("订阅已通过直连更新成功");
    }
    result
}

pub fn parse_subscription(text: &str) -> Result<Vec<Node>> {
    validate_shape(text)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "订阅服务器返回了空内容（HTTP 200），请稍后重试或检查订阅是否有效"
        ));
    }
    if trimmed.starts_with("<!DOCTYPE") || trimmed.starts_with("<html") {
        return Err(anyhow!("订阅服务器返回了网页，而不是节点数据"));
    }
    if let Ok(config) = serde_yaml_ng::from_str::<Value>(text)
        && let Some(proxies) = config.get("proxies").and_then(Value::as_sequence)
    {
        if proxies.len() > MAX_SUBSCRIPTION_NODES {
            return Err(anyhow!(
                "订阅节点数量超过上限（{} > {}）",
                proxies.len(),
                MAX_SUBSCRIPTION_NODES
            ));
        }
        let nodes = proxies
            .iter()
            .filter_map(parse_yaml_node)
            .collect::<Vec<_>>();
        if !nodes.is_empty() {
            return Ok(normalize_nodes(nodes));
        }
        if proxies.is_empty() {
            return Err(anyhow!("订阅内容合法但节点为空（proxies 没有条目），已保留现有节点"));
        }
    }

    let decoded = STANDARD
        .decode(text.trim())
        .unwrap_or_else(|_| text.trim().as_bytes().to_vec());
    let text = String::from_utf8(decoded).context("订阅不是有效的 Base64 或 YAML")?;
    let nodes = text
        .lines()
        .filter_map(|line| parse_proxy_link(line.trim()).ok())
        .collect::<Vec<_>>();
    if nodes.len() > MAX_SUBSCRIPTION_NODES {
        return Err(anyhow!("订阅节点数量超过上限（{}）", nodes.len()));
    }
    if nodes.is_empty() {
        return Err(anyhow!("订阅中没有支持的 VLESS / VMess / Hysteria2 节点"));
    }
    Ok(normalize_nodes(nodes))
}

fn parse_yaml_node(value: &Value) -> Option<Node> {
    let map = value.as_mapping()?;
    let protocol = map.get("type")?.as_str()?.to_lowercase();
    if !matches!(
        protocol.as_str(),
        "vless" | "vmess" | "hysteria2" | "anytls"
    ) {
        return None;
    }
    let ws = map.get("ws-opts").and_then(Value::as_mapping);
    let host = map
        .get("servername")
        .or_else(|| map.get("sni"))
        .and_then(Value::as_str)
        .or_else(|| {
            ws.and_then(|opts| opts.get("headers"))
                .and_then(Value::as_mapping)
                .and_then(|headers| headers.get("Host"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_owned();
    let uuid = ["uuid", "password", "auth"]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))?
        .to_owned();
    let tls = if protocol == "vmess" {
        map.get("tls").and_then(Value::as_bool).unwrap_or(false)
    } else {
        true
    };
    let insecure = map
        .get("skip-cert-verify")
        .or_else(|| map.get("insecure"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(Node {
        name: map.get("name")?.as_str()?.to_owned(),
        server: map.get("server")?.as_str()?.to_owned(),
        port: map.get("port")?.as_u64()? as u16,
        protocol,
        uuid,
        host,
        path: ws
            .and_then(|opts| opts.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_owned(),
        fingerprint: map
            .get("client-fingerprint")
            .and_then(Value::as_str)
            .unwrap_or("chrome")
            .to_owned(),
        tls,
        insecure,
        alpn: yaml_alpn(map),
        delay: None,
    })
}

fn yaml_alpn(map: &serde_yaml_ng::Mapping) -> Vec<String> {
    let Some(value) = map.get("alpn") else {
        return Vec::new();
    };
    if let Some(items) = value.as_sequence() {
        return items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect();
    }
    value
        .as_str()
        .map(|text| {
            text.split(',')
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_proxy_link(line: &str) -> Result<Node> {
    let url = Url::parse(line)?;
    match url.scheme() {
        "vless" | "hysteria2" | "anytls" => {
            let query = url
                .query_pairs()
                .collect::<std::collections::HashMap<_, _>>();
            let host = query
                .get("sni")
                .or_else(|| query.get("host"))
                .map(|value| value.to_string())
                .unwrap_or_default();
            let insecure = query
                .get("insecure")
                .map(|value| value == "1" || value == "true")
                .unwrap_or(false);
            Ok(Node {
                name: url
                    .fragment()
                    .map(|fragment| {
                        url::form_urlencoded::parse(fragment.as_bytes())
                            .next()
                            .map(|(name, _)| name.into_owned())
                            .unwrap_or_else(|| fragment.to_owned())
                    })
                    .unwrap_or_else(|| host.clone()),
                server: url.host_str().context("节点缺少地址")?.to_owned(),
                port: url.port().unwrap_or(443),
                protocol: url.scheme().into(),
                uuid: url.password().unwrap_or(url.username()).to_owned(),
                host,
                path: query
                    .get("path")
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "/".into()),
                fingerprint: query
                    .get("fp")
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "chrome".into()),
                tls: true,
                insecure,
                alpn: query
                    .get("alpn")
                    .map(|value| {
                        value
                            .split(',')
                            .map(|item| item.trim().to_owned())
                            .filter(|item| !item.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
                delay: None,
            })
        }
        "vmess" => parse_vmess_link(line),
        _ => Err(anyhow!("unsupported protocol")),
    }
}

fn parse_vmess_link(line: &str) -> Result<Node> {
    let encoded = line.strip_prefix("vmess://").context("不是 VMess 链接")?;
    let decoded = STANDARD.decode(encoded).context("VMess 链接 Base64 无效")?;
    let value: JsonValue = serde_json::from_slice(&decoded).context("VMess 链接 JSON 无效")?;
    let string = |key: &str| {
        value
            .get(key)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let port = value
        .get("port")
        .and_then(JsonValue::as_u64)
        .or_else(|| string("port").parse::<u64>().ok())
        .unwrap_or(443) as u16;
    let tls = matches!(string("tls").as_str(), "tls" | "true" | "1");
    let host = match string("host") {
        value if !value.is_empty() => value,
        _ => string("sni"),
    };
    Ok(Node {
        name: string("ps"),
        server: string("add"),
        port,
        protocol: "vmess".into(),
        uuid: string("id"),
        host,
        path: match string("path") {
            value if !value.is_empty() => value,
            _ => "/".into(),
        },
        fingerprint: "chrome".into(),
        tls,
        insecure: false,
        alpn: Vec::new(),
        delay: None,
    })
}

pub async fn fetch_many(items: Vec<(String, String)>) -> Vec<(String, Result<Vec<Node>>)> {
    let mut tasks = JoinSet::new();
    for (id, url) in items {
        tasks.spawn(async move { (id.clone(), fetch_nodes(&url).await) });
    }
    let mut results = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok(item) = result {
            results.push(item);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::parse_subscription;

    #[test]
    fn rejects_empty_and_html_responses_clearly() {
        assert!(
            parse_subscription("  \n")
                .unwrap_err()
                .to_string()
                .contains("空内容")
        );
        assert!(
            parse_subscription("<html><body>temporary error</body></html>")
                .unwrap_err()
                .to_string()
                .contains("网页")
        );
    }

    #[test]
    fn parses_vless_yaml() {
        let yaml = r#"
proxies:
  - name: "CF官方优选8"
    server: 104.18.38.26
    port: 2087
    type: vless
    uuid: 34c48ec3-488e-46ce-8295-904a4ed9f037
    tls: true
    servername: example.com
    client-fingerprint: chrome
    network: ws
    ws-opts:
      path: /
      headers:
        Host: example.com
"#;
        let nodes = parse_subscription(yaml).expect("yaml should parse");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].port, 2087);
        assert_eq!(nodes[0].host, "example.com");
        assert_eq!(nodes[0].protocol, "vless");
    }

    #[test]
    fn parses_vless_link() {
        let link = "vless://34c48ec3-488e-46ce-8295-904a4ed9f037@example.com:2087?security=tls&type=ws&host=example.com&fp=chrome&sni=example.com&path=%2F&encryption=none#edgetunnel";
        let nodes = parse_subscription(link).expect("link should parse");
        assert_eq!(nodes[0].name, "edgetunnel");
        assert_eq!(nodes[0].path, "/");
    }

    #[test]
    fn parses_hysteria2_link() {
        let nodes = parse_subscription(
            "hysteria2://password@example.com:18385?insecure=1&sni=edge.example.com#%E6%96%B0%E5%8A%A0%E5%9D%A1-1",
        )
        .expect("hysteria2 should parse");
        assert_eq!(nodes[0].name, "新加坡-1");
        assert_eq!(nodes[0].protocol, "hysteria2");
        assert_eq!(nodes[0].uuid, "password");
        assert_eq!(nodes[0].host, "edge.example.com");
        assert!(nodes[0].insecure);
    }

    #[test]
    fn parses_vmess_link_without_tls() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let json = r#"{"ps":"HK VMess","add":"example.com","port":"12901","id":"test-uuid","host":"cdn.example.com","path":"/","tls":""}"#;
        let link = format!("vmess://{}", STANDARD.encode(json));
        let nodes = parse_subscription(&link).expect("vmess should parse");
        assert_eq!(nodes[0].protocol, "vmess");
        assert_eq!(nodes[0].port, 12901);
        assert_eq!(nodes[0].host, "cdn.example.com");
        assert!(!nodes[0].tls);
    }

    #[test]
    fn parses_anytls_yaml_with_alpn_and_sni() {
        let yaml = r#"
proxies:
  - { name: '🇭🇰 HK香港-A1', type: anytls, server: anylshost.example.top, port: 11001,
      password: 23215bc2-e961-40fb-94a2-0febc44eae7a, client-fingerprint: chrome, udp: true,
      alpn: [h2, http/1.1], sni: www.bing.com, skip-cert-verify: true }
"#;
        let nodes = parse_subscription(yaml).expect("anytls yaml should parse");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].protocol, "anytls");
        assert_eq!(nodes[0].uuid, "23215bc2-e961-40fb-94a2-0febc44eae7a");
        assert_eq!(nodes[0].host, "www.bing.com");
        assert_eq!(
            nodes[0].alpn,
            vec!["h2".to_string(), "http/1.1".to_string()]
        );
        assert!(nodes[0].insecure);
        assert!(nodes[0].tls);
    }

    #[test]
    fn parses_anytls_link() {
        let nodes = parse_subscription(
            "anytls://secret-password@example.com:11001?sni=www.bing.com&insecure=1&alpn=h2,http/1.1#%E9%A6%99%E6%B8%AF-A1",
        )
        .expect("anytls link should parse");
        assert_eq!(nodes[0].name, "香港-A1");
        assert_eq!(nodes[0].protocol, "anytls");
        assert_eq!(nodes[0].uuid, "secret-password");
        assert_eq!(nodes[0].host, "www.bing.com");
        assert_eq!(nodes[0].alpn.len(), 2);
        assert!(nodes[0].insecure);
    }

    #[test]
    fn duplicate_names_are_renamed_and_empty_proxy_list_is_distinct() {
        let yaml = r#"
proxies:
  - { name: "HK", type: vless, server: a.example.com, port: 443, uuid: 11111111-1111-1111-1111-111111111111, tls: true }
  - { name: "HK", type: vless, server: b.example.com, port: 443, uuid: 22222222-2222-2222-2222-222222222222, tls: true }
"#;
        let nodes = parse_subscription(yaml).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].name, "HK");
        assert_eq!(nodes[1].name, "HK (2)");
        let empty = parse_subscription("proxies: []").unwrap_err().to_string();
        assert!(empty.contains("proxies"));
        let deep = format!("proxies: {}", "[".repeat(200));
        assert!(parse_subscription(&deep).is_err());
    }
}
