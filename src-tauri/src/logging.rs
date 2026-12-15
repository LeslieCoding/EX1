use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const LOG_RETENTION_DAYS: u64 = 14;

fn prune_logs() {
    let mut guard = match LAST_PRUNE.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if guard.is_some_and(|last| last.elapsed() < Duration::from_secs(3600)) {
        return;
    }
    *guard = Some(Instant::now());
    let Ok(entries) = fs::read_dir(directory()) else {
        return;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((path, modified))
        })
        .collect();
    files.sort_by(|a, b| b.1.cmp(&a.1));
    let now = std::time::SystemTime::now();
    for (index, (path, modified)) in files.into_iter().enumerate() {
        let expired = now
            .duration_since(modified)
            .map(|age| age.as_secs() > LOG_RETENTION_DAYS * 86_400)
            .unwrap_or(false);
        if index >= 120 || expired {
            let _ = fs::remove_file(path);
        }
    }
}

fn rotate_if_large(path: &std::path::Path) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len() < MAX_LOG_BYTES {
        return;
    }
    let rotated = PathBuf::from(format!("{}.1", path.display()));
    let _ = fs::remove_file(&rotated);
    let _ = fs::rename(path, rotated);
}

fn directory() -> PathBuf {
    crate::paths::config_dir().join("logs")
}

pub fn redact_urls(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut remaining = message;
    loop {
        let candidates = [
            remaining.find("http://"),
            remaining.find("https://"),
            remaining.find("vless://"),
            remaining.find("vmess://"),
            remaining.find("hysteria2://"),
            remaining.find("anytls://"),
        ];
        let Some(start) = candidates.into_iter().flatten().min() else {
            break;
        };
        output.push_str(&remaining[..start]);
        output.push_str("<URL已隐藏>");
        let end = remaining[start..]
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, ')' | ']' | '\'' | '"' | '；' | '，')
            })
            .map(|offset| start + offset)
            .unwrap_or(remaining.len());
        remaining = &remaining[end..];
    }
    output.push_str(remaining);
    redact_uuids(&output)
}

fn redact_uuids(message: &str) -> String {
    let bytes = message.as_bytes();
    let hex = |byte: u8| byte.is_ascii_hexdigit();
    let mut output = String::with_capacity(message.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let candidate_end = index + 36;
        if candidate_end <= bytes.len()
            && bytes.get(index + 8) == Some(&b'-')
            && bytes.get(index + 13) == Some(&b'-')
            && bytes.get(index + 18) == Some(&b'-')
            && bytes.get(index + 23) == Some(&b'-')
            && bytes[index..candidate_end].iter().enumerate().all(|(offset, byte)| {
                matches!(offset, 8 | 13 | 18 | 23) || hex(*byte)
            })
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
            && (candidate_end == bytes.len() || !bytes[candidate_end].is_ascii_alphanumeric())
        {
            output.push_str("<凭据已隐藏>");
            index = candidate_end;
            continue;
        }
        let ch = message[index..].chars().next().unwrap_or(' ');
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

pub fn info(message: &str) {
    let Ok(_guard) = WRITE_LOCK.lock() else {
        return;
    };
    if let Err(error) = fs::create_dir_all(directory()) {
        eprintln!("无法创建 EX1 日志目录：{error}");
        return;
    }
    prune_logs();
    let path = directory().join(format!(
        "ex1-{}.log",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    rotate_if_large(&path);
    let line = format!(
        "{} [INFO] {}\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z"),
        redact_urls(message)
    );
    if let Err(error) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
    {
        eprintln!("无法写入 EX1 日志：{error}");
    }
}

pub fn error(message: &str) {
    info(&format!("[ERROR] {message}"));
}

pub fn child_output(name: &str) -> (Stdio, Stdio) {
    if let Err(error) = fs::create_dir_all(directory()) {
        self::error(&format!("创建核心日志目录失败：{error}"));
        return (Stdio::null(), Stdio::null());
    }
    let path = directory().join(format!(
        "{name}-{}.log",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => match file.try_clone() {
            Ok(error_file) => (Stdio::from(file), Stdio::from(error_file)),
            Err(error) => {
                self::error(&format!("复制核心日志句柄失败：{error}"));
                (Stdio::from(file), Stdio::null())
            }
        },
        Err(error) => {
            self::error(&format!("打开核心日志失败：{error}"));
            (Stdio::null(), Stdio::null())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::redact_urls;

    #[test]
    fn logs_hide_subscription_urls() {
        let message = "下载失败：https://example.com/sub?token=secret；请稍后重试";
        assert_eq!(redact_urls(message), "下载失败：<URL已隐藏>；请稍后重试");
    }

    #[test]
    fn logs_hide_proxy_links_and_uuids() {
        let message = "配置 vless://34c48ec3-488e-46ce-8295-904a4ed9f037@example.com 节点 34c48ec3-488e-46ce-8295-904a4ed9f037 失败";
        assert_eq!(
            redact_urls(message),
            "配置 <URL已隐藏> 节点 <凭据已隐藏> 失败"
        );
    }
}
